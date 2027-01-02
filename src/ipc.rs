//! Linux Unix-stream transport. Each readiness event does bounded work.
pub(crate) mod diagnostics;
mod dispatch;
use diagnostics::{Counts, Reports};
pub mod framing;
pub mod protocol;
pub(crate) mod subscriptions;

use subscriptions::{Feed, Subscription};

use crate::daemon_lock::{self, Instance};
use nix::{
    errno::Errno,
    libc,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{self, AddressFamily, SockFlag, SockType, UnixAddr, sockopt::PeerCredentials},
    unistd::geteuid,
};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

pub const MAX_CLIENTS: usize = 8;
pub const READ_LIMIT: Duration = Duration::from_secs(5);
const WRITE_LIMIT: Duration = Duration::from_secs(2);
const REQUESTS_PER_SECOND: u16 = 128;

// Linux has no bindat. Keep every lookup relative to the validated directory,
// even if an ancestor is moved while the daemon is running.
fn socket_path(directory: &File) -> PathBuf {
    format!("/proc/self/fd/{}/voxd.sock", directory.as_raw_fd()).into()
}

fn inspect(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_socket() || meta.uid() != geteuid().as_raw() || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected an owned, single-link socket",
        ));
    }
    Ok(file)
}

// A blocking connect can hang on a full accept queue. Linux returns EAGAIN
// for that case. Only ECONNREFUSED is evidence of a stale stream socket.
fn dial(socket: &File) -> io::Result<UnixStream> {
    let path = format!("/proc/self/fd/{}", socket.as_raw_fd());
    let address = UnixAddr::new(path.as_str())?;
    let fd = socket::socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    socket::connect(fd.as_raw_fd(), &address)?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

// SO_PEERCRED is a kernel snapshot taken at connect/listen time. Fail
// closed if the kernel cannot supply the remote effective UID.
fn authorize(stream: &UnixStream, expected: u32) -> io::Result<()> {
    let credentials = socket::getsockopt(stream, PeerCredentials)?;
    if credentials.uid() != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC peer UID mismatch",
        ));
    }
    Ok(())
}

fn verify_mode(socket: &File) -> io::Result<()> {
    if socket.metadata()?.mode() & 0o7777 != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected mode 0600",
        ));
    }
    Ok(())
}

/// Connect to the current user's daemon. Callers own the returned byte stream.
pub fn connect() -> Result<UnixStream, String> {
    connect_at(&daemon_lock::runtime_path()?)
}

fn connect_at(runtime: &Path) -> Result<UnixStream, String> {
    let dir = daemon_lock::directory(runtime, false)?;
    let path = socket_path(&dir);
    let connect = || {
        let socket = inspect(&path)?;
        verify_mode(&socket)?;
        let stream = dial(&socket)?;
        authorize(&stream, geteuid().as_raw())?;
        Ok::<_, io::Error>(stream)
    };
    connect().map_err(|e| format!("connect voxd.sock: {e}"))
}

fn remove_matching(path: &Path, socket: &File) -> io::Result<()> {
    let current = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let expected = socket.metadata()?;
    if (current.dev(), current.ino()) != (expected.dev(), expected.ino()) {
        return Err(io::Error::other("voxd.sock was replaced"));
    }
    fs::remove_file(path)
}

struct Endpoint {
    _instance: Instance,
    path: PathBuf,
    socket: File,
    removed: bool,
}

impl Endpoint {
    fn bind(instance: Instance) -> io::Result<(Self, UnixListener)> {
        let path = socket_path(&instance.directory);
        match inspect(&path) {
            Ok(old) => match dial(&old) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    remove_matching(&path, &old)?
                }
                Err(e) => return Err(e),
                Ok(_) => return Err(io::Error::new(io::ErrorKind::AddrInUse, "active listener")),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(&path)?;
        let socket = inspect(&path)?;
        let endpoint = Self {
            _instance: instance,
            path,
            socket,
            removed: false,
        };
        fs::set_permissions(
            format!("/proc/self/fd/{}", endpoint.socket.as_raw_fd()),
            Permissions::from_mode(0o600),
        )?;
        verify_mode(&endpoint.socket)?;
        listener.set_nonblocking(true)?;
        Ok((endpoint, listener))
    }

