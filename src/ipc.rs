//! Linux Unix-stream transport. Each readiness event does bounded work.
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
const BUFFER: usize = 4096;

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

/// A handler receives an arbitrary stream fragment and a fixed reply buffer.
/// It must return promptly with the number of bytes to enqueue (zero for none).
pub type Handler = fn(&[u8], &mut [u8]) -> usize;

pub struct Server {
    endpoint: Endpoint,
    wake: UnixStream,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl Server {
    pub fn start(stop: Arc<AtomicBool>, handler: Handler) -> Result<Self, String> {
        Self::start_at(&daemon_lock::runtime_path()?, stop, handler)
    }

    fn start_at(runtime: &Path, stop: Arc<AtomicBool>, handler: Handler) -> Result<Self, String> {
        let instance = daemon_lock::acquire_at(runtime)?;
        let (endpoint, listener) = Endpoint::bind(instance)
            .map_err(|e| format!("bind {}/voxd/voxd.sock: {e}", runtime.display()))?;
        let (wake, interrupt) = UnixStream::pair().map_err(|e| format!("IPC wakeup: {e}"))?;
        let thread = thread::Builder::new()
            .name("voxd-ipc".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| serve(listener, interrupt, handler))
                    .unwrap_or_else(|_| Err(io::Error::other("transport thread panicked")));
                if result.is_err() {
                    stop.store(true, Ordering::Relaxed);
                }
                result
            })
            .map_err(|e| format!("start IPC: {e}"))?;
        Ok(Self {
            endpoint,
            wake,
            thread: Some(thread),
        })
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
    reply: [u8; BUFFER],
    pending: std::ops::Range<usize>,
}

impl Client {
    fn advance(&mut self, handler: Handler) -> io::Result<bool> {
        if self.pending.is_empty() {
            let mut input = [0; BUFFER];
            let count = self.stream.read(&mut input)?;
            if count == 0 {
                return Ok(false);
            }
            self.pending = 0..handler(&input[..count], &mut self.reply);
            if self.pending.end > BUFFER {
                return Ok(false);
            }
        } else {
            let count = self.stream.write(&self.reply[self.pending.clone()])?;
            if count == 0 {
                return Ok(false);
            }
            self.pending.start += count;
        }
        Ok(true)
    }
}

fn serve(listener: UnixListener, interrupt: UnixStream, handler: Handler) -> io::Result<()> {
    let mut clients: Vec<Client> = Vec::with_capacity(MAX_CLIENTS);
    loop {
        let mut fds = Vec::with_capacity(MAX_CLIENTS + 2);
        fds.push(PollFd::new(interrupt.as_fd(), PollFlags::POLLIN));
        fds.push(PollFd::new(listener.as_fd(), PollFlags::POLLIN));
        for client in &clients {
            let interest = if client.pending.is_empty() {
                PollFlags::POLLIN
            } else {
                PollFlags::POLLOUT
            };
            fds.push(PollFd::new(client.stream.as_fd(), interest));
        }
        match poll(&mut fds, PollTimeout::NONE) {
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(_) => (),
        }
        if fds[0].any() == Some(true) {
            return Ok(());
        }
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
        // Reverse iteration keeps the indices valid when removing a peer.
        for index in (0..clients.len()).rev() {
            if ready[index] {
                match clients[index].advance(handler) {
                    Ok(true) => (),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    _ => {
                        clients.swap_remove(index);
                    }
                }
            }
        }
        if accept {
            match listener.accept() {
                Ok((stream, _)) if clients.len() < MAX_CLIENTS => {
                    stream.set_nonblocking(true)?;
                    clients.push(Client {
                        stream,
                        reply: [0; BUFFER],
                        pending: 0..0,
                    });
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
mod tests;
