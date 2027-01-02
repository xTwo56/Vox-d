//! One model per worker. Only owned requests and results cross the channels.
mod live;
use super::{Config, Recognizer, Transcript};
use crate::segmentation::Segment;
pub use live::{Drain, Live, TranscriptSink};
use std::{
    cell::Cell,
    path::PathBuf,
    sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    sync::{
        Arc, Mutex, Weak,
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{Relaxed, SeqCst},
        },
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Positive queue lengths, excluding the single request or response in flight.
#[derive(Debug, Clone, Copy)]
pub struct Capacity {
    pub requests: u16,
    pub results: u16,
}

impl Default for Capacity {
    fn default() -> Self {
        Self {
            requests: 4,
            results: 4,
        }
    }
}

#[derive(Debug)]
pub struct Request {
    pub id: u64,
    pub segment: Segment,
}

/// A recoverable failure retains the source timeline without retaining PCM.
#[derive(Debug)]
pub struct RequestError {
    pub message: String,
    pub start: Duration,
    pub end: Duration,
    pub start_pts: Option<Duration>,
}

#[derive(Debug)]
pub struct Response {
    pub id: u64,
    pub result: Result<Transcript, RequestError>,
}

/// Fatal errors are reported by startup or shutdown, outside the result queue.
#[derive(Debug)]
pub enum WorkerError {
    InvalidCapacity,
    Spawn(std::io::Error),
    Initialization(String),
    Panicked,
}

struct Queued {
    request: Request,
    submitted: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Progress {
    cancel: AtomicBool,
    interrupt: AtomicBool,
    discard_through: AtomicU64,
    discarded: AtomicU64,
    delivering: Mutex<()>,
    dequeued: AtomicU64,
    completed: AtomicU64,
    empty: AtomicU64,
    failed: AtomicU64,
    accepted: AtomicU64,
    rejected: AtomicU64,
    peak: AtomicU64,
    wait: crate::metrics::Timings,
    inference: crate::metrics::Timings,
}

impl Progress {
    pub(crate) fn snapshot(&self) -> crate::metrics::Asr {
        crate::metrics::Asr {
            submitted: self.accepted.load(Relaxed),
            rejected: self.rejected.load(Relaxed),
            completed: self.completed.load(Relaxed),
            empty: self.empty.load(Relaxed),
            failed: self.failed.load(Relaxed),
            discarded: self.discarded.load(Relaxed),
            queue_high_watermark: self.peak.load(Relaxed),
            queue_wait: self.wait.snapshot(),
            inference: self.inference.snapshot(),
        }
    }
}

/// Sole owner of the channel endpoints and join handle. Use shutdown for
/// lossless completion. Dropping the handle abandons delivery and joins.
pub struct Worker {
    requests: Option<SyncSender<Queued>>,
    incoming: Weak<Mutex<Receiver<Queued>>>,
    available: Option<SyncSender<()>>,
    capacity: u16,
    used: Cell<bool>,
    pub(crate) progress: Arc<Progress>,
    wake: SyncSender<()>,
    results: Option<Receiver<Response>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Wait until the worker has loaded its model. Failed starts are joined.
    pub fn start(model: PathBuf, config: Config, capacity: Capacity) -> Result<Self, WorkerError> {
        Self::spawn_with_progress(capacity, move |progress| {
            let model = Recognizer::load_with_config(&model, config)?;
            Ok(move |segment: &Segment| {
                model.segment_with_cancel(segment, Some(&progress.interrupt))
            })
        })
    }

    // Only the factory crosses threads. The backend can be entirely thread-local.
    #[cfg(test)]
    fn spawn<F, B>(capacity: Capacity, load: F) -> Result<Self, WorkerError>
    where
        F: FnOnce() -> Result<B, String> + Send + 'static,
        B: FnMut(&Segment) -> Result<Transcript, String>,
    {
        Self::spawn_with_progress(capacity, |_| load())
    }

    fn spawn_with_progress<F, B>(capacity: Capacity, load: F) -> Result<Self, WorkerError>
    where
        F: FnOnce(Arc<Progress>) -> Result<B, String> + Send + 'static,
        B: FnMut(&Segment) -> Result<Transcript, String>,
    {
        if capacity.requests == 0 || capacity.results == 0 {
            return Err(WorkerError::InvalidCapacity);
        }
        let (requests, incoming) = sync_channel::<Queued>(capacity.requests.into());
        // Never hold the inbox lock while waiting or inferring. Pause can
        // reclaim queued PCM even when native inference has not returned.
        let inbox = Arc::new(Mutex::new(incoming));
        let incoming = Arc::downgrade(&inbox);
        let (available, notifications) = sync_channel(1);
        let (outgoing, results) = sync_channel(capacity.results.into());
        let progress = Arc::new(Progress::default());
        let state = progress.clone();
        let (wake, resumed) = sync_channel(1);
        let (ready, started) = sync_channel(0);
        let thread = thread::Builder::new()
            .name("voxd-asr".into())
            .spawn(move || {
                let mut infer = match load(state.clone()) {
                    Ok(infer) => infer,
                    Err(message) => {
                        let _ = ready.send(Err(WorkerError::Initialization(message)));
                        return;
                    }
                };
                if ready.send(Ok(())).is_err() {
                    return;
                }
                let work = notifications
                    .into_iter()
                    .flat_map(|()| std::iter::from_fn(|| inbox.lock().unwrap().try_recv().ok()));
                for Queued {
                    request: Request { id, segment },
                    submitted,
                } in work
                {
                    // Clear only on the worker, before checking the cutoff.
                    // A concurrent pause either invalidates this ID or sets
                    // the interrupt for the native call about to start.
                    state.interrupt.store(false, SeqCst);
                    if state.cancel.load(SeqCst) {
                        break;
                    }
                    if let Some(start) = submitted {
                        state.dequeued.fetch_add(1, Relaxed);
                        if id <= state.discard_through.load(SeqCst) {
                            state.discarded.fetch_add(1, Relaxed);
                            continue;
                        }
                        state.wait.observe(start.elapsed());
                    }
                    let result = infer(&segment).map_err(|message| RequestError {
                        message,
                        start: segment.start(),
                        end: segment.end(),
                        start_pts: segment.frames()[0].chunk.pts,
                    });
                    drop(segment);
                    if submitted.is_some() && id <= state.discard_through.load(SeqCst) {
                        state.discarded.fetch_add(1, Relaxed);
                        continue;
                    }
                    if let Ok(transcript) = &result {
                        if submitted.is_some() && transcript.language.is_some() {
                            state.inference.observe(transcript.inference);
                        }
                        state.completed.fetch_add(1, Relaxed);
                        // Standalone callers still receive a completion for every
                        // request. Live delivery only queues printable events.
                        if submitted.is_some() && transcript.is_empty() {
                            state.empty.fetch_add(1, Relaxed);
                            continue;
                        }
                    } else if !state.cancel.load(Relaxed) {
                        state.failed.fetch_add(1, Relaxed);
                    }
                    let response = Response { id, result };
                    if submitted.is_none() {
                        if outgoing.send(response).is_err() {
                            break;
                        }
                    } else if !deliver(&outgoing, response, &state.cancel, &resumed) {
                        break;
                    }
                }
            })
            .map_err(WorkerError::Spawn)?;
        if let Err(error) = started.recv().unwrap_or(Err(WorkerError::Panicked)) {
            thread.join().map_err(|_| WorkerError::Panicked)?;
            return Err(error);
        }
        Ok(Self {
            requests: Some(requests),
            incoming,
            available: Some(available),
            capacity: capacity.requests,
            used: Cell::new(false),
            progress,
            wake,
            results: Some(results),
            thread: Some(thread),
        })
    }

    /// Ok means accepted. Both Full and Disconnected return the original request.
    pub fn try_submit(&self, request: Request) -> Result<(), TrySendError<Request>> {
        self.submit(request, None)?;
        self.used.set(true);
        Ok(())
    }

    fn submit(
        &self,
        request: Request,
        submitted: Option<Instant>,
    ) -> Result<(), TrySendError<Request>> {
        let Some(tx) = &self.requests else {
            return Err(TrySendError::Disconnected(request));
        };
        tx.try_send(Queued { request, submitted })
            .map_err(|e| match e {
                TrySendError::Full(q) => TrySendError::Full(q.request),
                TrySendError::Disconnected(q) => TrySendError::Disconnected(q.request),
            })?;
        // A single notification covers all submissions until the inbox empties.
        let _ = self.available.as_ref().unwrap().try_send(());
        Ok(())
    }

    fn cancel(&self) {
        self.progress.cancel.store(true, SeqCst);
        self.progress.interrupt.store(true, SeqCst);
        let _ = self.wake.try_send(());
    }

    /// Borrow the sole receiver for recv, try_recv or iteration after close.
    pub fn results(&self) -> &Receiver<Response> {
        self.results.as_ref().expect("receiver present until drop")
    }

    /// Stop accepting requests. Queued requests still run in FIFO order.
    pub fn close(&mut self) {
        self.requests.take();
        self.available.take();
    }

    /// Close input, deliver all remaining responses and join. The callback
    /// must return for draining to progress. Native inference is not cancelled.
    pub fn shutdown(mut self, mut consume: impl FnMut(Response)) -> Result<(), WorkerError> {
        self.close();
        for response in self.results() {
            consume(response);
        }
        self.join()
    }

    fn join(&mut self) -> Result<(), WorkerError> {
        self.thread
            .take()
            .unwrap()
            .join()
            .map_err(|_| WorkerError::Panicked)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Neither endpoint can outlive us. Wake both recv and send before join,
        // including if a shutdown callback unwinds.
        self.close();
        self.cancel();
        self.results.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// A live consumer signals after each dequeue. One pending signal suffices:
// retry the same response only when space may have opened or cancellation
// was requested. No polling and no extra audio or result queue.
fn deliver(
    tx: &SyncSender<Response>,
    mut response: Response,
    cancel: &AtomicBool,
    resumed: &Receiver<()>,
) -> bool {
    while !cancel.load(Relaxed) {
        match tx.try_send(response) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(pending)) => response = pending,
        }
        if resumed.recv().is_err() {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests;
