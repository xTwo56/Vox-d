//! Concurrent delivery for a single capture session.
use super::{Request, Response, Worker};
use crate::segmentation::CompletedSegment;
use std::{
    io::Write,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::TrySendError,
    },
    thread,
};

pub struct Live<'a> {
    worker: &'a Worker,
    stopped: &'a dyn Fn() -> bool,
    diagnostic: &'a (dyn Fn(&str) + Sync),
    next_id: u64,
    accepted: u64,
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
        let id = self.next_id;
        self.next_id += 1;
        let CompletedSegment { segment, reason } = done;
        let metadata = format!(
            "id={id} reason={reason:?} start_ms={} end_ms={} start_pts={:?} frames={} speech_frames={} continuation={}",
            segment.start().as_millis(),
            segment.end().as_millis(),
            segment.frames()[0].chunk.pts,
            segment.frames().len(),
            segment.speech_frames(),
            segment.is_continuation()
        );
        let status = match self.worker.try_submit(Request { id, segment }) {
            Ok(()) => {
                self.accepted += 1;
                "accepted"
            }
            Err(TrySendError::Full(_)) => "rejected: ASR queue full",
            Err(TrySendError::Disconnected(_)) => {
                (self.diagnostic)(&format!("{metadata} rejected: ASR worker disconnected"));
                return Err("ASR worker disconnected".into());
            }
        };
        (self.diagnostic)(&format!("{metadata} {status}"));
        Ok(())
    }
}

impl Worker {
    /// Use a freshly started worker. Run capture on the calling thread. A scoped consumer drains results
    /// throughout capture. Closing submission lets both threads finish.
    pub fn listen(
        self,
        capture: impl FnOnce(&mut Live<'_>) -> Result<(), String>,
        output: impl Write + Send,
        diagnostic: impl Fn(&str) + Sync,
    ) -> Result<(), String> {
        let stopped = AtomicBool::new(false);
        thread::scope(|scope| {
            // Keep this owner inside the scope so unwinding capture also
            // closes input before the implicit scoped join.
            let mut worker = self;
            if worker.requests.is_none() {
                return Err("ASR input already closed".into());
            }
            let results = worker.results.take().unwrap();
            let stopped = &stopped;
            let diagnostic = &diagnostic;
            let consumer = thread::Builder::new()
                .name("voxd-results".into())
                .spawn_scoped(scope, move || consume(results, output, diagnostic, stopped))
                .map_err(|e| format!("start result consumer: {e}"))?;
            let mut live = Live {
                worker: &worker,
                stopped: &|| stopped.load(Ordering::Relaxed) || consumer.is_finished(),
                diagnostic,
                next_id: 1,
                accepted: 0,
            };
            let captured = capture(&mut live);
            let accepted = live.accepted;
            worker.close();
            let (received, output_error) = consumer.join().map_err(|_| "ASR consumer panicked")?;
            let mut errors = Vec::new();
            if let Err(e) = captured {
                errors.push(e);
            }
            if let Err(e) = worker.join() {
                errors.push(format!("ASR worker failed: {e:?}"));
            }
            if let Some(e) = output_error {
                errors.push(e);
            }
            if received != accepted {
                errors.push(format!(
                    "ASR delivered {received} of {accepted} accepted requests"
                ));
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
    results: std::sync::mpsc::Receiver<Response>,
    mut output: impl Write,
    diagnostic: &dyn Fn(&str),
    stopped: &AtomicBool,
) -> (u64, Option<String>) {
    let mut count = 0;
    let mut output_error = None;
    for Response { id, result } in results {
        count += 1;
        match result {
            Ok(t) => {
                diagnostic(&format!(
                    "id={id} inference={:?} start_pts={:?}",
                    t.inference, t.start_pts
                ));
                if output_error.is_none() {
                    let written = writeln!(
                        output,
                        "[id={id} start_ms={} end_ms={}] {}",
                        t.start.as_millis(),
                        t.end.as_millis(),
                        t.text
                    )
                    .and_then(|_| output.flush());
                    if let Err(e) = written {
                        stopped.store(true, Ordering::Relaxed);
                        output_error = Some(format!("transcript output: {e}"));
                    }
                }
            }
            Err(e) => diagnostic(&format!(
                "id={id} inference failed start_ms={} end_ms={}: {}",
                e.start.as_millis(),
                e.end.as_millis(),
                e.message
            )),
        }
    }
    (count, output_error)
}
