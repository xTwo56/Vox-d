//! Stateful WebRTC voice activity detection for canonical Vox-d chunks.
use crate::chunk::{AudioChunk, CHUNK_SAMPLES};
use webrtc_vad::{SampleRate, Vad, VadMode};

/// Higher modes reject more non-speech but can miss quieter speech.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Sensitivity {
    #[default]
    Quality = 0,
    LowBitrate = 1,
    Aggressive = 2,
    VeryAggressive = 3,
}

impl TryFrom<u8> for Sensitivity {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Quality),
            1 => Ok(Self::LowBitrate),
            2 => Ok(Self::Aggressive),
            3 => Ok(Self::VeryAggressive),
            _ => Err("VAD mode must be 0, 1, 2, or 3"),
        }
    }
}

impl From<Sensitivity> for VadMode {
    fn from(value: Sensitivity) -> Self {
        match value {
            Sensitivity::Quality => Self::Quality,
            Sensitivity::LowBitrate => Self::LowBitrate,
            Sensitivity::Aggressive => Self::Aggressive,
            Sensitivity::VeryAggressive => Self::VeryAggressive,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ClassifiedChunk {
    pub chunk: AudioChunk,
    pub speech: bool,
}

pub struct Detector {
    engine: Vad,
    sensitivity: Sensitivity,
    last_sequence: Option<u64>,
}

impl Detector {
    pub fn new(sensitivity: Sensitivity) -> Self {
        Self {
            engine: Vad::new_with_rate_and_mode(SampleRate::Rate16kHz, sensitivity.into()),
            sensitivity,
            last_sequence: None,
        }
    }

    /// Clear audio history while keeping the configured mode and sample rate.
    pub fn reset(&mut self) {
        self.engine.reset();
        self.engine.set_sample_rate(SampleRate::Rate16kHz);
        self.engine.set_mode(self.sensitivity.into());
        self.last_sequence = None;
    }

    /// Classify one chunk and return it with the original PCM and timing.
    pub fn classify(&mut self, chunk: AudioChunk) -> Result<ClassifiedChunk, &'static str> {
        if chunk.discontinuity
            || self
                .last_sequence
                .is_some_and(|last| last.checked_add(1) != Some(chunk.sequence))
        {
            self.reset();
        }
        let speech = self.detect(&chunk.samples)?;
        self.last_sequence = Some(chunk.sequence);
        Ok(ClassifiedChunk { chunk, speech })
    }

    fn detect(&mut self, samples: &[i16]) -> Result<bool, &'static str> {
        // libfvad accepts several lengths. Vox-d accepts exactly 20 ms.
        // Validate before calling the binding, which indexes samples[0].
        if samples.len() != CHUNK_SAMPLES {
            return Err("VAD requires 320 samples of 16 kHz mono PCM");
        }
        self.engine
            .is_voice_segment(samples)
            .map_err(|()| "WebRTC VAD rejected a canonical chunk")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_noncanonical_frames() {
        let mut detector = Detector::new(Sensitivity::default());
        for len in [0, 319, 321, 480] {
            assert!(detector.detect(&vec![0; len]).is_err());
        }
        assert_eq!(detector.detect(&[0; CHUNK_SAMPLES]), Ok(false));
    }
}
