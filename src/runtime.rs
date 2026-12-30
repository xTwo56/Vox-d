//! Foreground runtime. Only the capture thread advances the lifecycle.
use crate::asr::worker::{Drain, Live, Worker};
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    time::Duration,
};

/// Install once per CLI process, before starting any components. The handler
/// only latches the request. Inference cancellation has its own drain deadline.
pub fn install_stop_handler() -> Result<Arc<AtomicBool>, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let requested = Arc::clone(&stop);
    ctrlc::set_handler(move || requested.store(true, Ordering::Relaxed))
        .map_err(|err| format!("install shutdown handler: {err}"))?;
    Ok(stop)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Starting,
    Running,
    Paused,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Listen,
    Daemon,
}

type Reply = SyncSender<Result<(), String>>;

enum Request {
    Pause(Reply),
    Resume(Reply),
}

/// Blocking controls for callers outside the capture thread. Each request
/// has its own acknowledgement. The runtime serializes competing requests.
#[derive(Clone)]
pub struct Control(SyncSender<Request>);
pub struct Requests(Receiver<Request>);

pub fn controls() -> (Control, Requests) {
    let (tx, rx) = sync_channel(1);
    (Control(tx), Requests(rx))
}

impl Control {
    pub fn pause(&self) -> Result<(), String> {
        self.request(Request::Pause)
    }

    pub fn resume(&self) -> Result<(), String> {
        self.request(Request::Resume)
    }

    fn request(&self, build: impl FnOnce(Reply) -> Request) -> Result<(), String> {
        let (tx, rx) = sync_channel(1);
        self.0.send(build(tx)).map_err(|_| "daemon stopped")?;
        rx.recv().map_err(|_| "daemon stopped during transition")?
    }
}

pub struct Lifecycle<'a> {
    state: State,
    requests: Option<Requests>,
    pause: Option<Reply>,
    resume: Option<Reply>,
    stop: &'a AtomicBool,
    observe: &'a dyn Fn(State),
}

impl Lifecycle<'_> {
    fn transition(&mut self, state: State) {
        self.state = state;
        (self.observe)(state);
    }

    /// Observe a latched signal between startup operations or capture polls.
    pub fn stop_requested(&mut self) -> bool {
        if self.stop.load(Ordering::Relaxed) {
            self.stopping();
        }
        self.state == State::Stopping
    }

    /// Called after the first verified chunk, while the consumer and worker
    /// are both available. Shutdown during negotiation skips Running.
    pub fn ready(&mut self) {
        if !self.stop_requested() && self.state == State::Starting {
            self.transition(State::Running);
            if let Some(reply) = self.resume.take() {
                let _ = reply.send(Ok(()));
            }
        }
    }

    /// Poll once per capture iteration. On true, return from capture
    /// without EOS or a segment flush, after stopping and releasing input.
    pub fn pause_requested(&mut self, live: &mut Live<'_>) -> bool {
        if self.state == State::Running
            && let Some(requests) = &self.requests
            && let Ok(request) = requests.0.try_recv()
        {
            match request {
                Request::Resume(reply) => {
                    let _ = reply.send(Ok(()));
                }
                Request::Pause(reply) => {
                    self.pause = Some(reply);
                    live.discard_pending();
                    return true;
                }
            }
        }
        false
    }

    /// Keep the same ASR worker while each callback owns a fresh microphone
    /// session. Only a failed negotiation on resume is recoverable.
    pub fn daemon_sessions(
        &mut self,
        live: &mut Live<'_>,
        requests: Requests,
        mut capture: impl FnMut(&mut Live<'_>, &mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        self.requests = Some(requests);
        loop {
            let result = capture(live, self);
            if let Some(reply) = self.pause.take() {
                if let Err(error) = result.and_then(|()| live.finish_pause()) {
                    let _ = reply.send(Err(format!("pause failed: {error}")));
                    return Err(error);
                }
                self.transition(State::Paused);
                let _ = reply.send(Ok(()));
            } else if self.stop_requested() {
                return result;
            } else if let Some(reply) = self.resume.take() {
                live.check()?;
                let error = result
                    .err()
                    .unwrap_or_else(|| "capture ended before negotiation".into());
                self.transition(State::Paused);
                let _ = reply.send(Err(format!(
                    "resume failed: {error}. Check the microphone and retry"
                )));
            } else {
                return result;
            }

            while !self.stop_requested() {
                live.check()?;
                let requests = self.requests.as_ref().unwrap();
                match requests.0.recv_timeout(Duration::from_millis(50)) {
                    Ok(Request::Pause(reply)) => {
                        let _ = reply.send(Ok(()));
                    }
                    Ok(Request::Resume(reply)) => {
                        self.resume = Some(reply);
                        self.transition(State::Starting);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => (),
                    Err(RecvTimeoutError::Disconnected) => {
                        if self.stop_requested() {
                            return Ok(());
                        }
                        return Err("daemon controls disconnected while paused".into());
                    }
                }
            }
            if self.stop_requested() {
                return Ok(());
            }
        }
    }

    pub fn stopping(&mut self) {
        if matches!(self.state, State::Starting | State::Running | State::Paused) {
            self.requests.take();
            if let Some(reply) = self.resume.take() {
                let _ = reply.send(Err("shutdown during resume".into()));
            }
            self.transition(State::Stopping);
        }
    }
}

/// Start a single worker and keep its scoped consumer alive through capture
/// finalisation. Terminal states are published only after both joins.
pub fn run(
    mode: Mode,
    stop: &AtomicBool,
    drain: Drain,
    start: impl FnOnce() -> Result<Worker, String>,
    capture: impl FnOnce(&mut Live<'_>, &mut Lifecycle<'_>) -> Result<(), String>,
    transcripts: impl Write + Send,
    diagnostic: impl Fn(&str) + Sync,
) -> Result<(), String> {
    let observe = |state| {
        if mode == Mode::Daemon {
            diagnostic(&format!("state={state:?}"));
        }
    };
    let mut lifecycle = Lifecycle {
        state: State::Starting,
        requests: None,
        pause: None,
        resume: None,
        stop,
        observe: &observe,
    };
    observe(State::Starting);
    let result = (|| {
        if lifecycle.stop_requested() {
            return Ok(());
        }
        let worker = start()?;
        if lifecycle.stop_requested() {
            return worker
                .shutdown(drop)
                .map_err(|e| format!("ASR shutdown: {e:?}"));
        }
        let session = |live: &mut Live<'_>| {
            if lifecycle.stop_requested() {
                return Ok(());
            }
            let result = capture(live, &mut lifecycle);
            lifecycle.stopping();
            result
        };
        match mode {
            Mode::Listen => worker.listen_with(drain, session, transcripts, &diagnostic),
            Mode::Daemon => worker.listen_with(drain, session, io::sink(), &diagnostic),
        }
    })();
    lifecycle.stopping();
    lifecycle.transition(if result.is_ok() {
        State::Stopped
    } else {
        State::Failed
    });
    result
}
