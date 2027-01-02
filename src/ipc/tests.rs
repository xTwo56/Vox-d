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

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn socket(&self) -> PathBuf {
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
    // Fill the socket buffers with few requests so this exercises
    // backpressure independently of the per-connection request rate.
    let mut payload = serde_json::to_vec(&ping(1)).unwrap();
    payload.resize(MAX_PAYLOAD, b' ');
    let frame = raw_frame(&payload);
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
        (r#"[1,2,"stop"]"#, None, ErrorCode::InvalidRequest),
        (
            r#"{"version":1,"id":1,"method":"stop","extra":true}"#,
            None,
            ErrorCode::InvalidRequest,
        ),
        (
            r#"{"version":1,"id":2,"id":3,"method":"stop"}"#,
            None,
            ErrorCode::InvalidRequest,
        ),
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
        metrics: Default::default(),
        counts: Default::default(),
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
    assert!(matches!(
        submit(Method::Stats, 5),
        Action::Reply(Response {
            id: Some(5),
            outcome: Outcome::Ok {
                result: ResultValue::Stats(_)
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

impl Runtime {
    fn request(&self, method: Method, id: u64) -> (UnixStream, Outcome) {
        let mut peer = self.peer();
        write_message(
            &mut peer,
            &Request {
                version: VERSION,
                id,
                method,
            },
        )
        .unwrap();
        let response: Response = read_message(&mut peer).unwrap();
        assert_eq!((response.version, response.id), (VERSION, Some(id)));
        (peer, response.outcome)
    }

    pub(crate) fn call(&self, method: Method, id: u64) -> Outcome {
        self.request(method, id).1
    }

    pub(crate) fn command(&self, method: Method) -> ResultValue {
        match self.call(method, 1) {
            Outcome::Ok { result } => result,
            Outcome::Error { error } => panic!("control failed: {error:?}"),
        }
    }

    pub(crate) fn assert_status(&self, expected: State, active: bool) {
        let ResultValue::Status {
            state,
            microphone_active,
            ..
        } = self.command(Method::Status)
        else {
            panic!("missing status")
        };
        assert_eq!((state, microphone_active), (expected, active));
    }

    pub(crate) fn stats(&self) -> Box<crate::metrics::Snapshot> {
        let ResultValue::Stats(stats) = self.command(Method::Stats) else {
            panic!("missing metrics snapshot")
        };
        stats
    }

    pub(crate) fn subscribe(&self) -> UnixStream {
        let (peer, outcome) = self.request(Method::Subscribe, 19);
        assert_eq!(
            outcome,
            Outcome::Ok {
                result: ResultValue::Subscribed
            }
        );
        peer
    }
}

fn publish(server: &Server, id: u64, text: String) {
    use crate::asr::{Transcript, worker::TranscriptSink};
    subscriptions::Delivery(Some(server.feed.clone()))
        .deliver(
            id,
            &Transcript {
                text,
                language: Some("en"),
                start: Duration::from_millis(11),
                end: Duration::from_millis(99),
                start_pts: Some(Duration::from_nanos(1234)),
                inference: Duration::from_micros(12),
            },
        )
        .unwrap();
}

#[test]
fn subscriptions_order_events_without_replay_and_drain_on_shutdown() {
    let dir = Runtime::new();
    let mut server = dir.start().unwrap();
    publish(&server, 1, "old".into());
    let mut first = dir.subscribe();
    publish(&server, 2, "first".into());
    let mut second = dir.subscribe();
    publish(&server, 4, "both".into());
    server.shutdown().unwrap();
    for (peer, expected) in [(&mut first, &[2, 4][..]), (&mut second, &[4][..])] {
        for id in expected {
            let protocol::Event::Transcript {
                version,
                session_id,
                sequence_id,
                start,
                end,
                start_pts,
                inference,
                language,
                text,
            } = read_message(peer).unwrap();
            assert_eq!((version, session_id, sequence_id), (VERSION, 1, *id));
            assert_eq!((start.as_millis(), end.as_millis()), (11, 99));
            assert_eq!(start_pts.unwrap().as_nanos(), 1234);
            assert_eq!(inference.as_micros(), 12);
            assert_eq!(language.as_deref(), Some("en"));
            assert_eq!(text, if *id == 2 { "first" } else { "both" });
        }
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

#[test]
fn subscriptions_leave_a_control_slot_and_reject_oversize_events() {
    let dir = Runtime::new();
    let server = dir.start().unwrap();
    let mut subscribers: Vec<_> = (1..MAX_CLIENTS).map(|_| dir.subscribe()).collect();
    let mut control = dir.peer();
    write_message(
        &mut control,
        &Request {
            version: VERSION,
            id: 17,
            method: Method::Subscribe,
        },
    )
    .unwrap();
    assert!(matches!(
        read_message::<Response>(&mut control).unwrap().outcome,
        Outcome::Error {
            error: protocol::ProtocolError {
                code: ErrorCode::Busy,
                ..
            }
        }
    ));
    publish(&server, 18, "x".repeat(MAX_PAYLOAD));
    for peer in &mut subscribers {
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
    exchange(&mut control, 19);
}

#[test]
fn invalidation_purges_unsent_events_and_write_deadlines_expire() {
    let dir = Runtime::new();
    let server = dir.start().unwrap();
    let (stream, _reader) = UnixStream::pair().unwrap();
    let mut client = Client::new(stream);
    client.subscription = server.feed.subscribe();
    let now = Instant::now();
    publish(&server, 1, "stale".into());
    publish(&server, 2, "also stale".into());
    assert!(client.prepare(&server.feed, now));
    assert!(!client.reply.is_empty());
    server.feed.invalidate();
    assert!(client.prepare(&server.feed, now));
    assert!(client.reply.is_empty());
    publish(&server, 3, "fresh".into());
    assert!(client.prepare(&server.feed, now));
    assert!(!client.prepare(&server.feed, now + Duration::from_secs(2)));
}

#[test]
fn exact_queue_bound_disconnects_only_the_lagging_subscriber() {
    let dir = Runtime::new();
    let server = dir.start().unwrap();
    let (stream, _remote) = UnixStream::pair().unwrap();
    let mut lagging = Client::new(stream);
    lagging.subscription = server.feed.subscribe();
    let fast = server.feed.subscribe().unwrap();
    for id in 1..=subscriptions::CAPACITY {
        publish(&server, id as u64, "queued".into());
        assert!(fast.next(&server.feed).is_some());
    }
    assert!(!lagging.subscription.as_ref().unwrap().overflowed());
    publish(&server, 100, "overflow".into());
    assert!(!lagging.prepare(&server.feed, Instant::now()));
    assert!(fast.next(&server.feed).is_some());
    assert!(!fast.overflowed());
}

#[test]
fn kernel_credentials_match_only_the_expected_effective_uid() {
    let (peer, _other) = UnixStream::pair().unwrap();
    let uid = geteuid().as_raw();
    authorize(&peer, uid).unwrap();
    assert_eq!(
        authorize(&peer, uid ^ 1).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn clients_reject_insecure_directory_socket_and_hard_links() {
    let dir = Runtime::new();
    let _server = dir.start().unwrap();
    let path = dir.socket();
    for (entry, mode, restore) in [
        (&dir.0 as &Path, 0o750, 0o700),
        (path.parent().unwrap(), 0o755, 0o700),
        (path.as_path(), 0o660, 0o600),
    ] {
        fs::set_permissions(entry, Permissions::from_mode(mode)).unwrap();
        assert!(connect_at(&dir.0).is_err());
        fs::set_permissions(entry, Permissions::from_mode(restore)).unwrap();
    }
    let alias = dir.0.join("alias");
    fs::hard_link(&path, &alias).unwrap();
    assert!(connect_at(&dir.0).is_err());
    fs::remove_file(alias).unwrap();
    exchange(&mut dir.peer(), 18);
}

#[test]
fn trickled_headers_and_payloads_share_an_absolute_deadline() {
    let dir = Runtime::new();
    let server = dir.start().unwrap();
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let mut client = Client::new(stream);
    let deadline = client.deadline.unwrap();
    for byte in [0, 0, 0, 4, b'{', b' '] {
        peer.write_all(&[byte]).unwrap();
        assert!(matches!(
            client.incoming.advance(&mut client.stream).unwrap(),
            framing::Progress::Partial
        ));
        assert!(client.prepare(&server.feed, deadline - Duration::from_millis(1)));
        assert_eq!(client.deadline, Some(deadline));
    }
    assert!(!client.prepare(&server.feed, deadline));
}

#[test]
fn ordinary_replies_expire_even_after_partial_progress_and_idle_subscriptions_survive() {
    let dir = Runtime::new();
    let server = dir.start().unwrap();
    let (stream, _peer) = UnixStream::pair().unwrap();
    let mut client = Client::new(stream);
    let now = Instant::now();
    client.deadline = None;
    client
        .respond(
            Action::Reply(dispatch::success(1, ResultValue::Pong)),
            &server.feed,
            &server.counts,
        )
        .unwrap();
    assert!(client.prepare(&server.feed, now));
    client.written = 1;
    assert!(client.prepare(&server.feed, now + WRITE_LIMIT / 2));
    assert!(!client.prepare(&server.feed, now + WRITE_LIMIT));
    client.reply = Arc::default();
    client.deadline = None;
    client.subscription = server.feed.subscribe();
    assert!(client.prepare(&server.feed, now + Duration::from_secs(86400)));
    assert_eq!(client.deadline, None);
}

#[test]
fn request_budget_and_diagnostics_use_fixed_windows_and_only_counts() {
    let dir = Runtime::new();
    let server = dir.start().unwrap();
    let (stream, _peer) = UnixStream::pair().unwrap();
    let mut client = Client::new(stream);
    let now = client.window;
    for _ in 0..REQUESTS_PER_SECOND {
        assert!(client.allow_request(now));
    }
    assert!(!client.allow_request(now + Duration::from_millis(999)));
    assert!(client.allow_request(now + Duration::from_secs(1)));

    let mut reports = server.reports();
    let start = reports.next;
    let logs = Mutex::new(Vec::new());
    let report = |_, line: std::fmt::Arguments<'_>| logs.lock().unwrap().push(line.to_string());
    let mut peer = dir.peer();
    for _ in 0..3 {
        peer.write_all(&raw_frame(b"private malformed message"))
            .unwrap();
        let _: Response = read_message(&mut peer).unwrap();
        reports.check(start, &report);
    }
    reports.check(start + Duration::from_secs(30), &report);
    assert_eq!(
        *logs.lock().unwrap(),
        [
            "IPC unauthorized=0 limited=0 invalid=1 expired=0",
            "IPC unauthorized=0 limited=0 invalid=2 expired=0"
        ]
    );
    write_message(
        &mut peer,
        &Request {
            version: VERSION,
            id: 42,
            method: Method::Stats,
        },
    )
    .unwrap();
    let response: Response = read_message(&mut peer).unwrap();
    assert_eq!(response.id, Some(42));
    let Outcome::Ok {
        result: ResultValue::Stats(metrics),
    } = response.outcome
    else {
        panic!("missing IPC metrics");
    };
    assert_eq!(
        (
            metrics.ipc.connections,
            metrics.ipc.requests,
            metrics.ipc.invalid
        ),
        (1, 4, 3)
    );
}

#[test]
fn full_listener_reclaims_slots_and_stops_with_idle_and_partial_peers() {
    let dir = Runtime::new();
    let mut server = dir.start().unwrap();
    let mut peers: Vec<_> = (1..MAX_CLIENTS).map(|_| dir.subscribe()).collect();
    let mut control = dir.peer();
    exchange(&mut control, 1);
    assert_eq!(dir.peer().read(&mut [0]).unwrap(), 0);
    // Sending data on the one-way stream closes it. EOF synchronizes reuse.
    let mut leaving = peers.pop().unwrap();
    leaving.write_all(&[1]).unwrap();
    match leaving.read(&mut [0]) {
        Ok(0) => (),
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => (),
        result => panic!("unexpected subscription close: {result:?}"),
    }
    let mut partial = dir.peer();
    exchange(&mut partial, 2);
    partial.write_all(&[0, 1]).unwrap();
    exchange(&mut control, 3);
    server.shutdown().unwrap();
    for mut subscriber in peers {
        assert_eq!(subscriber.read(&mut [0]).unwrap(), 0);
    }
    assert!(!dir.socket().exists());
}
