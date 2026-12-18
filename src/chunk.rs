//! Fixed-duration chunks of normalised mono PCM.
use crate::SAMPLE_RATE;
use std::time::Duration;

pub const CHUNK_SAMPLES: usize = SAMPLE_RATE as usize * 20 / 1000;

/// One owned 20 ms block. Both indices are zero-based within the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChunk {
    pub samples: [i16; CHUNK_SAMPLES],
    pub sequence: u64,
    pub start_sample: u64,
}

impl AudioChunk {
    /// Time of the first sample relative to the stream's beginning.
    pub fn timestamp(&self) -> Duration {
        let rate = u64::from(SAMPLE_RATE);
        let seconds = self.start_sample / rate;
        let nanos = (self.start_sample % rate) * 1_000_000_000 / rate;
        Duration::new(seconds, nanos as u32)
    }
}

/// Buffers at most one chunk and keeps no references to input or output.
pub struct Chunker {
    pending: [i16; CHUNK_SAMPLES],
    filled: usize,
    sequence: u64,
}

impl Default for Chunker {
    fn default() -> Self {
        Self::new()
    }
}

impl Chunker {
    pub fn new() -> Self {
        Self {
            pending: [0; CHUNK_SAMPLES],
            filled: 0,
            sequence: 0,
        }
    }

    /// Deliver each complete chunk synchronously by value, retaining the tail.
    pub fn process(&mut self, mut input: &[i16], mut emit: impl FnMut(AudioChunk)) {
        while !input.is_empty() {
            let count = input.len().min(CHUNK_SAMPLES - self.filled);
            let (part, rest) = input.split_at(count);
            self.pending[self.filled..self.filled + count].copy_from_slice(part);
            input = rest;
            self.filled += count;
            if self.filled == CHUNK_SAMPLES {
                let sequence = self.sequence;
                self.sequence += 1;
                self.filled = 0;
                emit(AudioChunk {
                    samples: self.pending,
                    sequence,
                    start_sample: sequence * CHUNK_SAMPLES as u64,
                });
            }
        }
    }

    /// Discard the incomplete tail and start a fresh stream.
    #[must_use = "finish returns the number of discarded samples"]
    pub fn finish(&mut self) -> usize {
        let discarded = self.filled;
        self.reset();
        discarded
    }

    /// Abandon the current stream, including its pending samples.
    pub fn reset(&mut self) {
        self.filled = 0;
        self.sequence = 0;
    }
}
