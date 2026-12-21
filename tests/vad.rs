#![cfg(target_os = "linux")]

use std::time::Duration;
use voxd::{
    chunk::{AudioChunk, CHUNK_SAMPLES},
    segmentation::Segmenter,
    vad::{Detector, Sensitivity},
};

fn chunk(sequence: u64, samples: [i16; CHUNK_SAMPLES]) -> AudioChunk {
    AudioChunk {
        samples,
        sequence,
        start_sample: sequence * CHUNK_SAMPLES as u64,
        pts: Some(Duration::from_millis(sequence * 20)),
        discontinuity: false,
        gap: false,
    }
}

fn speech_chunks() -> impl Iterator<Item = AudioChunk> {
    let pcm = include_bytes!("fixtures/jfk-speech.s16le");
    assert_eq!(pcm.len() % (CHUNK_SAMPLES * 2), 0);
    pcm.chunks_exact(CHUNK_SAMPLES * 2)
        .enumerate()
        .map(|(i, frame)| {
            let samples =
                std::array::from_fn(|j| i16::from_le_bytes([frame[j * 2], frame[j * 2 + 1]]));
            chunk(i as u64, samples)
        })
}

#[test]
fn classifies_silence_and_recorded_speech_preserving_chunks() {
    for mode in 0..=3 {
        let sensitivity = Sensitivity::try_from(mode).unwrap();
        let mut detector = Detector::new(sensitivity);
        for sequence in 0..50 {
            let mut input = chunk(sequence, [0; CHUNK_SAMPLES]);
            input.gap = sequence % 2 == 0;
            let output = detector.classify(input.clone()).unwrap();
            assert!(!output.speech);
            assert_eq!(output.chunk, input);
        }

        detector.reset();
        let positives = speech_chunks()
            .filter(|input| detector.classify(input.clone()).unwrap().speech)
            .count();
        assert!(positives > 0, "no speech detected in mode {mode}");
    }
}

#[test]
fn preserves_hangover_then_resets_at_stream_boundaries() {
    let mut detector = Detector::new(Sensitivity::Aggressive);
    let mut sequence = 0;
    for input in speech_chunks() {
        sequence = input.sequence + 1;
        if detector.classify(input).unwrap().speech {
            break;
        }
    }
    assert!(sequence > 0);
    let silent = chunk(sequence, [0; CHUNK_SAMPLES]);
    assert!(
        detector.classify(silent.clone()).unwrap().speech,
        "WebRTC hangover should persist into contiguous silence"
    );

    for boundary in [0, 1, 2] {
        let train = speech_chunks()
            .find(|input| detector.classify(input.clone()).unwrap().speech)
            .unwrap();
        let mut input = chunk(train.sequence + 1, [0; CHUNK_SAMPLES]);
        match boundary {
            0 => input.discontinuity = true,
            1 => input = chunk(train.sequence + 2, [0; CHUNK_SAMPLES]),
            _ => detector.reset(),
        }
        let result = detector.classify(input.clone()).unwrap();
        assert!(!result.speech);
        assert_eq!(result.chunk, input);
    }

    // A reset must also restore the selected operating mode.
    let mut fresh = Detector::new(Sensitivity::Aggressive);
    detector.reset();
    for input in speech_chunks() {
        assert_eq!(detector.classify(input.clone()), fresh.classify(input));
    }
}

#[test]
fn recorded_speech_confirms_onset_from_webrtc_decisions() {
    let mut detector = Detector::new(Sensitivity::default());
    let mut segmenter = Segmenter::default();
    for input in speech_chunks() {
        let classified = detector.classify(input).unwrap();
        assert!(segmenter.push(classified).is_none());
        if let Some(segment) = segmenter.active() {
            let first = segment.frames()[0].chunk.sequence as usize;
            for (frame, original) in segment.frames().iter().zip(speech_chunks().skip(first)) {
                assert_eq!(frame.chunk, original);
            }
            assert!(
                segment
                    .frames()
                    .iter()
                    .rev()
                    .take(5)
                    .filter(|f| f.speech)
                    .count()
                    >= 3
            );
            return;
        }
    }
    panic!("no confirmed onset in speech fixture");
}
