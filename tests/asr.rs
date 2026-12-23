#![cfg(target_os = "linux")]

use std::{path::PathBuf, time::Duration};
use voxd::{
    asr::{Config, Recognizer},
    chunk::{AudioChunk, CHUNK_SAMPLES},
    segmentation::{CaptureEnd, Segmenter},
    vad::ClassifiedChunk,
};

#[test]
#[ignore = "requires VOXD_ASR_MODEL pointing to a local multilingual Whisper model"]
fn transcribes_public_domain_speech_twice() {
    let model = PathBuf::from(std::env::var_os("VOXD_ASR_MODEL").expect("set VOXD_ASR_MODEL"));
    let config = Config::new("en", Some(2), false).unwrap();
    let engine = Recognizer::load_with_config(&model, config).unwrap();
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
    // Compare identical silence before and after speech. Whisper can produce
    // text for silence, so compare against the fresh-state baseline.
    for source in done.segment.frames() {
        let mut chunk = source.chunk.clone();
        chunk.samples.fill(0);
        chunk.sequence -= 50;
        chunk.start_sample -= 50 * CHUNK_SAMPLES as u64;
        chunk.pts = None;
        assert!(
            segmenter
                .push(ClassifiedChunk {
                    chunk,
                    speech: true
                })
                .is_none()
        );
    }
    let silence = segmenter.end_capture(CaptureEnd::EndOfStream).unwrap();
    let baseline = engine.transcribe_segment(&silence.segment).unwrap();
    for request in 0..2 {
        let result = engine.transcribe_segment(&done.segment).unwrap();
        assert_eq!(result.start, Duration::from_secs(1));
        assert_eq!(result.end, Duration::from_secs(4));
        assert_eq!(result.start_pts, Some(Duration::from_secs(2)));
        assert!(result.text.to_lowercase().contains("fellow"), "{result:?}");
        if request == 0 {
            assert!(
                engine
                    .transcribe_file(std::path::Path::new("Cargo.toml"))
                    .is_err()
            );
            let independent = engine.transcribe_segment(&silence.segment).unwrap();
            assert_eq!(independent.text, baseline.text);
            assert_eq!(independent.start, Duration::ZERO);
            assert_eq!(independent.start_pts, None);
        }
    }
}
