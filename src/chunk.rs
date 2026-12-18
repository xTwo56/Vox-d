//! Fixed-duration chunks of normalised mono PCM.
use crate::SAMPLE_RATE;
use std::time::Duration;

pub const CHUNK_SAMPLES: usize = SAMPLE_RATE as usize * 20 / 1000;

/// One owned 20 ms block. Both indices are zero-based within the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChunk {
    pub samples: [i16; CHUNK_SAMPLES],
    pub sequence: u64,
    /// Position in the delivered PCM, excluding lost buffers.
    pub start_sample: u64,
    /// Pipeline presentation time, including any observable gaps.
    pub pts: Option<Duration>,
    pub discontinuity: bool,
    /// GStreamer marked the supplied payload as silence or a gap.
    pub gap: bool,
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
