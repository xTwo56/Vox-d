//! Ordered delivery across capture sessions on one worker.
use super::{Progress, Request, Response, Worker};
use crate::segmentation::CompletedSegment;
use crate::{Diagnostic, Reporter};
use std::{
    io::Write,
    sync::{
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{Relaxed, SeqCst},
        },
        mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

/// The ordered consumer owns delivery and flushes each completed transcript.
pub trait TranscriptSink: Send {
    fn deliver(&mut self, id: u64, transcript: &crate::asr::Transcript) -> std::io::Result<()>;
}

// Keep the original record format for library callers supplying a writer.
impl<W: Write + Send> TranscriptSink for W {
    fn deliver(&mut self, id: u64, t: &crate::asr::Transcript) -> std::io::Result<()> {
        writeln!(
            self,
            "[id={id} start_ms={} end_ms={}] {}",
            t.start.as_millis(),
            t.end.as_millis(),
            t.text
        )?;
        self.flush()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Drain {
    pub timeout: Duration,
    pub stats: bool,
}

impl Default for Drain {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            stats: false,
        }
    }
}

pub struct Live<'a> {
    worker: &'a mut Worker,
    stopped: &'a dyn Fn() -> bool,
    diagnostic: &'a Reporter<'a>,
}

impl Live<'_> {
    /// Check on every capture poll, including during silence.
    pub fn check(&self) -> Result<(), String> {
        if (self.stopped)()
            || self
                .worker
                .thread
                .as_ref()
                .is_some_and(thread::JoinHandle::is_finished)
        {
            Err("ASR worker or output disconnected".into())
        } else {
            Ok(())
        }
    }

    /// Assign IDs even to rejected segments so gaps are visible.
    pub fn submit(&mut self, done: CompletedSegment) -> Result<(), String> {
        let p = &self.worker.progress;
        let accepted = p.accepted.load(Relaxed);
        let id = accepted + p.rejected.load(Relaxed) + 1;
        let CompletedSegment { segment, reason } = done;
        let start = segment.start().as_millis();
        let end = segment.end().as_millis();
        let pts = segment.frames()[0].chunk.pts;
        let frames = segment.frames().len();
        let speech = segment.speech_frames();
        let continuation = segment.is_continuation();
        let dequeued = self.worker.progress.dequeued.load(Relaxed);
        let (kind, status) = match self
            .worker
            .submit(Request { id, segment }, Some(Instant::now()))
        {
            Ok(()) => {
                p.accepted.store(accepted + 1, Relaxed);
                p.peak.fetch_max(
                    (accepted + 1 - dequeued).min(self.worker.capacity.into()),
                    Relaxed,
                );
                (Diagnostic::Debug, "accepted")
            }
            Err(TrySendError::Full(_)) => {
                p.rejected.fetch_add(1, Relaxed);
                p.peak.store(self.worker.capacity.into(), Relaxed);
                (Diagnostic::Warning, "rejected: ASR queue full")
            }
            Err(TrySendError::Disconnected(_)) => {
                p.rejected.fetch_add(1, Relaxed);
                (self.diagnostic)(
                    Diagnostic::Warning,
                    format_args!("id={id} rejected: ASR worker disconnected"),
                );
                return Err("ASR worker disconnected".into());
            }
        };
        (self.diagnostic)(
            kind,
            format_args!(
                "id={id} reason={reason:?} start_ms={start} end_ms={end} start_pts={pts:?} frames={frames} speech_frames={speech} continuation={continuation} {status}"
            ),
        );
        Ok(())
    }

    /// Live IDs never restart. Invalidate even an in-flight response.
    pub(crate) fn discard_pending(&mut self) {
        let p = &self.worker.progress;
        p.discard_through
            .store(p.accepted.load(Relaxed) + p.rejected.load(Relaxed), SeqCst);
        p.interrupt.store(true, SeqCst);
        if let Some(inbox) = self.worker.incoming.upgrade() {
            let removed = inbox.lock().unwrap().try_iter().count() as u64;
            p.dequeued.fetch_add(removed, Relaxed);
            p.discarded.fetch_add(removed, Relaxed);
        }
    }

    /// Wait for a delivery already past its cutoff check only after capture
    /// has stopped. A blocked diagnostic must not hold the microphone open.
    pub(crate) fn finish_discard(&self) -> Result<(), String> {
        let _delivery = self
            .worker
            .progress
            .delivering
            .lock()
            .map_err(|_| "ASR consumer failed")?;
        self.check()
    }

    /// Stop submission once capture has flushed. Repeated calls are harmless.
    pub fn close(&mut self) {
        self.worker.close();
    }
}

