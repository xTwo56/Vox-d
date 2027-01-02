//! The system-bus thread never waits for capture, inference or a control reply.
use gio::{DBusConnectionFlags, DBusProxyFlags, glib, prelude::*};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering::SeqCst},
    },
    thread::{self, JoinHandle},
};

const ASLEEP: u8 = 1;
const RESET: u8 = 2;
const UNAVAILABLE: u8 = 4;

/// Keep the reset latched even if both edges arrive between capture polls.
/// The capture owner clears it only after discarding the old session.
#[derive(Default, Clone)]
pub(crate) struct Sleep(Arc<AtomicU8>);

impl Sleep {
    pub(crate) fn notify(&self, asleep: bool) {
        if asleep {
            self.0.fetch_or(ASLEEP | RESET, SeqCst);
        } else {
            self.0.fetch_and(!ASLEEP, SeqCst);
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.0.load(SeqCst) & RESET != 0
    }

    pub(super) fn awake_after_reset(&self) -> bool {
        self.0
            .fetch_update(SeqCst, SeqCst, |flags| {
                (flags & ASLEEP == 0).then_some(flags & !RESET)
            })
            .is_ok()
    }

    pub(super) fn unavailable(&self) {
        // Do not strand a suspended daemon if the bus drops before wake.
        self.0.fetch_or(UNAVAILABLE, SeqCst);
        self.notify(false);
    }

    pub(super) fn take_warning(&self) -> bool {
        self.0.load(SeqCst) & UNAVAILABLE != 0
            && self.0.fetch_and(!UNAVAILABLE, SeqCst) & UNAVAILABLE != 0
    }
}

pub(super) struct Monitor {
    context: glib::MainContext,
    cancel: gio::Cancellable,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    pub(super) fn start(sleep: Sleep) -> std::io::Result<Self> {
        let context = glib::MainContext::new();
        let cancel = gio::Cancellable::new();
        let worker_context = context.clone();
        let cancelled = cancel.clone();
        let thread = thread::Builder::new()
            .name("voxd-logind".into())
            .spawn(move || {
                let result = worker_context
                    .with_thread_default(|| listen(&worker_context, &cancelled, &sleep));
                if !matches!(result, Ok(Ok(()))) && !cancelled.is_cancelled() {
                    sleep.unavailable();
                }
            })?;
        Ok(Self {
            context,
            cancel,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.context.wakeup();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn listen(
    context: &glib::MainContext,
    cancel: &gio::Cancellable,
    sleep: &Sleep,
) -> Result<(), glib::Error> {
    let address = gio::dbus_address_get_for_bus_sync(gio::BusType::System, Some(cancel))?;
    let bus = gio::DBusConnection::for_address_sync(
        &address,
        DBusConnectionFlags::AUTHENTICATION_CLIENT | DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        Some(cancel),
    )?;
    bus.set_exit_on_close(false);
    let _proxy = subscribe(&bus, cancel, sleep)?;
    while !cancel.is_cancelled() && !bus.is_closed() {
        context.iteration(true);
    }
    if bus.is_closed() {
        sleep.unavailable();
    }
    Ok(())
}

// GDBusProxy follows the well-known name's owner and filters other senders.
fn subscribe(
    bus: &gio::DBusConnection,
    cancel: &gio::Cancellable,
    sleep: &Sleep,
) -> Result<gio::DBusProxy, glib::Error> {
    let proxy = gio::DBusProxy::new_sync(
        bus,
        DBusProxyFlags::DO_NOT_AUTO_START | DBusProxyFlags::DO_NOT_LOAD_PROPERTIES,
        None,
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        Some(cancel),
    )?;
    let signal = sleep.clone();
    proxy.connect_g_signal(move |_, _, name, parameters| {
        if name == "PrepareForSleep"
            && let Some((asleep,)) = parameters.get::<(bool,)>()
        {
            signal.notify(asleep);
        }
    });
    let owner = sleep.clone();
    proxy.connect_g_name_owner_notify(move |proxy| {
        if proxy.name_owner().is_none() {
            owner.unavailable();
        }
    });
    if proxy.name_owner().is_none() {
        sleep.unavailable();
    }
    Ok(proxy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        time::Duration,
    };

    #[test]
    fn repeated_and_coalesced_edges_require_one_reset() {
        let sleep = Sleep::default();
        sleep.notify(false);
        assert!(!sleep.pending());
        sleep.notify(true);
        sleep.notify(true);
        assert!(!sleep.awake_after_reset());
        sleep.notify(false);
        sleep.notify(false);
        assert!(sleep.pending());
        assert!(sleep.awake_after_reset());
        assert!(!sleep.pending());
        sleep.notify(true);
        sleep.unavailable();
        assert!(sleep.take_warning());
        assert!(!sleep.take_warning());
        assert!(sleep.awake_after_reset());
    }

    #[test]
    fn private_bus_delivers_only_login_manager_sleep_signals() {
        struct Bus(Child);
        impl Drop for Bus {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = crate::ipc::tests::Runtime::new();
        let mut daemon = Bus(Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!("--address=unix:path={}/bus", dir.path().display()))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap());
        let mut address = String::new();
        BufReader::new(daemon.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let connect = || {
            gio::DBusConnection::for_address_sync(
                address.trim(),
                DBusConnectionFlags::AUTHENTICATION_CLIENT
                    | DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                None,
                gio::Cancellable::NONE,
            )
            .unwrap()
        };
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let owner = connect();
                let reply = owner
                    .call_sync(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        "org.freedesktop.DBus",
                        "RequestName",
                        Some(&("org.freedesktop.login1", 0u32).to_variant()),
                        None,
                        gio::DBusCallFlags::NONE,
                        3000,
                        gio::Cancellable::NONE,
                    )
                    .unwrap();
                assert_eq!(reply.get::<(u32,)>(), Some((1,)));
                let receiver = connect();
                let sleep = Sleep::default();
                let proxy = subscribe(&receiver, &gio::Cancellable::new(), &sleep).unwrap();
                let signals = Arc::new(AtomicU8::new(0));
                let count = signals.clone();
                proxy.connect_g_signal(move |_, _, _, _| {
                    count.fetch_add(1, SeqCst);
                });
                let emit = |sender: &gio::DBusConnection, asleep| {
                    sender
                        .emit_signal(
                            None,
                            "/org/freedesktop/login1",
                            "org.freedesktop.login1.Manager",
                            "PrepareForSleep",
                            Some(&(asleep,).to_variant()),
                        )
                        .unwrap();
                    sender.flush_sync(gio::Cancellable::NONE).unwrap();
                };
                let wait = |expected| {
                    let deadline = glib::timeout_source_new(
                        Duration::from_secs(3),
                        None,
                        glib::Priority::DEFAULT,
                        || glib::ControlFlow::Break,
                    );
                    deadline.attach(Some(&context));
                    while sleep.0.load(SeqCst) != expected {
                        assert!(!deadline.is_destroyed(), "missing D-Bus notification");
                        context.iteration(true);
                    }
                    deadline.destroy();
                };
                emit(&owner, true);
                wait(ASLEEP | RESET);
                emit(&receiver, false);
                emit(&owner, false);
                wait(RESET);
                assert!(sleep.awake_after_reset());
                emit(&owner, true);
                wait(ASLEEP | RESET);
                owner.close_sync(gio::Cancellable::NONE).unwrap();
                wait(UNAVAILABLE | RESET);
                assert_eq!(signals.load(SeqCst), 3);
                assert!(sleep.awake_after_reset());
            })
            .unwrap();
    }
}
