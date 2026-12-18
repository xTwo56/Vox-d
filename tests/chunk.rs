#![cfg(target_os = "linux")]

use std::time::Duration;
use voxd::{
    CaptureConfig, PREFERRED,
    chunk::{AudioChunk, Chunker},
    normalise::Normaliser,
};

#[test]
fn exact_chunk_is_emitted_immediately() {
    let mut chunker = Chunker::new();
    let mut chunks = Vec::new();
    chunker.process(&[7; 320], |chunk| chunks.push(chunk));
    assert_eq!(
        chunks,
        [AudioChunk {
            samples: [7; 320],
            sequence: 0,
            start_sample: 0
        }]
    );
    assert_eq!(chunker.finish(), 0);
}

#[test]
fn empty_calls_preserve_pending_samples_and_finish_discards_only_the_tail() {
    let mut chunker = Chunker::new();
    chunker.process(&[], |_| panic!());
    chunker.process(&[1; 319], |_| panic!());
    chunker.process(&[], |_| panic!());
    let mut chunks = Vec::new();
    chunker.process(&[2; 320], |chunk| chunks.push(chunk));
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].samples[..319], [1; 319]);
    assert_eq!(chunks[0].samples[319], 2);
    assert_eq!(chunker.finish(), 319);
    assert_eq!(chunker.finish(), 0);
    chunker.process(&[3; 320], |chunk| chunks.push(chunk));
    assert_eq!(chunks[1].sequence, 0);
    assert_eq!(chunks[1].start_sample, 0);
    assert_eq!(chunks[1].samples, [3; 320]);
}

#[test]
fn reset_abandons_partial_audio_and_restarts_timing() {
    let mut chunker = Chunker::new();
    chunker.process(&[1; 800], |_| {});
    chunker.reset();
    let mut chunks = Vec::new();
    chunker.process(&[2; 320], |chunk| chunks.push(chunk));
    assert_eq!(
        chunks,
        [AudioChunk {
            samples: [2; 320],
            sequence: 0,
            start_sample: 0
        }]
    );
    assert_eq!(chunker.finish(), 0);
}

#[test]
fn ordering_and_timing_are_independent_of_fragmentation() {
    let input: Vec<i16> = (-10000..10000).collect();
    let collect = |size| {
        let mut chunker = Chunker::new();
        let mut chunks = Vec::new();
        for block in input.chunks(size) {
            chunker.process(block, |chunk| chunks.push(chunk));
        }
        assert_eq!(chunker.finish(), 160);
        chunks
    };
    let whole = collect(input.len());
    assert_eq!(whole.len(), 62);
    for (i, chunk) in whole.iter().enumerate() {
        assert_eq!(chunk.samples, input[i * 320..(i + 1) * 320]);
        assert_eq!(chunk.sequence, i as u64);
        assert_eq!(chunk.start_sample, i as u64 * 320);
        assert_eq!(chunk.timestamp(), Duration::from_millis(i as u64 * 20));
    }
    for size in [1, 17, 319, 320, 321, 997] {
        assert_eq!(collect(size), whole);
    }
}

#[test]
fn one_second_of_stereo_audio_yields_fifty_chunks_after_normalisation() {
    let mut normaliser = Normaliser::new(CaptureConfig {
        sample_rate: 48000,
        channels: 2,
        ..PREFERRED
    })
    .unwrap();
    let mut chunker = Chunker::new();
    let mut output = Vec::new();
    let mut chunks = Vec::new();
    for block in vec![12000i16; 96000].chunks(997) {
        normaliser.process(block, &mut output).unwrap();
        chunker.process(&output, |chunk| chunks.push(chunk));
        output.clear();
    }
    normaliser.flush(&mut output).unwrap();
    chunker.process(&output, |chunk| chunks.push(chunk));
    assert_eq!(chunker.finish(), 0);
    assert_eq!(chunks.len(), 50);
    assert_eq!(chunks[49].timestamp(), Duration::from_millis(980));
    assert!(chunks[49].samples[319] > 4000);
}