#[derive(Default)]
struct Delivery {
    output_failed: AtomicBool,
    written: AtomicU64,
    suppressed: AtomicU64,
    reported_errors: AtomicU64,
}

impl Worker {
    pub fn listen(
        self,
        capture: impl FnOnce(&mut Live<'_>) -> Result<(), String>,
        output: impl Write + Send,
        diagnostic: impl Fn(&str) + Sync,
    ) -> Result<(), String> {
        self.listen_with(Drain::default(), capture, output, diagnostic)
    }

    /// Use a freshly started worker. Capture runs on the caller. The deadline
    /// starts after capture returns and covers inference and result delivery.
    pub fn listen_with(
        self,
        drain: Drain,
        capture: impl FnOnce(&mut Live<'_>) -> Result<(), String>,
        output: impl Write + Send,
        diagnostic: impl Fn(&str) + Sync,
    ) -> Result<(), String> {
        self.listen_reporting(drain, capture, output, &|_, message| {
            diagnostic(&message.to_string())
        })
    }

    pub(crate) fn listen_reporting(
        self,
        drain: Drain,
        capture: impl FnOnce(&mut Live<'_>) -> Result<(), String>,
        output: impl TranscriptSink,
        diagnostic: &Reporter<'_>,
    ) -> Result<(), String> {
        let delivery = Delivery::default();
        thread::scope(|scope| {
            let mut worker = self;
            if worker.requests.is_none() {
                return Err("ASR input already closed".into());
            }
            if worker.used.get() {
                return Err("live capture requires a fresh worker".into());
            }
            let results = worker.results.take().unwrap();
            let delivery = &delivery;
            let wake = worker.wake.clone();
            let state = worker.progress.clone();
            let (finished, done) = sync_channel(1);
            let consumer = thread::Builder::new()
                .name("voxd-results".into())
                .spawn_scoped(scope, move || {
                    let error = consume(results, output, diagnostic, delivery, &state, &wake);
                    let _ = finished.send(());
                    error
                })
                .map_err(|e| format!("start result consumer: {e}"))?;
            let mut live = Live {
                worker: &mut worker,
                stopped: &|| delivery.output_failed.load(Relaxed) || consumer.is_finished(),
                diagnostic,
            };
            let captured = capture(&mut live);
            live.close();
            let accepted = worker.progress.accepted.load(Relaxed);
            let mut errors = Vec::new();
            if let Err(e) = captured {
                errors.push(e);
            }
            // With no accepted work, closing input is enough to release both
            // threads. A zero inference budget must not fail idle startup.
            if accepted != 0
                && let Err(reason) = done.recv_timeout(drain.timeout)
            {
                worker.cancel();
                if reason == RecvTimeoutError::Timeout {
                    let message = format!("ASR drain deadline expired after {:?}", drain.timeout);
                    diagnostic(Diagnostic::Warning, format_args!("{message}"));
                    errors.push(message);
                }
            }

            // Always join both, even if the consumer panicked or output failed.
            match consumer.join() {
                Err(_) => errors.push("ASR consumer panicked".into()),
                Ok(Some(e)) => errors.push(e),
                Ok(None) => (),
            }
            let failed_worker = worker.join().is_err();
            let p = &worker.progress;
            let completed = p.completed.load(Relaxed);
            let failed = p.failed.load(Relaxed);
            let empty = p.empty.load(Relaxed);
            let dequeued = p.dequeued.load(Relaxed);
            let discarded = p.discarded.load(Relaxed);
            let suppressed = delivery.suppressed.load(Relaxed);
            let fatal = if failed_worker {
                dequeued - discarded - completed - failed
            } else {
                0
            };
            let cancelled = accepted - discarded - completed - failed - fatal;
            let undelivered = completed + failed
                - suppressed
                - empty
                - delivery.written.load(Relaxed)
                - delivery.reported_errors.load(Relaxed);
            if failed_worker {
                errors.push(format!(
                    "ASR worker failed: Panicked, {} of {accepted} accepted requests finished",
                    completed + failed
                ));
            }
            if cancelled + undelivered > 0 {
                errors.push(format!(
                    "ASR cancelled={cancelled} undelivered={undelivered}"
                ));
            }
            if drain.stats {
                let metrics = p.snapshot();
                let wait = metrics.queue_wait.unwrap_or_default();
                let rejected = metrics.rejected;
                let peak = metrics.queue_high_watermark;
                diagnostic(
                    Diagnostic::Statistics,
                    format_args!(
                        "ASR submitted={accepted} completed={completed} rejected={rejected} failed={} cancelled={cancelled} undelivered={undelivered} queue_high_watermark={peak} queue_wait_us={} queue_wait_max_us={} empty={empty} discarded={discarded} suppressed={suppressed}",
                        failed + fatal,
                        wait.total_us,
                        wait.max_us
                    ),
                );
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join(", "))
            }
        })
    }
}

fn consume(
    results: Receiver<Response>,
    mut output: impl TranscriptSink,
    diagnostic: &dyn Fn(Diagnostic, std::fmt::Arguments<'_>),
    delivery: &Delivery,
    progress: &Progress,
    wake: &SyncSender<()>,
) -> Option<String> {
    let mut output_error = None;
    for Response { id, result } in results {
        let _ = wake.try_send(());
        if progress.cancel.load(Relaxed) {
            break;
        }
        let _delivery = progress.delivering.lock().unwrap();
        if id <= progress.discard_through.load(SeqCst) {
            delivery.suppressed.fetch_add(1, Relaxed);
            continue;
        }
        match result {
            Ok(t) => {
                diagnostic(
                    Diagnostic::Debug,
                    format_args!(
                        "id={id} inference={:?} start_pts={:?} language={}",
                        t.inference,
                        t.start_pts,
                        t.language.unwrap_or("none")
                    ),
                );
                if output_error.is_none() && !progress.cancel.load(Relaxed) {
                    let written = output.deliver(id, &t);
                    match written {
                        Ok(()) => {
                            delivery.written.fetch_add(1, Relaxed);
                        }
                        Err(e) => {
                            delivery.output_failed.store(true, Relaxed);
                            output_error = Some(format!("transcript output: {e}"));
                        }
                    }
                }
            }
            Err(e) => {
                diagnostic(
                    Diagnostic::InferenceFailure(id),
                    format_args!(
                        "id={id} inference failed start_ms={} end_ms={}: {}",
                        e.start.as_millis(),
                        e.end.as_millis(),
                        e.message
                    ),
                );
                delivery.reported_errors.fetch_add(1, Relaxed);
            }
        }
    }
    output_error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::worker::RequestError;

    #[test]
    fn queued_errors_from_previous_sessions_never_reach_diagnostics() {
        let state = Progress::default();
        let delivery = Delivery::default();
        let (results, rx) = sync_channel(3);
        let (wake, _rx) = sync_channel(1);
        for id in 1..=3 {
            results
                .send(Response {
                    id,
                    result: Err(RequestError {
                        message: format!("error {id}"),
                        start: Duration::ZERO,
                        end: Duration::ZERO,
                        start_pts: None,
                    }),
                })
                .unwrap();
        }
        drop(results);
        state.discard_through.store(2, SeqCst);
        let messages = std::cell::RefCell::new(Vec::new());
        let error = consume(
            rx,
            std::io::sink(),
            &|_, line| messages.borrow_mut().push(line.to_string()),
            &delivery,
            &state,
            &wake,
        );
        assert!(error.is_none());
        let messages = messages.into_inner();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].ends_with("error 3"));
        assert_eq!(delivery.suppressed.load(Relaxed), 2);
    }
}
