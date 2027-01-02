use super::*;
use crate::{
    chunk::{AudioChunk, CHUNK_SAMPLES},
    segmentation::{CaptureEnd, Segmenter},
    vad::ClassifiedChunk,
};
use std::sync::mpsc::{TryRecvError, channel};

fn request(id: u64) -> Request {
    let mut segmenter = Segmenter::default();
    for sequence in id * 10..id * 10 + 10 {
        let frame = ClassifiedChunk {
            chunk: AudioChunk {
                samples: [id as i16; CHUNK_SAMPLES],
                sequence,
                start_sample: sequence * CHUNK_SAMPLES as u64,
                pts: Some(Duration::from_millis(20 * sequence + 7)),
                gap: false,
                discontinuity: false,
            },
            speech: true,
        };
        assert!(segmenter.push(frame).is_none());
    }
    Request {
        id,
        segment: segmenter.end_capture(CaptureEnd::Shutdown).unwrap().segment,
    }
}

fn transcript(segment: &Segment) -> Transcript {
    Transcript {
        language: Some("en"),
        text: segment.onset().samples[0].to_string(),
        start: segment.start(),
        end: segment.end(),
        start_pts: segment.onset().pts,
        inference: Duration::from_millis(13),
    }
}

#[test]
fn ready_on_return_reuses_one_backend_and_recovers_in_order() {
    let (loaded, ready) = channel();
    let worker = Worker::spawn(Capacity::default(), move || {
        loaded.send(thread::current().id()).unwrap();
        let mut count = 0;
        Ok(move |segment: &Segment| {
            count += 1;
            if count == 2 {
                Err("bad audio".into())
            } else {
                Ok(transcript(segment))
            }
        })
    })
    .unwrap();
    assert_ne!(ready.try_recv().unwrap(), thread::current().id());
    for id in [9, 2, 6] {
        worker.try_submit(request(id)).unwrap();
    }
    let mut responses = Vec::new();
    worker.shutdown(|r| responses.push(r)).unwrap();
    assert_eq!(
        responses.iter().map(|r| r.id).collect::<Vec<_>>(),
        [9, 2, 6]
    );
    for response in responses {
        let start = Duration::from_millis(response.id * 200);
        let end = start + Duration::from_millis(200);
        let pts = Some(start + Duration::from_millis(7));
        if response.id == 2 {
            let error = response.result.unwrap_err();
            assert_eq!(error.message, "bad audio");
            assert_eq!((error.start, error.end, error.start_pts), (start, end, pts));
        } else {
            let result = response.result.unwrap();
            assert_eq!(result.text, response.id.to_string());
            assert_eq!(result.inference, Duration::from_millis(13));
            assert_eq!(
                (result.start, result.end, result.start_pts),
                (start, end, pts)
            );
        }
    }
}

#[test]
fn default_queue_holds_four_waiting_segments_and_returns_rejected_audio() {
    let (entered, running) = sync_channel(0);
    let (resume, wait) = sync_channel(0);
    let mut worker = Worker::spawn(Capacity::default(), move || {
        Ok(move |s: &Segment| {
            if s.start().is_zero() {
                entered.send(()).unwrap();
                wait.recv().unwrap();
            }
            Ok(transcript(s))
        })
    })
    .unwrap();
    worker.try_submit(request(0)).unwrap();
    running.recv().unwrap();
    for id in 1..=4 {
        worker.try_submit(request(id)).unwrap();
    }
    let pending = request(5);
    let frames = pending.segment.frames().as_ptr();
    let rejected = worker.try_submit(pending);
    resume.send(()).unwrap();
    let Err(TrySendError::Full(returned)) = rejected else {
        panic!("expected full")
    };
    assert_eq!(returned.id, 5);
    assert_eq!(returned.segment.frames().as_ptr(), frames);
    worker.close();
    let Err(TrySendError::Disconnected(returned)) = worker.try_submit(returned) else {
        panic!("expected closed")
    };
    assert_eq!(returned.segment.frames().as_ptr(), frames);
    let ids: Vec<_> = worker.results().iter().map(|r| r.id).collect();
    assert_eq!(ids, [0, 1, 2, 3, 4]);
    worker.shutdown(|_| panic!("already drained")).unwrap();
}

// The second call proves the first result occupies the sole slot. No third
// inference can begin until the consumer reads or disconnects.
fn saturated() -> (Worker, Receiver<i16>) {
    let (called, calls) = channel();
    let worker = Worker::spawn(
        Capacity {
            requests: 1,
            results: 1,
        },
        move || {
            Ok(move |s: &Segment| {
                called.send(s.onset().samples[0]).unwrap();
                Ok(transcript(s))
            })
        },
    )
    .unwrap();
    for id in 1..=2 {
        worker.try_submit(request(id)).unwrap();
        assert_eq!(calls.recv().unwrap(), id as i16);
    }
    worker.try_submit(request(3)).unwrap();
    assert!(matches!(
        worker.try_submit(request(4)),
        Err(TrySendError::Full(_))
    ));
    (worker, calls)
}

#[test]
fn shutdown_drains_both_full_channels_and_joins() {
    let (worker, calls) = saturated();
    let mut ids = Vec::new();
    worker.shutdown(|r| ids.push(r.id)).unwrap();
    assert_eq!(ids, [1, 2, 3]);
    assert_eq!(calls.try_recv(), Ok(3));
    assert_eq!(calls.try_recv(), Err(TryRecvError::Disconnected));
}

#[test]
fn abandoning_full_channels_releases_sender_and_joins() {
    let (worker, calls) = saturated();
    drop(worker);
    assert_eq!(calls.try_recv(), Err(TryRecvError::Disconnected));
}

#[test]
fn startup_reports_failure_or_panic_without_a_handle() {
    type Backend = fn(&Segment) -> Result<Transcript, String>;
    let failed = Worker::spawn(Capacity::default(), || {
        Err::<Backend, _>("load failed".into())
    });
    assert!(
        matches!(failed, Err(WorkerError::Initialization(message)) if message == "load failed")
    );
    let crashed = Worker::spawn(Capacity::default(), || -> Result<Backend, String> {
        panic!("load panic")
    });
    assert!(matches!(crashed, Err(WorkerError::Panicked)));
    for (requests, results) in [(0, 1), (1, 0)] {
        let invalid = Worker::spawn(
            Capacity { requests, results },
            || -> Result<Backend, String> { unreachable!() },
        );
        assert!(matches!(invalid, Err(WorkerError::InvalidCapacity)));
    }
}

#[test]
fn fatal_inference_panic_disconnects_results_and_is_reported_at_join() {
    let worker = Worker::spawn(Capacity::default(), || Ok(|_: &Segment| panic!("fatal"))).unwrap();
    worker.try_submit(request(1)).unwrap();
    assert!(worker.results().recv().is_err());
    assert!(matches!(
        worker.shutdown(|_| unreachable!()),
        Err(WorkerError::Panicked)
    ));
}

mod live;
mod service;