    fn cleanup(&mut self) -> io::Result<()> {
        if !self.removed {
            self.removed = true;
            remove_matching(&self.path, &self.socket)?;
        }
        Ok(())
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

use crate::runtime::{self, State};
use dispatch::{Action, Context, Pending};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

type Handler = fn(&[u8], &Context) -> Action;

pub struct Server {
    pub(crate) feed: Arc<Feed>,
    pub(crate) state: Arc<Mutex<State>>,
    counts: Arc<Counts>,
    pub(crate) metrics: Arc<crate::metrics::Metrics>,
    endpoint: Endpoint,
    wake: UnixStream,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl Server {
    pub(crate) fn reports(&self) -> Reports {
        Reports {
            counts: self.counts.clone(),
            next: Instant::now(),
            previous: Default::default(),
        }
    }

    pub fn start(stop: Arc<AtomicBool>) -> Result<(Self, runtime::Requests), String> {
        Self::start_at(&daemon_lock::runtime_path()?, stop, dispatch::dispatch)
    }

    fn start_at(
        runtime: &Path,
        stop: Arc<AtomicBool>,
        handler: Handler,
    ) -> Result<(Self, runtime::Requests), String> {
        let instance = daemon_lock::acquire_at(runtime)?;
        let (endpoint, listener) = Endpoint::bind(instance)
            .map_err(|e| format!("bind {}/voxd/voxd.sock: {e}", runtime.display()))?;
        let (wake, interrupt) = UnixStream::pair().map_err(|e| format!("IPC wakeup: {e}"))?;
        wake.set_nonblocking(true)
            .map_err(|e| format!("IPC wakeup: {e}"))?;
        let (control, requests) = runtime::controls();
        let feed = Arc::new(Feed::new(
            requests.sleep.clone(),
            wake.try_clone().map_err(|e| format!("IPC wakeup: {e}"))?,
        ));
        let events = feed.clone();
        let counts = Arc::new(Counts::default());
        let metrics = Arc::new(crate::metrics::Metrics::default());
        let ipc_counts = counts.clone();
        let state = Arc::new(Mutex::new(State::Starting));
        let context = Context {
            control,
            metrics: metrics.clone(),
            counts: counts.clone(),
            state: state.clone(),
            started: Instant::now(),
            stop: stop.clone(),
        };
        let thread = thread::Builder::new()
            .name("voxd-ipc".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    serve(listener, interrupt, handler, context, events, ipc_counts)
                })
                .unwrap_or_else(|_| Err(io::Error::other("transport thread panicked")));
                if result.is_err() {
                    stop.store(true, Ordering::Relaxed);
                }
                result
            })
            .map_err(|e| format!("start IPC: {e}"))?;
        Ok((
            Self {
                state,
                feed,
                counts,
                metrics,
                endpoint,
                wake,
                thread: Some(thread),
            },
            requests,
        ))
    }

    pub fn shutdown(&mut self) -> Result<(), String> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        let _ = self.wake.shutdown(std::net::Shutdown::Both);
        let result = thread
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("IPC join failed")));
        let cleanup = self.endpoint.cleanup();
        result
            .and(cleanup)
            .map_err(|e| format!("IPC voxd.sock: {e}"))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct Client {
    stream: UnixStream,
    incoming: framing::Incoming,
    reply: Arc<[u8]>,
    subscription: Option<Subscription>,
    event_session: Option<u64>,
    // One operation at a time. Partial reads and writes never renew this budget.
    deadline: Option<Instant>,
    window: Instant,
    requests: u16,
    written: usize,
    pending: Option<Pending>,
    stop_after_reply: bool,
}

impl Client {
    fn new(stream: UnixStream) -> Self {
        let now = Instant::now();
        Self {
            stream,
            incoming: framing::Incoming::default(),
            reply: Arc::default(),
            subscription: None,
            event_session: None,
            deadline: Some(now + READ_LIMIT),
            window: now,
            requests: 0,
            written: 0,
            pending: None,
            stop_after_reply: false,
        }
    }

