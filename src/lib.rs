#![cfg(target_os = "linux")]

pub mod asr;
pub mod chunk;
pub mod pipeline;
pub mod runtime;
pub mod segmentation;
pub mod vad;

pub const SAMPLE_RATE: u32 = 16_000;
