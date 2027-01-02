use super::*;
use framing::{MAX_PAYLOAD, read_message, write_message};
use protocol::{ErrorCode, Method, Outcome, Request, Response, ResultValue, VERSION};
use std::{
    io::Read,
    os::unix::fs::{DirBuilderExt, symlink},
    sync::atomic::AtomicUsize,
    time::Duration,
};

pub(crate) struct Runtime(PathBuf);

impl Runtime {
    pub(crate) fn new() -> Self {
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
        Server::start_at(
            &self.0,
            Arc::new(AtomicBool::new(false)),
            dispatch::dispatch,
        )
        .map(|(server, _)| server)
    }

    pub(crate) fn controlled(&self, stop: Arc<AtomicBool>) -> (Server, runtime::Requests) {
        Server::start_at(&self.0, stop, dispatch::dispatch).unwrap()
    }

    pub(crate) fn peer(&self) -> UnixStream {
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

fn ping(id: u64) -> Request {
    Request {
        version: VERSION,
        id,
        method: Method::Ping,
    }
}

fn expect_pong(peer: &mut UnixStream, id: u64) {
    assert_eq!(
        read_message::<Response>(peer).unwrap(),
        Response {
            version: VERSION,
            id: Some(id),
            outcome: Outcome::Ok {
                result: ResultValue::Pong
            },
        }
    );
}

fn exchange(peer: &mut UnixStream, id: u64) {
    write_message(peer, &ping(id)).unwrap();
    expect_pong(peer, id);
}

fn raw_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(payload);
    frame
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
    exchange(&mut peer, 0);
    exchange(&mut peer, u64::MAX);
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
        write_message(peer, &ping(id as u64)).unwrap();
    }
    for (id, peer) in peers.iter_mut().enumerate() {
        expect_pong(peer, id as u64);
    }
    assert_eq!(dir.peer().read(&mut [0]).unwrap(), 0);
    exchange(&mut peers[0], 98);
}

