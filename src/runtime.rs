//! Foreground runtime. Only the capture thread advances the lifecycle.
pub(crate) mod sleep;
use crate::asr::worker::{Drain, Live, Worker};
use crate::pipeline::CaptureError;
use crate::{Diagnostic, Reporter};
use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    time::{Duration, Instant},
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Starting,
    Running,
    Recovering,
    Paused,
    Suspended,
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
pub struct Requests {
    receiver: Receiver<Request>,
    pub(crate) sleep: sleep::Sleep,
    monitor: Option<sleep::Monitor>,
}

impl Requests {
    pub fn watch_sleep(&mut self) {
        if self.monitor.is_some() {
            return;
        }
        match sleep::Monitor::start(self.sleep.clone()) {
            Ok(monitor) => self.monitor = Some(monitor),
            Err(_) => self.sleep.unavailable(),
        }
    }
}

pub fn controls() -> (Control, Requests) {
    let (tx, rx) = sync_channel(1);
    (
        Control(tx),
        Requests {
            receiver: rx,
            sleep: sleep::Sleep::default(),
            monitor: None,
        },
    )
}

impl Control {
    /// IPC submits without waiting on the capture thread.
    pub(crate) fn submit(&self, pause: bool) -> Result<Receiver<Result<(), String>>, &'static str> {
        let (reply, result) = sync_channel(1);
        let request = if pause {
            Request::Pause(reply)
        } else {
            Request::Resume(reply)
        };
        self.0.try_send(request).map_err(|err| match err {
            std::sync::mpsc::TrySendError::Full(_) => "Control queue full. Retry shortly",
            std::sync::mpsc::TrySendError::Disconnected(_) => "Daemon stopping",
        })?;
        Ok(result)
    }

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
    diagnostic: &'a Reporter<'a>,
    ipc_reports: Option<crate::ipc::diagnostics::Reports>,
    running_since: Option<Instant>,
    metrics: Option<&'a crate::metrics::Metrics>,
}

const INITIAL: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(30);
const STABLE: Duration = Duration::from_secs(30);
const RECOVERY_REPORT_INTERVAL: Duration = Duration::from_secs(60);
const CONTROL_POLL: Duration = Duration::from_millis(50);

fn retry_delay(previous: Duration, running_for: Duration) -> Duration {
    if running_for >= STABLE {
        INITIAL
    } else {
        (previous * 2).clamp(INITIAL, MAX_DELAY)
    }
}

#[derive(Default)]
struct RecoveryReports {
    last: Option<Instant>,
    suppressed: u64,
}

impl RecoveryReports {
    fn observe_failure(&mut self, first: bool, now: Instant) -> Option<u64> {
        if first {
            *self = Self::default();
        }
        if self
            .last
            .is_none_or(|last| now.duration_since(last) >= RECOVERY_REPORT_INTERVAL)
        {
            self.last = Some(now);
            return Some(std::mem::take(&mut self.suppressed));
        }
        self.suppressed += 1;
        None
    }
}

