use super::*;
use std::{
    os::unix::fs::{DirBuilderExt, symlink},
    sync::atomic::AtomicUsize,
    time::Duration,
};

struct Runtime(PathBuf);

impl Runtime {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voxd-uds-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("voxd/voxd.sock")
    }

    fn start(&self) -> Result<Server, String> {
        Server::start_at(&self.0, Arc::new(AtomicBool::new(false)), |input, reply| {
            reply[..input.len()].copy_from_slice(input);
            input.len()
        })
    }

    fn peer(&self) -> UnixStream {
        let peer = connect_at(&self.0).unwrap();
        let timeout = Some(Duration::from_secs(3));
        peer.set_read_timeout(timeout).unwrap();
        peer.set_write_timeout(timeout).unwrap();
        peer
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn exchange(peer: &mut UnixStream, data: &[u8]) {
    peer.write_all(data).unwrap();
    let mut bytes = vec![0; data.len()];
    peer.read_exact(&mut bytes).unwrap();
    assert_eq!(bytes, data);
}

#[test]
fn private_stream_and_idempotent_shutdown_before_unlock() {
    let dir = Runtime::new();
    assert!(connect_at(&dir.0).is_err());
    assert!(!dir.0.join("voxd").exists());
    let mut server = dir.start().unwrap();
    let path = dir.socket();
    assert_eq!(
        fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    let mut peer = dir.peer();
    exchange(&mut peer, &[0xff; 2 * BUFFER + 1]);
    exchange(&mut peer, &[0, 32, 0, 128]);
    server.shutdown().unwrap();
    server.shutdown().unwrap();
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert!(!path.exists());
    assert!(dir.start().err().unwrap().contains("already running"));
    drop(server);
    drop(dir.start().unwrap());
    assert!(!path.exists());
}

#[test]
fn concurrent_clients_have_independent_buffers_and_a_hard_limit() {
    let dir = Runtime::new();
    let _server = dir.start().unwrap();
    let mut peers: Vec<_> = (0..MAX_CLIENTS).map(|_| dir.peer()).collect();
    for (id, peer) in peers.iter_mut().enumerate() {
        peer.write_all(&[id as u8]).unwrap();
    }
    for (id, peer) in peers.iter_mut().enumerate() {
        let mut byte = [0];
        peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [id as u8]);
    }
    assert_eq!(dir.peer().read(&mut [0]).unwrap(), 0);
    exchange(&mut peers[0], b"still connected");
}

#[test]
fn backpressured_peer_does_not_block_other_clients_or_shutdown() {
    let dir = Runtime::new();
    let mut server = dir.start().unwrap();
    let mut stalled = dir.peer();
    stalled.set_nonblocking(true).unwrap();
    let mut blocked = false;
    for _ in 0..4096 {
        match stalled.write(&[1; BUFFER]) {
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                blocked = true;
                break;
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert!(blocked);
    exchange(&mut dir.peer(), b"responsive");
    server.shutdown().unwrap();
    assert!(!dir.socket().exists());
}

#[test]
fn only_stale_sockets_are_reclaimed() {
    let dir = Runtime::new();
    let path = dir.socket();
    daemon_lock::directory(&dir.0, true).unwrap();
    let listener = UnixListener::bind(&path).unwrap();
    let original = fs::metadata(&path).unwrap();
    assert!(dir.start().err().unwrap().contains("active listener"));
    assert_eq!(fs::metadata(&path).unwrap().ino(), original.ino());
    drop(listener);
    let _server = dir.start().unwrap();
    exchange(&mut dir.peer(), b"restarted");
}

#[test]
fn refuses_unrelated_entries_and_preserves_replacement_listener() {
    let dir = Runtime::new();
    let path = dir.socket();
    daemon_lock::directory(&dir.0, true).unwrap();
    fs::write(&path, b"keep").unwrap();
    assert!(dir.start().is_err());
    assert_eq!(fs::read(&path).unwrap(), b"keep");
    fs::remove_file(&path).unwrap();
    let target = dir.0.join("other");
    drop(UnixListener::bind(&target).unwrap());
    symlink(&target, &path).unwrap();
    assert!(dir.start().is_err());
    assert!(path.is_symlink() && target.exists());
    fs::remove_file(&path).unwrap();
    let mut server = dir.start().unwrap();
    fs::remove_file(&path).unwrap();
    let _replacement = UnixListener::bind(&path).unwrap();
    assert!(server.shutdown().unwrap_err().contains("replaced"));
    drop(server);
    UnixStream::connect(&path).unwrap();
}

#[test]
fn full_accept_queue_is_not_a_stale_socket() {
    let dir = Runtime::new();
    daemon_lock::directory(&dir.0, true).unwrap();
    let path = dir.socket();
    let listener = UnixListener::bind(&path).unwrap();
    // SAFETY: reconfigure the backlog of our live listener. On Linux a
    // backlog of zero allows one queued peer before connect returns EAGAIN.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let _queued = UnixStream::connect(&path).unwrap();
    let socket = inspect(&path).unwrap();
    assert_eq!(dial(&socket).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert!(dir.start().is_err());
    assert_eq!(
        fs::metadata(path).unwrap().ino(),
        socket.metadata().unwrap().ino()
    );
}

#[test]
fn worker_failure_requests_stop_and_still_cleans_up() {
    let dir = Runtime::new();
    let stop = Arc::new(AtomicBool::new(false));
    let mut server = Server::start_at(&dir.0, stop.clone(), |_, _| panic!("test failure")).unwrap();
    let mut peer = dir.peer();
    peer.write_all(b"x").unwrap();
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert!(
        server
            .shutdown()
            .unwrap_err()
            .contains("transport thread panicked")
    );
    assert!(stop.load(Ordering::Relaxed));
    assert!(!dir.socket().exists());
}
