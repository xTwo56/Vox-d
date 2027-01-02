//! Re-exec the test binary to isolate signals, the daemon lock and crash
//! cleanup. Only capture and recognition are synthetic.
use super::*;
use crate::{
    Diagnostic,
    ipc::{
        Server,
        framing::read_message,
        protocol::{Event, Method, ResultValue, VERSION},
        tests::Runtime,
    },
    pipeline::CaptureError,
    runtime::{self, Mode, State},
};
use std::{
    io::{self, BufRead, BufReader, Read},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::Receiver,
};

const CHILD: &str = "VOXD_TEST_SERVICE_CHILD";
const TIMEOUT: Duration = Duration::from_secs(5);

const PRIVATE: &str = "private mock transcript";

// The initial idle session lets the parent subscribe before sending resume.
// Each subsequent session plays the same clip through GStreamer and WebRTC.
fn stream_session(
    live: &mut Live<'_>,
    state: &mut runtime::Lifecycle<'_>,
) -> Result<(), CaptureError> {
    let counters = state.capture_counters().unwrap();
    let baseline = counters.snapshot();
    let (mut segments, mut capture) = live::play_fixture(live, || state.ready(), |_, _| {})?;
    counters.publish(baseline, capture);
    // Synchronize the parent's snapshot with capture publication. The
    // worker may have delivered the first segment while input was flowing.
    eprintln!("fixture complete");
    state.wait_for_control(live, Duration::from_secs(30))?;
    if state.stop_requested() {
        live.submit(segments.end_capture(CaptureEnd::Shutdown).unwrap())?;
        capture.segments += 1;
        counters.publish(baseline, capture);
    }
    Ok(())
}

fn run_child(scenario: &str) -> Result<(), String> {
    let stop = runtime::install_stop_handler()?;
    let (server, requests) = Server::start(stop.clone())?;
    let mut session = 0;
    runtime::run_reporting(
        (Mode::Daemon, Some(server)),
        &stop,
        Drain::default(),
        || {
            Worker::spawn(Capacity::default(), || {
                Ok(|s: &Segment| {
                    let mut result = transcript(s);
                    result.text = PRIVATE.into();
                    Ok(result)
                })
            })
            .map_err(|e| format!("{e:?}"))
        },
        |live, state| {
            state.sessions_with_wait(
                live,
                requests,
                |live, state| {
                    session += 1;
                    if scenario == "stream" && session > 1 {
                        return stream_session(live, state);
                    }
                    state.ready();
                    match scenario {
                        "fatal" => Err(CaptureError::Fatal("synthetic capture failure".into())),
                        "unexpected" => Ok(()),
                        "recover" if session == 1 => {
                            Err(CaptureError::Unavailable("input lost".into()))
                        }
                        _ => state
                            .wait_for_control(live, Duration::from_secs(30))
                            .map_err(Into::into),
                    }
                },
                |_, _, _| Ok(()),
            )
        },
        io::sink(),
        |kind, line| {
            assert!(
                !line.to_string().contains(PRIVATE),
                "transcript in daemon diagnostics"
            );
            if matches!(kind, Diagnostic::Lifecycle) {
                eprintln!("{line}")
            }
        },
    )
}

struct Service {
    child: Child,
    lines: Receiver<String>,
}

