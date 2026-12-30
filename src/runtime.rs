//! One foreground session. Only the capture thread advances the lifecycle.
use crate::asr::worker::{Drain, Live, Worker};
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
    Stopping,
    Stopped,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Listen,
    Daemon,
}

pub struct Lifecycle<'a> {
    state: State,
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
        }
    }

    pub fn stopping(&mut self) {
        if matches!(self.state, State::Starting | State::Running) {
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