#[test]
fn backpressured_peer_does_not_block_other_clients_or_shutdown() {
    let dir = Runtime::new();
    let mut server = dir.start().unwrap();
    let mut stalled = dir.peer();
    stalled.set_nonblocking(true).unwrap();
    let mut blocked = false;
    let frame = framing::encode(&ping(1)).unwrap();
    let mut offset = 0;
    for _ in 0..65536 {
        match stalled.write(&frame[offset..]) {
            Ok(count) => offset = (offset + count) % frame.len(),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                blocked = true;
                break;
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert!(blocked);
    exchange(&mut dir.peer(), 99);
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
    exchange(&mut dir.peer(), 100);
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
    let (mut server, _) =
        Server::start_at(&dir.0, stop.clone(), |_, _| panic!("test failure")).unwrap();
    let mut peer = dir.peer();
    write_message(&mut peer, &ping(1)).unwrap();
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

#[test]
fn fragmented_and_pipelined_frames_keep_request_order() {
    let dir = Runtime::new();
    let _server = dir.start().unwrap();
    let mut peer = dir.peer();
    let mut payload = serde_json::to_vec(&ping(42)).unwrap();
    payload.resize(MAX_PAYLOAD, b' ');
    let mut frames = raw_frame(&payload);
    frames.extend(framing::encode(&ping(7)).unwrap());
    peer.write_all(&frames[..2]).unwrap();
    exchange(&mut dir.peer(), 123);
    for chunk in frames[2..].chunks(4096) {
        peer.write_all(chunk).unwrap();
    }
    expect_pong(&mut peer, 42);
    expect_pong(&mut peer, 7);
}

#[test]
fn validation_errors_are_structured_without_echoing_input() {
    let dir = Runtime::new();
    let _server = dir.start().unwrap();
    let mut peer = dir.peer();
    for (payload, id, code) in [
        (
            r#"{"version":1,"id":7,"method":{"ping":null}}"#,
            None,
            ErrorCode::InvalidRequest,
        ),
        ("secret malformed JSON", None, ErrorCode::InvalidRequest),
        (
            r#"{"version":1,"id":"secret","method":"ping"}"#,
            None,
            ErrorCode::InvalidRequest,
        ),
        (
            r#"{"version":1,"id":2,"method":"secret"}"#,
            Some(2),
            ErrorCode::UnknownMethod,
        ),
        (
            r#"{"version":9,"id":3,"method":"ping"}"#,
            Some(3),
            ErrorCode::UnsupportedVersion,
        ),
    ] {
        peer.write_all(&raw_frame(payload.as_bytes())).unwrap();
        let response = read_message::<Response>(&mut peer).unwrap();
        assert_eq!(response.version, VERSION);
        assert_eq!(response.id, id);
        assert!(matches!(&response.outcome, Outcome::Error { error } if error.code == code));
        assert!(!serde_json::to_string(&response).unwrap().contains("secret"));
    }
    exchange(&mut peer, 4);
}

#[test]
fn framing_violations_close_only_the_offending_connection() {
    use std::net::Shutdown;
    let dir = Runtime::new();
    let _server = dir.start().unwrap();
    let mut healthy = dir.peer();
    let oversized = (MAX_PAYLOAD as u32 + 1).to_be_bytes();
    for frame in [&oversized[..], &[0, 0, 0, 0], &[0, 0], &[0, 0, 0, 5, b'{']] {
        let mut peer = dir.peer();
        peer.write_all(frame).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        exchange(&mut healthy, 1);
    }
}

#[test]
fn wire_encoding_and_blocking_helpers() {
    let request = ping(5);
    let payload = br#"{"version":1,"id":5,"method":"ping"}"#;
    let frame = raw_frame(payload);
    assert_eq!(framing::encode(&request).unwrap(), frame);
    assert_eq!(
        read_message::<Request>(&mut frame.as_slice()).unwrap(),
        request
    );
    let dir = Runtime::new();
    let _server = dir.start().unwrap();
    let mut peer = dir.peer();
    peer.write_all(&frame).unwrap();
    let response: Response = read_message(&mut peer).unwrap();
    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        serde_json::json!({
            "version":1, "id":5, "status":"ok", "result":"pong"
        })
    );
    let oversized = (MAX_PAYLOAD as u32 + 1).to_be_bytes();
    assert_eq!(
        read_message::<Request>(&mut oversized.as_slice())
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        read_message::<Request>(&mut &frame[..frame.len() - 1])
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
    let mut output = Vec::new();
    assert!(write_message(&mut output, &"x".repeat(MAX_PAYLOAD)).is_err());
    assert!(output.is_empty());
}

#[test]
fn incremental_reader_and_writer_resume_short_io() {
    struct ByteIo<'a>(&'a mut Vec<u8>);
    impl Write for ByteIo<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.push(bytes[0]);
            Ok(1)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut bytes = Vec::new();
    write_message(&mut ByteIo(&mut bytes), &ping(18)).unwrap();
    let mut input = bytes.as_slice();
    let mut frame = framing::Incoming::default();
    while matches!(
        frame.advance(&mut (&mut input).take(1)).unwrap(),
        framing::Progress::Partial
    ) {}
    assert_eq!(
        serde_json::from_slice::<Request>(&frame.take()).unwrap(),
        ping(18)
    );
    assert!(input.is_empty());
}

#[test]
fn saturated_controls_leave_status_and_stop_available() {
    let (control, _requests) = runtime::controls();
    let context = Context {
        control,
        started: Instant::now(),
        state: Arc::new(Mutex::new(State::Running)),
        stop: Arc::new(AtomicBool::new(false)),
    };
    let submit = |method, id| {
        let bytes = serde_json::to_vec(&Request {
            method,
            id,
            version: VERSION,
        })
        .unwrap();
        dispatch::dispatch(&bytes, &context)
    };
    let Action::Wait(mut pending) = submit(Method::Pause, 1) else {
        panic!()
    };
    assert!(pending.check().is_none());
    assert!(matches!(
        submit(Method::Resume, 2),
        Action::Reply(Response {
            id: Some(2),
            outcome: Outcome::Error {
                error: protocol::ProtocolError {
                    code: ErrorCode::Busy,
                    ..
                }
            },
            ..
        })
    ));
    assert!(matches!(
        submit(Method::Status, 3),
        Action::Reply(Response {
            outcome: Outcome::Ok {
                result: ResultValue::Status {
                    state: State::Running,
                    ..
                }
            },
            ..
        })
    ));
    assert!(matches!(submit(Method::Stop, 4), Action::Stop(_)));
    assert!(!context.stop.load(Ordering::Relaxed));
    pending.deadline = Instant::now();
    assert!(matches!(
        pending.check(),
        Some(Response {
            id: Some(1),
            outcome: Outcome::Error {
                error: protocol::ProtocolError {
                    code: ErrorCode::Timeout,
                    ..
                }
            },
            ..
        })
    ));
}
