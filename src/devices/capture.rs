use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc::{Receiver, sync_channel},
};

use super::config::CaptureConfig;
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{BufferSize, Device, SampleFormat, SizedSample, Stream, StreamConfig, StreamError};

#[derive(Default)]
pub(super) struct Counters {
    callbacks: AtomicU64,
    samples: AtomicU64,
    frames: AtomicU64,
    pub(super) overflows: AtomicU64,
}

impl Counters {
    fn receive<T>(&self, block: &[T], channels: u16) {
        let count = block.len() as u64;
        self.samples.fetch_add(count, Ordering::Relaxed);
        self.frames
            .fetch_add(count / u64::from(channels), Ordering::Relaxed);
        self.callbacks.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.callbacks.load(Ordering::Relaxed),
            self.samples.load(Ordering::Relaxed),
            self.frames.load(Ordering::Relaxed),
        )
    }
}

pub(super) struct Capture {
    pub(super) stream: Stream,
    pub(super) counters: Arc<Counters>,
    pub(super) errors: Receiver<StreamError>,
}

pub(super) fn start(device: &Device, config: CaptureConfig) -> Result<Capture, String> {
    use SampleFormat::*;
    match config.sample_format {
        I8 => build::<i8>(device, config),
        I16 => build::<i16>(device, config),
        I24 => build::<cpal::I24>(device, config),
        I32 => build::<i32>(device, config),
        I64 => build::<i64>(device, config),
        U8 => build::<u8>(device, config),
        U16 => build::<u16>(device, config),
        U24 => build::<cpal::U24>(device, config),
        U32 => build::<u32>(device, config),
        U64 => build::<u64>(device, config),
        F32 => build::<f32>(device, config),
        F64 => build::<f64>(device, config),
        other => Err(format!(
            "capture does not support {other}. Select a supported PCM format with --sample-format."
        )),
    }
}

fn build<T: SizedSample>(device: &Device, config: CaptureConfig) -> Result<Capture, String> {
    let counters = Arc::new(Counters::default());
    let data_counts = Arc::clone(&counters);
    let error_counts = Arc::clone(&counters);
    let (send, errors) = sync_channel(1);
    let channels = config.channels;
    let stream = device
        .build_input_stream(
            &StreamConfig {
                channels,
                sample_rate: config.sample_rate,
                buffer_size: BufferSize::Default,
            },
            move |block: &[T], _| data_counts.receive(block, channels),
            move |error| match error {
                StreamError::BufferUnderrun => {
                    error_counts.overflows.fetch_add(1, Ordering::Relaxed);
                }
                fatal => {
                    let _ = send.try_send(fatal);
                }
            },
            None,
        )
        .map_err(|error| format!("could not build input stream ({config}): {error}"))?;
    stream
        .play()
        .map_err(|error| format!("could not start input stream ({config}): {error}"))?;
    Ok(Capture {
        stream,
        counters,
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_successive_variable_length_blocks() {
        for channels in [1, 2] {
            let stats = Counters::default();
            stats.receive(&[0i16; 6], channels);
            stats.receive(&[0i16; 10], channels);
            stats.receive(&[] as &[i16], channels);
            assert_eq!(stats.snapshot(), (3, 16, 16 / u64::from(channels)));
        }
    }
}
