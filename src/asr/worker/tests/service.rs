//! Re-exec the test binary to isolate signals, the daemon lock and crash
//! cleanup. Only capture and recognition are synthetic.
use super::*;
use crate::{
    Diagnostic,
    ipc::{
        Server,
        framing::{read_message, write_message},
        protocol::{
            Method, Outcome, Request as CommandRequest, Response as CommandResponse, ResultValue,
            VERSION,
        },
        tests::Runtime,
    },
    pipeline::CaptureError,
    runtime::{self, Mode, State},
};
use std::{
    io::{self, BufRead, BufReader, Read},
    os::unix::process::ExitStatusExt,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::Receiver,
};

const CHILD: &str = "VOXD_TEST_SERVICE_CHILD";
const TIMEOUT: Duration = Duration::from_secs(5);

fn run_child(scenario: &str) -> Result<(), String> {
    let stop = runtime::install_stop_handler()?;
    let (server, requests) = Server::start(stop.clone())?;
    let mut disconnected = false;
    runtime::run_reporting(
        (Mode::Daemon, Some(server)),
        &stop,
        Drain::default(),
        || {
            Worker::spawn(Capacity::default(), || Ok(|s: &Segment| Ok(transcript(s))))
                .map_err(|e| format!("{e:?}"))
        },
        |live, state| {
            state.sessions_with_wait(
                live,
                requests,
                |live, state| {
                    state.ready();
                    match scenario {
                        "fatal" => Err(CaptureError::Fatal("synthetic capture failure".into())),
                        "unexpected" => Ok(()),
                        "recover" if !disconnected => {
                            disconnected = true;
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

fn command(dir: &Runtime, method: Method) -> ResultValue {
    let mut peer = dir.peer();
    write_message(
        &mut peer,
        &CommandRequest {
            version: VERSION,
            id: 1,
            method,
        },
    )
    .unwrap();
    let response: CommandResponse = read_message(&mut peer).unwrap();
    assert_eq!(response.id, Some(1));
    let Outcome::Ok { result } = response.outcome else {
        panic!("control failed")
    };
    result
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
    let mut running = Service::start(&dir, "running");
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
        command(&dir, Method::Status),
        ResultValue::Status {
            state: State::Running,
            ..
        }
    ));

    running.child.kill().unwrap();
    assert_eq!(running.finish().signal(), Some(nix::libc::SIGKILL));
    assert_eq!(subscriber.read(&mut [0]).unwrap(), 0);
    assert!(dir.socket().exists());

    // The first successful restart must reclaim the stale socket. A
    // recoverable outage returns to Running in this very same process.
    for scenario in ["recover", "paused", "running"] {
        let service = Service::start(&dir, scenario);
        service.expect("state=Starting");
        service.expect("state=Running");
        if scenario == "recover" {
            service.expect("state=Recovering");
            service.expect("Microphone recovered");
            service.expect("state=Running");
        }
        let mut subscriber = dir.subscribe();
        if scenario == "paused" {
            assert_eq!(command(&dir, Method::Pause), ResultValue::Paused);
            service.expect("state=Paused");
        }
        if scenario == "running" {
            assert_eq!(command(&dir, Method::Stop), ResultValue::ShutdownRequested);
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
