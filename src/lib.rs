#![cfg(target_os = "linux")]

pub mod asr;
pub mod chunk;
mod daemon_lock;
pub mod ipc;
pub mod metrics;
pub mod pipeline;
pub mod runtime;
pub mod segmentation;
pub mod vad;

pub const SAMPLE_RATE: u32 = 16_000;

/// Classification is independent of the CLI's presentation and filtering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Diagnostic {
    Lifecycle,
    Warning,
    InferenceFailure(u64),
    Statistics,
    Progress,
    Debug,
}

pub(crate) type Reporter<'a> = dyn Fn(Diagnostic, std::fmt::Arguments<'_>) + Sync + 'a;