    fn allow_request(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window) >= Duration::from_secs(1) {
            self.window = now;
            self.requests = 0;
        }
        if self.requests == REQUESTS_PER_SECOND {
            return false;
        }
        self.requests += 1;
        true
    }

    fn expired(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }

    fn prepare(&mut self, feed: &Feed, now: Instant) -> bool {
        if let Some(subscription) = &self.subscription {
            if subscription.overflowed() {
                return false;
            }
            // A partially written frame must finish to preserve framing.
            if self.written == 0 && self.event_session.is_some_and(|id| id != feed.session()) {
                self.reply = Arc::default();
                self.event_session = None;
                self.deadline = None;
            }
            if self.reply.is_empty()
                && let Some(frame) = subscription.next(feed)
            {
                self.reply = frame.bytes;
                self.written = 0;
                self.event_session = Some(frame.session);
            }
        }
        if !self.reply.is_empty() {
            let limit = if self.stop_after_reply {
                Duration::from_secs(1)
            } else {
                WRITE_LIMIT
            };
            self.deadline.get_or_insert(now + limit);
        }
        !self.expired(now)
    }

    fn write_reply(&mut self, context: &Context) -> io::Result<bool> {
        let count = self.stream.write(&self.reply[self.written..])?;
        if count == 0 {
            return Ok(false);
        }
        self.written += count;
        if self.written == self.reply.len() {
            self.reply = Arc::default();
            self.event_session = None;
            self.deadline = self
                .subscription
                .is_none()
                .then(|| Instant::now() + READ_LIMIT);
            if std::mem::take(&mut self.stop_after_reply) {
                context.stop.store(true, Ordering::Relaxed);
            }
        }
        Ok(true)
    }

    fn respond(&mut self, action: Action, feed: &Feed, counts: &Counts) -> io::Result<()> {
        let response = match action {
            Action::Subscribe(id) => {
                self.subscription = feed.subscribe();
                if self.subscription.is_some() {
                    dispatch::success(id, protocol::ResultValue::Subscribed)
                } else {
                    dispatch::error(
                        Some(id),
                        protocol::ErrorCode::Busy,
                        "Subscriber limit reached",
                    )
                }
            }
            Action::Reply(response) => response,
            Action::Wait(pending) => {
                self.pending = Some(pending);
                return Ok(());
            }
            Action::Stop(response) => {
                self.stop_after_reply = true;
                response
            }
        };
        counts.record(&response);
        self.reply = framing::encode(&response)?.into();
        Ok(())
    }

    fn advance(
        &mut self,
        handler: Handler,
        context: &Context,
        feed: &Feed,
        counts: &Counts,
    ) -> io::Result<bool> {
        if self.reply.is_empty() {
            // Subscriptions are dedicated one-way streams. EOF or additional
            // input closes the subscription.
            if self.subscription.is_some() {
                return Ok(false);
            }
            match self.incoming.advance(&mut self.stream)? {
                framing::Progress::Closed => return Ok(false),
                framing::Progress::Partial => (),
                framing::Progress::Complete => {
                    if !self.allow_request(Instant::now()) {
                        counts.limited.fetch_add(1, Ordering::Relaxed);
                        return Ok(false);
                    }
                    self.deadline = None;
                    counts.requests.fetch_add(1, Ordering::Relaxed);
                    let action = handler(&self.incoming.take(), context);
                    self.respond(action, feed, counts)?;
                    self.written = 0;
                }
            }
        } else {
            if self.written == 0 && self.event_session.is_some_and(|id| id != feed.session()) {
                return Ok(true);
            }
            return self.write_reply(context);
        }
        Ok(true)
    }
}

