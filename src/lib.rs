#![cfg(target_os = "linux")]

use cpal::{SampleFormat, SupportedStreamConfig};
use std::fmt;

pub mod chunk;
pub mod normalise;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: SampleFormat,
}

pub const SAMPLE_RATE: u32 = 16_000;

pub const PREFERRED: CaptureConfig = CaptureConfig {
    sample_rate: SAMPLE_RATE,
    channels: 1,
    sample_format: SampleFormat::I16,
};

impl From<SupportedStreamConfig> for CaptureConfig {
    fn from(config: SupportedStreamConfig) -> Self {
        Self {
            sample_rate: config.sample_rate(),
            channels: config.channels(),
            sample_format: config.sample_format(),
        }
    }
}

impl fmt::Display for CaptureConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} Hz, {} channel(s), {}",
            self.sample_rate, self.channels, self.sample_format
        )
    }
}
