use super::protocol::*;
use crate::runtime::{Control, State};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

pub(super) struct Context {
    pub state: Arc<Mutex<State>>,
    pub started: Instant,
    pub metrics: Arc<crate::metrics::Metrics>,
    pub counts: Arc<super::diagnostics::Counts>,
    pub control: Control,
    pub stop: Arc<AtomicBool>,
}

pub(super) enum Action {
    Reply(Response),
    Wait(Pending),
    Stop(Response),
    Subscribe(u64),
}

pub(super) struct Pending {
    id: u64,
    pause: bool,
    result: Receiver<Result<(), String>>,
    pub(super) deadline: Instant,
}

impl Pending {
    pub fn check(&self) -> Option<Response> {
        let id = Some(self.id);
        Some(match self.result.try_recv() {
            Ok(Ok(())) => success(
                self.id,
                if self.pause {
                    ResultValue::Paused
                } else {
                    ResultValue::Running
                },
            ),
            Ok(Err(_)) => error(
                id,
                ErrorCode::TransitionFailed,
                if self.pause {
                    "Pause failed. Check daemon diagnostics"
                } else {
                    "Resume failed. Check the microphone and daemon status"
                },
            ),
            Err(TryRecvError::Disconnected) => {
                error(id, ErrorCode::InvalidState, "Daemon stopping")
            }
            Err(TryRecvError::Empty) if Instant::now() >= self.deadline => error(
                id,
                ErrorCode::Timeout,
                "Transition timed out. Check daemon status",
            ),
            Err(TryRecvError::Empty) => return None,
        })
    }
}

pub(super) fn dispatch(payload: &[u8], context: &Context) -> Action {
    let request = match serde_json::from_slice::<Request>(payload) {
        // Serde also accepts positional arrays for structs. Only a JSON
        // object is a request envelope, particularly for mutating methods.
        Ok(request) if payload.trim_ascii_start().starts_with(b"{") => request,
        _ => {
            return Action::Reply(error(
                None,
                ErrorCode::InvalidRequest,
                "Invalid request envelope",
            ));
        }
    };
    let id = request.id;
    if request.version != VERSION {
        return Action::Reply(error(
            Some(id),
            ErrorCode::UnsupportedVersion,
            "Supported protocol version is 1",
        ));
    }
    if request.method == Method::Stats {
        let m = &context.metrics;
        return Action::Reply(success(
            id,
            ResultValue::Stats(Box::new(crate::metrics::Snapshot {
                uptime_secs: context.started.elapsed().as_secs(),
                capture: m.capture.snapshot(),
                asr: m.asr.get().map(|worker| worker.snapshot()),
                recovery: crate::metrics::Recovery {
                    failures: m.recovery_failures.load(Ordering::Relaxed),
                    recoveries: m.recoveries.load(Ordering::Relaxed),
                },
                ipc: context.counts.snapshot(),
            })),
        ));
    }
    let state = *context.state.lock().unwrap();
    Action::Reply(match request.method {
        Method::Subscribe
            if context.stop.load(Ordering::Relaxed)
                || matches!(state, State::Stopping | State::Stopped | State::Failed) =>
        {
            error(Some(id), ErrorCode::InvalidState, "Daemon stopping")
        }
        Method::Subscribe => return Action::Subscribe(id),
        Method::Stats => unreachable!("handled without locking runtime state"),
        Method::Ping => success(id, ResultValue::Pong),
        Method::Status => success(
            id,
            ResultValue::Status {
                state,
                uptime_secs: context.started.elapsed().as_secs(),
                microphone_active: state == State::Running,
            },
        ),
        Method::Stop => return Action::Stop(success(id, ResultValue::ShutdownRequested)),
        Method::Pause | Method::Resume => {
            let pause = request.method == Method::Pause;
            if context.stop.load(Ordering::Relaxed)
                || !matches!(
                    state,
                    State::Paused | State::Running | State::Recovering | State::Suspended
                )
            {
                return Action::Reply(error(
                    Some(id),
                    ErrorCode::InvalidState,
                    "Daemon starting or stopping. Check status",
                ));
            }
            if !pause && state == State::Suspended {
                return Action::Reply(error(
                    Some(id),
                    ErrorCode::InvalidState,
                    "System preparing for sleep",
                ));
            }
            if !pause && state == State::Recovering {
                return Action::Reply(error(
                    Some(id),
                    ErrorCode::InvalidState,
                    "Microphone recovery in progress",
                ));
            }
            match context.control.submit(pause) {
                Ok(result) => {
                    return Action::Wait(Pending {
                        id,
                        pause,
                        result,
                        deadline: Instant::now() + Duration::from_secs(10),
                    });
                }
                Err(message) => error(Some(id), ErrorCode::Busy, message),
            }
        }
        Method::Unknown => error(Some(id), ErrorCode::UnknownMethod, "Unknown method"),
    })
}

pub(super) fn success(id: u64, result: ResultValue) -> Response {
    Response {
        version: VERSION,
        id: Some(id),
        outcome: Outcome::Ok { result },
    }
}

pub(super) fn error(id: Option<u64>, code: ErrorCode, message: &str) -> Response {
    Response {
        version: VERSION,
        id,
        outcome: Outcome::Error {
            error: ProtocolError {
                code,
                message: message.into(),
            },
        },
    }
}
