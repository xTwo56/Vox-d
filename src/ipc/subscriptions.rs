use super::{
    MAX_CLIENTS, framing,
    protocol::{Event, VERSION},
};
use crate::asr::{Transcript, worker::TranscriptSink};
use std::{
    io::{self, Write},
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
};

pub(super) const CAPACITY: usize = 8;

pub(super) struct Frame {
    pub session: u64,
    pub bytes: Arc<[u8]>,
}

struct Sender {
    channel: SyncSender<Frame>,
    overflow: AtomicBool,
}

pub(super) struct Subscription {
    sender: Arc<Sender>,
    events: Receiver<Frame>,
}

impl Subscription {
    pub fn overflowed(&self) -> bool {
        self.sender.overflow.load(Ordering::Acquire)
    }

    pub fn next(&self, feed: &Feed) -> Option<Frame> {
        // Read the generation after receiving each frame. A session may
        // change while we are draining the previous generation.
        self.events
            .try_iter()
            .find(|frame| frame.session == feed.session())
    }
}

pub(crate) struct Feed {
    sleep: crate::runtime::sleep::Sleep,
    wake: UnixStream,
    session: AtomicU64,
    subscribers: Mutex<Vec<Weak<Sender>>>,
}

impl Feed {
    pub(super) fn new(sleep: crate::runtime::sleep::Sleep, wake: UnixStream) -> Self {
        Self {
            sleep,
            wake,
            session: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn subscribe(&self) -> Option<Subscription> {
        let mut subscribers = self.subscribers.lock().unwrap();
        subscribers.retain(|peer| peer.strong_count() > 0);
        if subscribers.len() >= MAX_CLIENTS - 1 {
            return None;
        }
        let (channel, events) = sync_channel(CAPACITY);
        let sender = Arc::new(Sender {
            channel,
            overflow: AtomicBool::new(false),
        });
        subscribers.push(Arc::downgrade(&sender));
        Some(Subscription { sender, events })
    }

    pub(super) fn session(&self) -> u64 {
        if self.sleep.pending() {
            return 0;
        }
        self.session.load(Ordering::Acquire)
    }

    // Called after the worker's discard barrier. Wake poll to purge queued
    // frames even when the next capture session never produces speech.
    pub(crate) fn invalidate(&self) {
        self.session.fetch_add(1, Ordering::AcqRel);
        self.notify();
    }

    fn notify(&self) {
        // A full nonblocking wake socket already has a notification pending.
        let _ = (&self.wake).write_all(&[1]);
    }

    fn publish(&self, id: u64, transcript: &Transcript) {
        // Snapshot recipients before encoding so later subscribers get no replay.
        let peers: Vec<_> = self
            .subscribers
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        if peers.is_empty() {
            return;
        }
        let session = self.session();
        if session == 0 {
            return;
        }
        let bytes = (transcript.text.len() <= framing::MAX_PAYLOAD)
            .then(|| {
                framing::encode(&Event::Transcript {
                    version: VERSION,
                    session_id: session,
                    sequence_id: id,
                    start: transcript.start,
                    end: transcript.end,
                    start_pts: transcript.start_pts,
                    inference: transcript.inference,
                    language: transcript.language.map(str::to_owned),
                    text: transcript.text.clone(),
                })
                .ok()
                .map(Arc::<[u8]>::from)
            })
            .flatten();
        for peer in peers {
            if bytes.as_ref().is_none_or(|bytes| {
                peer.channel
                    .try_send(Frame {
                        session,
                        bytes: bytes.clone(),
                    })
                    .is_err()
            }) {
                peer.overflow.store(true, Ordering::Release);
            }
        }
        self.notify();
    }
}

pub(crate) struct Delivery(pub Option<Arc<Feed>>);

impl TranscriptSink for Delivery {
    fn deliver(&mut self, id: u64, transcript: &Transcript) -> io::Result<()> {
        if let Some(feed) = &self.0 {
            feed.publish(id, transcript);
        }
        Ok(())
    }
}