impl Lifecycle<'_> {
    pub fn capture_counters(&self) -> Option<Arc<crate::metrics::CaptureCounters>> {
        self.metrics.map(|metrics| metrics.capture.clone())
    }

    pub fn recovering(&self) -> bool {
        self.state == State::Recovering
    }

    pub fn daemon_capture(&self) -> bool {
        self.requests.is_some()
    }

    fn sleep_pending(&self) -> bool {
        self.requests
            .as_ref()
            .is_some_and(|requests| requests.sleep.pending())
    }

    fn transition(&mut self, state: State) {
        self.state = state;
        (self.observe)(state);
    }

    /// Observe a latched signal between startup operations or capture polls.
    pub fn stop_requested(&mut self) -> bool {
        if let Some(reports) = &mut self.ipc_reports {
            reports.check(Instant::now(), self.diagnostic);
        }
        if self
            .requests
            .as_ref()
            .is_some_and(|r| r.sleep.take_warning())
        {
            (self.diagnostic)(
                Diagnostic::Warning,
                format_args!("logind sleep notifications unavailable"),
            );
        }
        if self.stop.load(Ordering::Relaxed) {
            self.stopping();
        }
        self.state == State::Stopping
    }

    /// Called after the first verified chunk, while the consumer and worker
    /// are both available. Shutdown during negotiation skips Running.
    pub fn ready(&mut self) {
        if !self.stop_requested()
            && !self.sleep_pending()
            && matches!(self.state, State::Starting | State::Recovering)
        {
            if self.recovering() {
                if let Some(metrics) = self.metrics {
                    metrics.recoveries.fetch_add(1, Ordering::Relaxed);
                }
                (self.diagnostic)(Diagnostic::Lifecycle, format_args!("Microphone recovered"));
            }
            self.running_since = Some(Instant::now());
            self.transition(State::Running);
            if let Some(reply) = self.resume.take() {
                let _ = reply.send(Ok(()));
            }
        }
    }

    /// Poll once per capture iteration. On true, return from capture
    /// without EOS or a segment flush, after stopping and releasing input.
    pub fn pause_requested(&mut self, live: &mut Live<'_>) -> bool {
        if self.sleep_pending() {
            live.discard_pending();
            return true;
        }
        if matches!(self.state, State::Running | State::Recovering)
            && let Some(requests) = &self.requests
            && let Ok(request) = requests.receiver.try_recv()
        {
            return self.handle_request(live, request);
        }
        false
    }

    fn handle_request(&mut self, live: &mut Live<'_>, request: Request) -> bool {
        match request {
            Request::Resume(reply) => {
                let result = if self.recovering() {
                    Err("microphone recovery in progress".into())
                } else {
                    Ok(())
                };
                let _ = reply.send(result);
                false
            }
            Request::Pause(reply) => {
                self.pause = Some(reply);
                live.discard_pending();
                true
            }
        }
    }

    pub(crate) fn wait_for_control(
        &mut self,
        live: &mut Live<'_>,
        delay: Duration,
    ) -> Result<(), String> {
        let deadline = Instant::now() + delay;
        while !self.stop_requested() {
            live.check()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || self.sleep_pending() {
                break;
            }
            let requests = self.requests.as_ref().unwrap();
            match requests.receiver.recv_timeout(remaining.min(CONTROL_POLL)) {
                Ok(request) => {
                    if self.handle_request(live, request) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => (),
                Err(RecvTimeoutError::Disconnected) => {
                    if self.stop_requested() {
                        return Ok(());
                    }
                    return Err("daemon controls disconnected".into());
                }
            }
        }
        Ok(())
    }

    /// Only the capture session is replaced. Manual resume remains one-shot.
    pub fn daemon_sessions(
        &mut self,
        live: &mut Live<'_>,
        requests: Requests,
        capture: impl FnMut(&mut Live<'_>, &mut Self) -> Result<(), CaptureError>,
    ) -> Result<(), String> {
        self.sessions_with_wait(live, requests, capture, Self::wait_for_control)
    }

    pub(crate) fn sessions_with_wait(
        &mut self,
        live: &mut Live<'_>,
        requests: Requests,
        mut capture: impl FnMut(&mut Live<'_>, &mut Self) -> Result<(), CaptureError>,
        mut wait: impl FnMut(&mut Self, &mut Live<'_>, Duration) -> Result<(), String>,
    ) -> Result<(), String> {
        self.requests = Some(requests);
        let mut previous = Duration::ZERO;
        let mut recovery_reports = RecoveryReports::default();
        loop {
            if self.stop_requested() {
                return Ok(());
            }
            live.check()?;
            let result = if self.sleep_pending() {
                Ok(())
            } else {
                capture(live, self)
            };
            let result = match result {
                Ok(()) | Err(CaptureError::Unavailable(_))
                    if self.sleep_pending() && self.pause.is_none() =>
                {
                    live.discard_pending();
                    live.finish_discard()?;
                    if self.stop_requested() {
                        return Ok(());
                    }
                    self.running_since = None;
                    if let Some(reply) = self.resume.take() {
                        self.transition(State::Paused);
                        let _ = reply.send(Err("resume interrupted by sleep".into()));
                    } else {
                        self.transition(State::Suspended);
                    }
                    self.wait_for_resume(live)?;
                    previous = Duration::ZERO;
                    continue;
                }
                Err(CaptureError::Unavailable(reason))
                    if self.resume.is_none() && self.pause.is_none() =>
                {
                    if let Some(metrics) = self.metrics {
                        metrics.recovery_failures.fetch_add(1, Ordering::Relaxed);
                    }
                    live.discard_pending();
                    live.finish_discard()?;
                    if self.stop_requested() {
                        return Ok(());
                    }
                    let running_for = self
                        .running_since
                        .take()
                        .map_or(Duration::ZERO, |t| t.elapsed());
                    let delay = retry_delay(previous, running_for);
                    let first = !self.recovering();
                    if first {
                        self.transition(State::Recovering);
                    }
                    if let Some(suppressed) =
                        recovery_reports.observe_failure(first, Instant::now())
                    {
                        let reason = reason.lines().next().unwrap_or("input lost");
                        if first {
                            (self.diagnostic)(
                                Diagnostic::Warning,
                                format_args!(
                                    "microphone unavailable: {reason}. Retrying in {delay:?}"
                                ),
                            );
                        } else {
                            (self.diagnostic)(
                                Diagnostic::Warning,
                                format_args!(
                                    "microphone still unavailable after {suppressed} unreported failures: {reason}. Retrying in {delay:?}"
                                ),
                            );
                        }
                    }
                    wait(self, live, delay)?;
                    previous = delay;
                    if self.pause.is_none() {
                        continue;
                    }
                    Ok(())
                }
                other => other,
            };
            if self.pause.is_none() && self.stop_requested() {
                // Shutdown supersedes a recoverable device loss during resume.
                // Preserve fatal capture and teardown errors for the supervisor.
                return match result {
                    Err(CaptureError::Unavailable(_)) => Ok(()),
                    other => other.map_err(String::from),
                };
            }
            let result = result.map_err(String::from);
            if let Some(reply) = self.pause.take() {
                if let Err(error) = result.and_then(|()| live.finish_discard()) {
                    let _ = reply.send(Err(format!("pause failed: {error}")));
                    return Err(error);
                }
                self.transition(State::Paused);
                let _ = reply.send(Ok(()));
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
                // A continuous session can finish successfully only for a
                // pause or shutdown. Propagate failure to the supervisor.
                result?;
                return Err("daemon capture ended without a shutdown request".into());
            }

            self.wait_for_resume(live)?;
            previous = Duration::ZERO;
        }
    }

    fn wait_for_resume(&mut self, live: &mut Live<'_>) -> Result<(), String> {
        while !self.stop_requested() {
            live.check()?;
            let requests = self.requests.as_ref().unwrap();
            // Honour a queued manual pause before automatically reopening input.
            let waking = self.state == State::Suspended && requests.sleep.awake_after_reset();
            let wait = if waking { Duration::ZERO } else { CONTROL_POLL };
            match requests.receiver.recv_timeout(wait) {
                Err(RecvTimeoutError::Timeout) if waking => {
                    self.transition(State::Starting);
                    break;
                }
                Ok(Request::Pause(reply)) => {
                    if self.state == State::Suspended {
                        self.transition(State::Paused);
                    }
                    let _ = reply.send(Ok(()));
                }
                Ok(Request::Resume(reply)) => {
                    if !requests.sleep.awake_after_reset() {
                        let _ = reply.send(Err("system preparing for sleep".into()));
                        continue;
                    }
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
        Ok(())
    }

    pub fn stopping(&mut self) {
        if matches!(
            self.state,
            State::Starting | State::Running | State::Recovering | State::Paused | State::Suspended
        ) {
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
    run_reporting(
        (mode, None),
        stop,
        drain,
        start,
        capture,
        transcripts,
        |_, message| diagnostic(&message.to_string()),
    )
}

/// CLI entry point with typed events and deferred formatting.
pub fn run_reporting(
    (mode, mut transport): (Mode, Option<crate::ipc::Server>),
    stop: &AtomicBool,
    drain: Drain,
    start: impl FnOnce() -> Result<Worker, String>,
    capture: impl FnOnce(&mut Live<'_>, &mut Lifecycle<'_>) -> Result<(), String>,
    transcripts: impl crate::asr::worker::TranscriptSink,
    diagnostic: impl Fn(Diagnostic, std::fmt::Arguments<'_>) + Sync,
) -> Result<(), String> {
    let started = Instant::now();
    let metrics = transport.as_ref().map(|server| server.metrics.clone());
    let feed = transport.as_ref().map(|server| server.feed.clone());
    let published = transport.as_ref().map(|server| server.state.clone());
    let observe = |state| {
        if matches!(state, State::Paused | State::Recovering | State::Suspended)
            && let Some(feed) = &feed
        {
            feed.invalidate();
        }
        if let Some(snapshot) = &published {
            *snapshot.lock().unwrap() = state;
        }
        if mode == Mode::Daemon {
            diagnostic(
                Diagnostic::Debug,
                format_args!(
                    "lifecycle transition={state:?} elapsed_ms={}",
                    started.elapsed().as_millis()
                ),
            );
            diagnostic(Diagnostic::Lifecycle, format_args!("state={state:?}"));
        }
    };
    let mut lifecycle = Lifecycle {
        state: State::Starting,
        requests: None,
        pause: None,
        resume: None,
        stop,
        observe: &observe,
        diagnostic: &diagnostic,
        ipc_reports: transport.as_ref().map(crate::ipc::Server::reports),
        running_since: None,
        metrics: metrics.as_deref(),
    };
    observe(State::Starting);
    let result = (|| {
        if lifecycle.stop_requested() {
            return Ok(());
        }
        if transport.is_some() {
            diagnostic(Diagnostic::Progress, format_args!("IPC ready (voxd.sock)"));
        }
        let worker = start()?;
        if let Some(metrics) = &metrics {
            let _ = metrics.asr.set(worker.progress.clone());
        }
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
            Mode::Listen => worker.listen_reporting(drain, session, transcripts, &diagnostic),
            Mode::Daemon => {
                worker.listen_reporting(
                    drain,
                    session,
                    crate::ipc::subscriptions::Delivery(feed.clone()),
                    &|kind, message| {
                        // Backend error text can contain user input. Never forward it in daemon mode.
                        if let Diagnostic::InferenceFailure(id) = kind {
                            diagnostic(
                                Diagnostic::Warning,
                                format_args!("id={id} inference failed"),
                            );
                        } else {
                            diagnostic(kind, message);
                        }
                    },
                )
            }
        }
    })();
    lifecycle.stopping();
    // Join IPC after the audio workers, retaining the lock through final reporting.
    let result = match transport.as_mut().map(crate::ipc::Server::shutdown) {
        Some(Err(error)) => Err(match result {
            Ok(()) => error,
            Err(original) => format!("{original}; {error}"),
        }),
        _ => result,
    };
    lifecycle.transition(if result.is_ok() {
        State::Stopped
    } else {
        State::Failed
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_reports_first_failure_and_periodic_count() {
        let start = Instant::now();
        let mut reports = RecoveryReports::default();
        assert_eq!(reports.observe_failure(true, start), Some(0));
        for elapsed in [1, 3, 7, 15, 31] {
            assert_eq!(
                reports.observe_failure(false, start + Duration::from_secs(elapsed)),
                None
            );
        }
        assert_eq!(
            reports.observe_failure(false, start + RECOVERY_REPORT_INTERVAL),
            Some(5)
        );
        assert_eq!(
            reports.observe_failure(false, start + Duration::from_secs(61)),
            None
        );
        assert_eq!(
            reports.observe_failure(true, start + Duration::from_secs(62)),
            Some(0)
        );
    }

    #[test]
    fn only_stable_capture_resets_backoff() {
        assert_eq!(
            retry_delay(MAX_DELAY, STABLE - Duration::from_millis(1)),
            MAX_DELAY
        );
        assert_eq!(retry_delay(MAX_DELAY, STABLE), INITIAL);
    }
}
