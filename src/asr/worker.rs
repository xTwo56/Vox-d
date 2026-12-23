//! One model per worker. Only owned requests and results cross the channels.
mod live;
use super::{Config, Recognizer, Transcript};
use crate::segmentation::Segment;
pub use live::Live;
use std::{
    path::PathBuf,
    sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    thread::{self, JoinHandle},
    time::Duration,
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

/// Sole owner of the channel endpoints and join handle. Use shutdown for
/// lossless completion. Dropping the handle abandons delivery and joins.
pub struct Worker {
    requests: Option<SyncSender<Request>>,
    results: Option<Receiver<Response>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Wait until the worker has loaded its model. Failed starts are joined.
    pub fn start(model: PathBuf, config: Config, capacity: Capacity) -> Result<Self, WorkerError> {
        Self::spawn(capacity, move || {
            let model = Recognizer::load_with_config(&model, config)?;
            Ok(move |segment: &Segment| model.transcribe_segment(segment))
        })
    }

    // Only the factory crosses threads. The backend can be entirely thread-local.
    fn spawn<F, B>(capacity: Capacity, load: F) -> Result<Self, WorkerError>
    where
        F: FnOnce() -> Result<B, String> + Send + 'static,
        B: FnMut(&Segment) -> Result<Transcript, String>,
    {
        if capacity.requests == 0 || capacity.results == 0 {
            return Err(WorkerError::InvalidCapacity);
        }
        let (requests, incoming) = sync_channel::<Request>(capacity.requests.into());
        let (outgoing, results) = sync_channel(capacity.results.into());
        let (ready, started) = sync_channel(0);
        let thread = thread::Builder::new()
            .name("voxd-asr".into())
            .spawn(move || {
                let mut infer = match load() {
                    Ok(infer) => infer,
                    Err(message) => {
                        let _ = ready.send(Err(WorkerError::Initialization(message)));
                        return;
                    }
                };
                if ready.send(Ok(())).is_err() {
                    return;
                }
                for Request { id, segment } in incoming {
                    let result = infer(&segment).map_err(|message| RequestError {
                        message,
                        start: segment.start(),
                        end: segment.end(),
                        start_pts: segment.frames()[0].chunk.pts,
                    });
                    drop(segment);
                    // Apply backpressure before taking another segment. Dropping
                    // the receiver releases a blocked send during abandonment.
                    if outgoing.send(Response { id, result }).is_err() {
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
            results: Some(results),
            thread: Some(thread),
        })
    }

    /// Ok means accepted. Both Full and Disconnected return the original request.
    pub fn try_submit(&self, request: Request) -> Result<(), TrySendError<Request>> {
        match &self.requests {
            Some(tx) => tx.try_send(request),
            None => Err(TrySendError::Disconnected(request)),
        }
    }

    /// Borrow the sole receiver for recv, try_recv or iteration after close.
    pub fn results(&self) -> &Receiver<Response> {
        self.results.as_ref().expect("receiver present until drop")
    }

    /// Stop accepting requests. Queued requests still run in FIFO order.
    pub fn close(&mut self) {
        self.requests.take();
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
        self.results.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
