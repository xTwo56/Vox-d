#![cfg(target_os = "linux")]

use std::time::Duration;
use voxd::{
    chunk::{AudioChunk, CHUNK_SAMPLES},
    segmentation::{CaptureEnd, Config, Segmenter, State, Termination},
    vad::ClassifiedChunk,
};

fn frame(sequence: u64, speech: bool) -> ClassifiedChunk {
    ClassifiedChunk {
        chunk: AudioChunk {
            samples: [sequence as i16; CHUNK_SAMPLES],
            sequence,
            start_sample: sequence * CHUNK_SAMPLES as u64,
            pts: Some(Duration::from_millis(sequence * 20)),
            discontinuity: false,
            gap: false,
        },
        speech,
    }
}

#[test]
fn delivers_two_utterances_and_keeps_short_pause_inside_first() {
    let mut segmenter = Segmenter::default();
    let speech = |i| (15..25).contains(&i) || (30..40).contains(&i) || (75..90).contains(&i);
    let mut next = [(0..50, 20), (60..100, 15)].into_iter();
    for i in 0..120 {
        if let Some(done) = segmenter.push(frame(i, speech(i))) {
            let (range, positives) = next.next().unwrap();
            assert_eq!(done.reason, Termination::Silence);
            assert_eq!(done.segment.speech_frames(), positives);
            assert_eq!(
                done.segment.frames(),
                range.map(|i| frame(i, speech(i))).collect::<Vec<_>>()
            );
        }
    }
    assert!(next.next().is_none());
    assert!(segmenter.end_capture(CaptureEnd::EndOfStream).is_none());
}

#[test]
fn boundaries_flush_once_and_restart_with_fresh_history() {
    for (cause, reason) in [
        (CaptureEnd::Shutdown, Termination::Shutdown),
        (CaptureEnd::EndOfStream, Termination::EndOfStream),
        (CaptureEnd::Failure, Termination::CaptureFailure),
    ] {
        let mut segmenter = Segmenter::default();
        for i in 100..113 {
            assert!(segmenter.push(frame(i, i < 110)).is_none());
        }
        let done = segmenter.end_capture(cause).unwrap();
        assert_eq!(done.reason, reason);
        assert_eq!(done.segment.start(), Duration::from_secs(2));
        assert_eq!(done.segment.end(), Duration::from_millis(2260));
        assert_eq!(
            segmenter.interrupted(),
            u64::from(cause == CaptureEnd::Failure)
        );
        assert!(segmenter.end_capture(cause).is_none());
        assert_eq!(segmenter.state(), State::Idle);
        assert_eq!(segmenter.active_duration(), Duration::ZERO);

        for i in 0..2 {
            assert!(segmenter.push(frame(i, true)).is_none());
        }
        assert!(segmenter.end_capture(cause).is_none());
        assert_eq!(segmenter.rejected(), 1);
        assert!(segmenter.end_capture(cause).is_none());
        assert_eq!(segmenter.rejected(), 1);

        for i in 0..10 {
            assert!(segmenter.push(frame(i, true)).is_none());
        }
        let restarted = segmenter.end_capture(CaptureEnd::Shutdown).unwrap();
        assert_eq!(
            restarted.segment.frames(),
            (0..10).map(|i| frame(i, true)).collect::<Vec<_>>()
        );
    }
}

#[test]
fn flags_and_sequence_gaps_close_only_the_previous_utterance() {
    for marked in [false, true] {
        let mut segmenter = Segmenter::default();
        for i in 0..12 {
            assert!(segmenter.push(frame(i, true)).is_none());
        }
        let mut boundary = frame(12, true);
        boundary.chunk.discontinuity = marked;
        boundary.chunk.sequence += u64::from(!marked);
        let first_new_sequence = boundary.chunk.sequence;
        let done = segmenter.push(boundary).unwrap();
        assert_eq!(done.reason, Termination::Discontinuity);
        assert_eq!(done.segment.frames().len(), 12);
        assert_eq!(segmenter.interrupted(), 1);
        for i in 13..22 {
            let mut new = frame(i, true);
            new.chunk.sequence += u64::from(!marked);
            assert!(segmenter.push(new).is_none());
        }
        let done = segmenter.end_capture(CaptureEnd::Shutdown).unwrap();
        assert_eq!(done.segment.frames()[0].chunk.sequence, first_new_sequence);
        assert_eq!(done.segment.frames().len(), 10);
        assert!(segmenter.end_capture(CaptureEnd::Shutdown).is_none());
    }
}

#[test]
fn immediate_consumer_receives_continuous_splits_with_bounded_storage() {
    let ms = Duration::from_millis;
    let mut segmenter =
        Segmenter::new(Config::new(ms(0), ms(100), 3, ms(600), ms(400), ms(200), ms(100)).unwrap());
    let mut consumed = 0;
    for i in 0..3_001 {
        if let Some(done) = segmenter.push(frame(i, true)) {
            assert_eq!(done.reason, Termination::MaxDuration);
            assert_eq!(done.segment.frames().len(), 30);
            for chunk in done.segment.frames() {
                assert_eq!(*chunk, frame(consumed, true));
                consumed += 1;
            }
        }
        assert!(segmenter.active_duration() < ms(600));
    }
    assert_eq!(consumed, 3_000);
    let tail = segmenter.end_capture(CaptureEnd::Shutdown).unwrap();
    assert!(tail.segment.is_continuation());
    assert_eq!(tail.segment.frames(), &[frame(consumed, true)]);
    assert!(segmenter.end_capture(CaptureEnd::Shutdown).is_none());
}
