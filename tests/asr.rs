#![cfg(target_os = "linux")]

use std::{path::PathBuf, time::Duration};
use voxd::{
    asr::Recognizer,
    chunk::{AudioChunk, CHUNK_SAMPLES},
    segmentation::{CaptureEnd, Segmenter},
    vad::ClassifiedChunk,
};

#[test]
#[ignore = "requires VOXD_ASR_MODEL pointing to a local multilingual Whisper model"]
fn transcribes_public_domain_speech_twice() {
    let model = PathBuf::from(std::env::var_os("VOXD_ASR_MODEL").expect("set VOXD_ASR_MODEL"));
    let engine = Recognizer::load(&model).unwrap();
    let mut segmenter = Segmenter::default();
    // Fixed decisions isolate recognition from VAD sensitivity.
    for (i, bytes) in include_bytes!("fixtures/jfk-speech.s16le")
        .chunks_exact(CHUNK_SAMPLES * 2)
        .enumerate()
    {
        let sequence = i as u64 + 50;
        let chunk = AudioChunk {
            samples: std::array::from_fn(|j| i16::from_le_bytes([bytes[2 * j], bytes[2 * j + 1]])),
            sequence,
            start_sample: sequence * CHUNK_SAMPLES as u64,
            pts: Some(Duration::from_millis(2000 + i as u64 * 20)),
            gap: false,
            discontinuity: false,
        };
        assert!(
            segmenter
                .push(ClassifiedChunk {
                    chunk,
                    speech: true
                })
                .is_none()
        );
    }
    let done = segmenter.end_capture(CaptureEnd::EndOfStream).unwrap();
    for _ in 0..2 {
        let result = engine.transcribe_segment(&done.segment).unwrap();
        assert_eq!(result.start, Duration::from_secs(1));
        assert_eq!(result.end, Duration::from_secs(4));
        assert_eq!(result.start_pts, Some(Duration::from_secs(2)));
        assert!(result.text.to_lowercase().contains("fellow"), "{result:?}");
    }
}