fn serve(
    listener: UnixListener,
    mut interrupt: UnixStream,
    handler: Handler,
    context: Context,
    feed: Arc<Feed>,
    counts: Arc<Counts>,
) -> io::Result<()> {
    let mut clients: Vec<Client> = Vec::with_capacity(MAX_CLIENTS);
    let mut accept_after = Instant::now();
    loop {
        // Check bounded acknowledgements only while a transition is outstanding.
        let now = Instant::now();
        let accepting = now >= accept_after;
        let mut next = (!accepting).then_some(accept_after);
        clients.retain_mut(|client| {
            if !client.prepare(&feed, now) {
                if client.stop_after_reply {
                    context.stop.store(true, Ordering::Relaxed);
                }
                let counter = if client.expired(now) {
                    &counts.expired
                } else {
                    &counts.limited
                };
                counter.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            true
        });
        for client in &mut clients {
            if let Some(response) = client.pending.as_ref().and_then(Pending::check) {
                client.pending = None;
                client.reply = framing::encode(&response)?.into();
                client.deadline = Some(now + WRITE_LIMIT);
            }
            let deadline = if client.pending.is_some() {
                Some(now + Duration::from_millis(25))
            } else {
                client.deadline
            };
            if let Some(deadline) = deadline {
                next = Some(deadline.min(next.unwrap_or(deadline)));
            }
        }
        let timeout = next.map_or(PollTimeout::NONE, |deadline| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            PollTimeout::try_from(remaining.max(Duration::from_millis(1)))
                .unwrap_or(PollTimeout::MAX)
        });
        let mut fds = Vec::with_capacity(MAX_CLIENTS + 2);
        fds.push(PollFd::new(interrupt.as_fd(), PollFlags::POLLIN));
        fds.push(PollFd::new(
            listener.as_fd(),
            if accepting {
                PollFlags::POLLIN
            } else {
                PollFlags::empty()
            },
        ));
        for client in &clients {
            let interest = if client.pending.is_some() {
                PollFlags::empty()
            } else if client.reply.is_empty() {
                PollFlags::POLLIN
            } else {
                PollFlags::POLLOUT
            };
            fds.push(PollFd::new(client.stream.as_fd(), interest));
        }
        match poll(&mut fds, timeout) {
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(_) => (),
        }
        let notified = fds[0].any() == Some(true);
        let events = fds[1].revents().unwrap_or(PollFlags::POLLERR);
        if events.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
            return Err(io::Error::other("listener unavailable"));
        }
        let accept = events.contains(PollFlags::POLLIN);
        let mut ready = [false; MAX_CLIENTS];
        for (slot, fd) in ready.iter_mut().zip(&fds[2..]) {
            *slot = fd.any() == Some(true);
        }
        drop(fds);
        if notified {
            match interrupt.read(&mut [0; 256]) {
                Ok(0) => {
                    // ASR has joined. Give final completions a bounded,
                    // nonblocking flush before closing the streams.
                    for client in &mut clients {
                        for _ in 0..=subscriptions::CAPACITY {
                            if client.subscription.is_none()
                                || !client.prepare(&feed, Instant::now())
                                || client.reply.is_empty()
                                || !matches!(client.write_reply(&context), Ok(true))
                            {
                                break;
                            }
                        }
                    }
                    return Ok(());
                }
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        // Reverse iteration keeps the indices valid when removing a peer.
        for index in (0..clients.len()).rev() {
            if ready[index] && !clients[index].expired(Instant::now()) {
                if clients[index].pending.is_some() {
                    // Only hangup/error can fire with an empty interest mask.
                    clients.swap_remove(index);
                    continue;
                }
                match clients[index].advance(handler, &context, &feed, &counts) {
                    Ok(true) => (),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    result => {
                        if result.is_err_and(|e| {
                            matches!(
                                e.kind(),
                                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                            )
                        }) {
                            counts.invalid.fetch_add(1, Ordering::Relaxed);
                        }
                        if clients.swap_remove(index).stop_after_reply {
                            context.stop.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        if accept {
            match listener.accept() {
                Ok((stream, _)) if clients.len() < MAX_CLIENTS => {
                    if authorize(&stream, geteuid().as_raw()).is_err() {
                        counts.unauthorized.fetch_add(1, Ordering::Relaxed);
                    } else if stream.set_nonblocking(true).is_ok() {
                        counts.connections.fetch_add(1, Ordering::Relaxed);
                        clients.push(Client::new(stream));
                    }
                }
                Ok(_) => {
                    counts.limited.fetch_add(1, Ordering::Relaxed);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                    ) => {}
                // A process or kernel resource shortage must not spin on a
                // readable listener or stop established clients and capture.
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::ENOBUFS)
                    ) =>
                {
                    counts.limited.fetch_add(1, Ordering::Relaxed);
                    accept_after = Instant::now() + Duration::from_millis(250);
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