impl Service {
    fn start(dir: &Runtime, scenario: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
            .env(CHILD, scenario)
            .env("XDG_RUNTIME_DIR", dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, lines) = sync_channel(16);
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn expect(&self, expected: &str) {
        assert_eq!(self.lines.recv_timeout(TIMEOUT).unwrap(), expected);
    }

    fn finish(mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "daemon did not exit");
            thread::park_timeout(Duration::from_millis(10));
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn event(peer: &mut UnixStream, expected_id: u64) -> (u64, Duration) {
    let Event::Transcript {
        version,
        session_id,
        sequence_id,
        start,
        end,
        start_pts,
        text,
        inference,
        ..
    } = read_message(peer).unwrap();
    assert_eq!((version, sequence_id), (VERSION, expected_id));
    assert_eq!(text, PRIVATE);
    assert_eq!(inference, Duration::from_millis(13));
    assert!(start < end && start_pts.is_some());
    (session_id, end)
}

fn resume_fixture(dir: &Runtime, service: &Service, subscriber: &mut UnixStream, id: u64) -> u64 {
    assert_eq!(dir.command(Method::Pause), ResultValue::Paused);
    service.expect("state=Paused");
    assert_eq!(dir.command(Method::Resume), ResultValue::Running);
    service.expect("state=Starting");
    service.expect("state=Running");
    service.expect("fixture complete");
    let (session, end) = event(subscriber, id);
    assert!(end < Duration::from_secs(4));
    let snapshot = dir.stats();
    assert!(!serde_json::to_string(&snapshot).unwrap().contains(PRIVATE));
    let audio = snapshot.capture;
    assert_eq!(audio.chunks, 350 * id);
    assert_eq!(audio.speech_frames + audio.non_speech_frames, audio.chunks);
    assert!(audio.speech_frames > 0 && audio.non_speech_frames > 0);
    assert_eq!((audio.segments, audio.dropped_buffers), (id, 0));
    let worker = snapshot.asr.unwrap();
    assert_eq!(
        (worker.submitted, worker.completed, worker.rejected),
        (id, id, 0)
    );
    assert_eq!(worker.inference.unwrap().total_us, 13_000 * id);
    session
}

#[test]
fn foreground_daemon_restarts_and_failure_recovery() {
    if let Ok(scenario) = std::env::var(CHILD) {
        if let Err(error) = run_child(&scenario) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }

    let dir = Runtime::new();
    let mut running = Service::start(&dir, "stream");
    running.expect("state=Starting");
    running.expect("state=Running");
    let mut subscriber = dir.subscribe();
    let duplicate = Service::start(&dir, "running");
    assert!(
        duplicate
            .lines
            .recv_timeout(TIMEOUT)
            .unwrap()
            .contains("already running")
    );
    assert_eq!(duplicate.finish().code(), Some(1));
    assert!(matches!(
        dir.command(Method::Status),
        ResultValue::Status {
            state: State::Running,
            ..
        }
    ));

    let credentials =
        nix::sys::socket::getsockopt(&subscriber, nix::sys::socket::sockopt::PeerCredentials)
            .unwrap();
    assert_eq!(credentials.uid(), nix::unistd::geteuid().as_raw());
    assert_eq!(credentials.pid() as u32, running.child.id());
    resume_fixture(&dir, &running, &mut subscriber, 1);
    running.child.kill().unwrap();
    assert_eq!(running.finish().signal(), Some(nix::libc::SIGKILL));
    assert_eq!(subscriber.read(&mut [0]).unwrap(), 0);
    assert!(dir.socket().exists());

    // The first successful restart must reclaim the stale socket. A
    // recoverable outage returns to Running in this very same process.
    for scenario in ["recover", "paused", "stream"] {
        let service = Service::start(&dir, scenario);
        service.expect("state=Starting");
        service.expect("state=Running");
        if scenario == "recover" {
            service.expect("state=Recovering");
            service.expect("Microphone recovered");
            service.expect("state=Running");
        }
        let snapshot = dir.stats();
        assert_eq!(snapshot.capture, Default::default());
        assert_eq!(snapshot.asr.unwrap(), Default::default());
        assert_eq!(
            snapshot.recovery.recoveries,
            u64::from(scenario == "recover")
        );
        let mut subscriber = dir.subscribe();
        if scenario == "paused" {
            assert_eq!(dir.command(Method::Pause), ResultValue::Paused);
            service.expect("state=Paused");
        }
        if scenario == "stream" {
            let first = resume_fixture(&dir, &service, &mut subscriber, 1);
            // Pause drops the unfinished tail. Stop must flush it exactly once.
            let second = resume_fixture(&dir, &service, &mut subscriber, 2);
            assert!(second > first);
            assert_eq!(dir.command(Method::Stop), ResultValue::ShutdownRequested);
            assert_eq!(event(&mut subscriber, 3), (second, Duration::from_secs(7)));
        } else {
            assert!(
                Command::new("kill")
                    .args(["-TERM", &service.child.id().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        service.expect("state=Stopping");
        service.expect("state=Stopped");
        assert_eq!(service.finish().code(), Some(0));
        assert_eq!(subscriber.read(&mut [0]).unwrap(), 0);
        assert!(!dir.socket().exists());
        assert!(dir.path().join("voxd/daemon.lock").is_file());
    }

    for (scenario, error) in [
        ("fatal", "synthetic capture failure"),
        (
            "unexpected",
            "daemon capture ended without a shutdown request",
        ),
    ] {
        let service = Service::start(&dir, scenario);
        service.expect("state=Starting");
        service.expect("state=Running");
        service.expect("state=Stopping");
        service.expect("state=Failed");
        service.expect(error);
        assert_eq!(service.finish().code(), Some(1));
        assert!(!dir.socket().exists());
    }
}
