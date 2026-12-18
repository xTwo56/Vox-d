//! Streaming conversion from interleaved capture PCM to mono 16 kHz i16.
use crate::{CaptureConfig, PREFERRED};
use cpal::{FromSample, SampleFormat, SizedSample};
use rubato::{FftFixedInOut, Resampler};

/// Owns one stream's partial frame and filter history. Output belongs to the caller.
pub struct Normaliser {
    config: CaptureConfig,
    sum: f32,
    filled: u16,
    filter: Option<Filter>,
}

impl Normaliser {
    pub fn new(config: CaptureConfig) -> Result<Self, String> {
        use SampleFormat::*;
        if config.channels == 0 {
            return Err("expected at least one input channel".into());
        }
        if !matches!(
            config.sample_format,
            I8 | I16 | I24 | I32 | I64 | U8 | U16 | U24 | U32 | U64 | F32 | F64
        ) {
            return Err(format!("unsupported PCM format {}", config.sample_format));
        }
        let filter = match config.sample_rate {
            rate if rate == PREFERRED.sample_rate => None,
            8000..=192000 => Some(Filter::new(config.sample_rate as usize)?),
            rate => {
                return Err(format!(
                    "unsupported input rate {rate} Hz (expected 8000..=192000)"
                ));
            }
        };
        Ok(Self {
            config,
            sum: 0.,
            filled: 0,
            filter,
        })
    }

    /// Append available output. A block may end anywhere in an interleaved frame.
    pub fn process<T: SizedSample>(
        &mut self,
        input: &[T],
        output: &mut Vec<i16>,
    ) -> Result<(), String>
    where
        f32: FromSample<T>,
        i16: FromSample<T>,
    {
        if T::FORMAT != self.config.sample_format {
            return Err(format!(
                "expected {}, received {}",
                self.config.sample_format,
                T::FORMAT
            ));
        }
        if self.config == PREFERRED {
            // For i16 -> i16, FromSample is the identity (no float round trip).
            output.extend(input.iter().map(|s| s.to_sample::<i16>()));
            return Ok(());
        }
        for &sample in input {
            let value = sample.to_sample::<f32>();
            self.sum += if value.is_nan() {
                0.
            } else {
                value.clamp(-1., 1.)
            };
            self.filled += 1;
            if self.filled == self.config.channels {
                let mono = self.sum / f32::from(self.filled);
                self.sum = 0.;
                self.filled = 0;
                if let Some(filter) = &mut self.filter {
                    filter.input.push(mono);
                    if filter.input.len() == filter.engine.input_frames_next() {
                        filter.run(output, filter.scratch.len())?;
                    }
                } else {
                    output.push(pcm(mono));
                }
            }
        }
        Ok(())
    }

    /// Discard an incomplete channel frame, append delayed audio and reset.
    pub fn flush(&mut self, output: &mut Vec<i16>) -> Result<(), String> {
        if let Some(filter) = &mut self.filter {
            // Full blocks have an exact integer ratio. Round only the final remainder.
            let partial = (filter.input.len() as u64 * u64::from(PREFERRED.sample_rate)
                + u64::from(self.config.sample_rate / 2))
                / u64::from(self.config.sample_rate);
            let mut remaining = partial as usize + filter.engine.output_delay() - filter.skip;
            while remaining > 0 {
                filter.input.resize(filter.engine.input_frames_next(), 0.);
                remaining -= filter.run(output, remaining)?;
            }
        }
        self.reset();
        Ok(())
    }

    /// Abandon pending audio and reuse allocations for a new stream.
    pub fn reset(&mut self) {
        self.sum = 0.;
        self.filled = 0;
        if let Some(filter) = &mut self.filter {
            filter.engine.reset();
            filter.input.clear();
            filter.skip = filter.engine.output_delay();
        }
    }
}

fn pcm(sample: f32) -> i16 {
    // Rust's float-to-integer cast saturates, including filter overshoot.
    (sample * 32768.).round() as i16
}

struct Filter {
    engine: FftFixedInOut<f32>,
    input: Vec<f32>,
    scratch: Vec<f32>,
    skip: usize,
}

impl Filter {
    fn new(rate: usize) -> Result<Self, String> {
        let engine = FftFixedInOut::new(rate, PREFERRED.sample_rate as usize, rate / 50, 1)
            .map_err(|error| format!("cannot resample {rate} Hz: {error}"))?;
        Ok(Self {
            input: Vec::with_capacity(engine.input_frames_next()),
            scratch: vec![0.; engine.output_frames_next()],
            skip: engine.output_delay(),
            engine,
        })
    }

    fn run(&mut self, output: &mut Vec<i16>, limit: usize) -> Result<usize, String> {
        let (_, produced) = self
            .engine
            .process_into_buffer(&[&self.input], &mut [&mut self.scratch], None)
            .map_err(|error| format!("resampling failed: {error}"))?;
        self.input.clear();
        let available = &self.scratch[self.skip..produced];
        self.skip = 0;
        let count = limit.min(available.len());
        output.extend(available[..count].iter().copied().map(pcm));
        Ok(count)
    }
}
