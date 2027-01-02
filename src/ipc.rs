//! Linux Unix-stream transport. Each readiness event does bounded work.
mod dispatch;
pub mod framing;
pub mod protocol;
pub(crate) mod subscriptions;

use subscriptions::{Feed, Subscription};

use crate::daemon_lock::{self, Instance};
use nix::{
    errno::Errno,
    libc,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    unistd::geteuid,
};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd},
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
    let path = PathBuf::from(format!("/proc/self/fd/{}", socket.as_raw_fd()));
    let bytes = path.as_os_str().as_encoded_bytes();
    // SAFETY: sockaddr_un is a plain C struct. The zeroed tail terminates sun_path.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as _;
    if bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    for (dest, byte) in address.sun_path.iter_mut().zip(bytes) {
        *dest = *byte as _;
    }
    // SAFETY: socket returns a fresh descriptor. Transfer ownership exactly once.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: the complete initialized address lives through this call.
    if unsafe {
        libc::connect(
            fd,
            std::ptr::from_ref(&address).cast(),
            std::mem::size_of_val(&address) as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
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
        if socket.metadata()?.mode() & 0o7777 != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected mode 0600",
            ));
        }
        dial(&socket)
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
    endpoint: Endpoint,
    wake: UnixStream,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl Server {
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
        let feed = Arc::new(Feed::new(
            wake.try_clone().map_err(|e| format!("IPC wakeup: {e}"))?,
        ));
        let events = feed.clone();
        let (control, requests) = runtime::controls();
        let state = Arc::new(Mutex::new(State::Starting));
        let context = Context {
            control,
            state: state.clone(),
            started: Instant::now(),
            stop: stop.clone(),
        };
        let thread = thread::Builder::new()
            .name("voxd-ipc".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    serve(listener, interrupt, handler, context, events)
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
    write_deadline: Option<Instant>,
    written: usize,
    pending: Option<Pending>,
    stop_deadline: Option<Instant>,
}

impl Client {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            incoming: framing::Incoming::default(),
            reply: Arc::default(),
            subscription: None,
            event_session: None,
            write_deadline: None,
            written: 0,
            pending: None,
            stop_deadline: None,
        }
    }

    fn prepare(&mut self, feed: &Feed, now: Instant) -> bool {
        let Some(subscription) = &self.subscription else {
            return true;
        };
        if subscription.overflowed() {
            return false;
        }
        let session = feed.session();
        // A partially written frame must finish to preserve framing.
        if self.written == 0 && self.event_session.is_some_and(|id| id != session) {
            self.reply = Arc::default();
            self.event_session = None;
            self.write_deadline = None;
        }
        if self.reply.is_empty()
            && let Some(frame) = subscription.next(feed)
        {
            self.reply = frame.bytes;
            self.written = 0;
            self.event_session = Some(session);
        }
        if !self.reply.is_empty() {
            let deadline = self
                .write_deadline
                .get_or_insert(now + Duration::from_secs(2));
            return now < *deadline;
        }
        true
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
            self.write_deadline = None;
            if self.stop_deadline.take().is_some() {
                context.stop.store(true, Ordering::Relaxed);
            }
        }
        Ok(true)
    }

    fn advance(&mut self, handler: Handler, context: &Context, feed: &Feed) -> io::Result<bool> {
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
                    let payload = self.incoming.take();
                    match handler(&payload, context) {
                        Action::Subscribe(id) => {
                            self.subscription = feed.subscribe();
                            let response = if self.subscription.is_some() {
                                dispatch::success(id, protocol::ResultValue::Subscribed)
                            } else {
                                dispatch::error(
                                    Some(id),
                                    protocol::ErrorCode::Busy,
                                    "Subscriber limit reached",
                                )
                            };
                            self.reply = framing::encode(&response)?.into();
                        }
                        Action::Reply(response) => self.reply = framing::encode(&response)?.into(),
                        Action::Wait(pending) => self.pending = Some(pending),
                        Action::Stop(response) => {
                            self.reply = framing::encode(&response)?.into();
                            self.stop_deadline = Some(Instant::now() + Duration::from_secs(1));
                        }
                    }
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
) -> io::Result<()> {
    let mut clients: Vec<Client> = Vec::with_capacity(MAX_CLIENTS);
    loop {
        // Check bounded acknowledgements only while a transition is outstanding.
        let now = Instant::now();
        clients.retain_mut(|client| client.prepare(&feed, now));
        let mut timeout_ms = None;
        for client in &mut clients {
            if let Some(response) = client.pending.as_ref().and_then(Pending::check) {
                client.pending = None;
                client.reply = framing::encode(&response)?.into();
            }
            if client
                .stop_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                context.stop.store(true, Ordering::Relaxed);
                client.stop_deadline = None;
            }
            if client.pending.is_some() || client.stop_deadline.is_some() {
                timeout_ms = Some(25u16);
            }
        }
        if let Some(deadline) = clients.iter().filter_map(|c| c.write_deadline).min() {
            let millis = deadline.saturating_duration_since(now).as_millis() as u16;
            timeout_ms = Some(millis.max(1).min(timeout_ms.unwrap_or(u16::MAX)));
        }
        let timeout = timeout_ms.map_or(PollTimeout::NONE, PollTimeout::from);
        let mut fds = Vec::with_capacity(MAX_CLIENTS + 2);
        fds.push(PollFd::new(interrupt.as_fd(), PollFlags::POLLIN));
        fds.push(PollFd::new(listener.as_fd(), PollFlags::POLLIN));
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
            if ready[index] {
                if clients[index].pending.is_some() {
                    // Only hangup/error can fire with an empty interest mask.
                    clients.swap_remove(index);
                    continue;
                }
                match clients[index].advance(handler, &context, &feed) {
                    Ok(true) => (),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    _ => {
                        if clients.swap_remove(index).stop_deadline.is_some() {
                            context.stop.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        if accept {
            match listener.accept() {
                Ok((stream, _)) if clients.len() < MAX_CLIENTS => {
                    stream.set_nonblocking(true)?;
                    clients.push(Client::new(stream));
                }
                Ok(_) => (), // Close excess connections immediately.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
