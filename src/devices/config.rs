use std::{
    ffi::OsString,
    fmt,
    num::{NonZeroU16, NonZeroU32},
};

use cpal::{DeviceId, HostId, SampleFormat, SupportedStreamConfig, SupportedStreamConfigRange};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CaptureConfig {
    pub(super) sample_rate: u32,
    pub(super) channels: u16,
    pub(super) sample_format: SampleFormat,
}

pub(super) const PREFERRED: CaptureConfig = CaptureConfig {
    sample_rate: 16_000,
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

#[derive(Default)]
pub(super) struct Overrides {
    sample_rate: Option<NonZeroU32>,
    channels: Option<NonZeroU16>,
    sample_format: Option<SampleFormat>,
}

#[derive(Default)]
pub(super) struct Options {
    pub(super) device: Option<DeviceId>,
    pub(super) overrides: Overrides,
}

impl Options {
    pub(super) fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let mut options = Self::default();
        while let Some(flag) = args.next() {
            let flag = match flag.to_str() {
                Some(flag @ ("--device" | "--sample-rate" | "--channels" | "--sample-format")) => {
                    flag
                }
                _ => {
                    return Err(format!(
                        "unexpected config argument {flag:?}. Run `voxd --help` for usage."
                    ));
                }
            };
            let value = args
                .next()
                .ok_or_else(|| format!("{flag} requires a value. Run `voxd --help` for usage."))?;
            let value = value
                .to_str()
                .ok_or_else(|| format!("{flag} requires a UTF-8 value"))?;
            if value.starts_with("--") {
                return Err(format!(
                    "{flag} requires a value before {value}. Run `voxd --help` for usage."
                ));
            }
            match flag {
                "--device" => options.device = Some(parse_device_id(value)?),
                "--sample-rate" => options.overrides.sample_rate = Some(value.parse().map_err(|_| {
                    format!("invalid sample rate {value:?}. Provide a positive whole number in Hz.")
                })?),
                "--channels" => options.overrides.channels = Some(value.parse().map_err(|_| {
                    format!("invalid channel count {value:?}. Provide a positive whole number of channels.")
                })?),
                _ => options.overrides.sample_format = Some(parse_sample_format(value)?),
            }
        }
        Ok(options)
    }
}

fn parse_device_id(value: &str) -> Result<DeviceId, String> {
    match value.parse::<DeviceId>() {
        Ok(id) if id.0 == HostId::Alsa && !id.1.is_empty() => Ok(id),
        _ => Err(format!(
            "invalid ALSA device ID {value:?}. Use an ID from `voxd devices`."
        )),
    }
}

fn parse_sample_format(value: &str) -> Result<SampleFormat, String> {
    use SampleFormat::*;
    Ok(match value {
        "i8" => I8,
        "i16" => I16,
        "i24" => I24,
        "i32" => I32,
        "i64" => I64,
        "u8" => U8,
        "u16" => U16,
        "u24" => U24,
        "u32" => U32,
        "u64" => U64,
        "f32" => F32,
        "f64" => F64,
        "dsdu8" => DsdU8,
        "dsdu16" => DsdU16,
        "dsdu32" => DsdU32,
        _ => {
            return Err(format!(
                "unknown sample format {value:?}. Run `voxd --help` for format names."
            ));
        }
    })
}

#[derive(Debug)]
pub(super) struct NegotiatedConfig {
    pub(super) effective: CaptureConfig,
    pub(super) fell_back: bool,
}

impl NegotiatedConfig {
    pub(super) fn requires_conversion(&self) -> bool {
        self.effective != PREFERRED
    }
}

pub(super) fn negotiate(
    supported: &[SupportedStreamConfigRange],
    default: impl FnOnce() -> Result<CaptureConfig, String>,
    overrides: &Overrides,
) -> Result<NegotiatedConfig, String> {
    let supports = |config: CaptureConfig| {
        supported.iter().any(|range| {
            range.channels() == config.channels
                && range.sample_format() == config.sample_format
                && (range.min_sample_rate()..=range.max_sample_rate()).contains(&config.sample_rate)
        })
    };
    let fell_back = !supports(PREFERRED);
    let automatic = if fell_back { default()? } else { PREFERRED };
    let effective = CaptureConfig {
        sample_rate: overrides
            .sample_rate
            .map_or(automatic.sample_rate, NonZeroU32::get),
        channels: overrides
            .channels
            .map_or(automatic.channels, NonZeroU16::get),
        sample_format: overrides.sample_format.unwrap_or(automatic.sample_format),
    };

    let has_overrides = overrides.sample_rate.is_some()
        || overrides.channels.is_some()
        || overrides.sample_format.is_some();
    if has_overrides && !supports(effective) {
        return Err(format!(
            "unsupported input configuration ({effective}). Remove or change the overrides, or use another input from `voxd devices`. Automatic configuration is {automatic}."
        ));
    }
    Ok(NegotiatedConfig {
        effective,
        fell_back,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::SupportedBufferSize;

    const DEFAULT: CaptureConfig = CaptureConfig {
        sample_rate: 48_000,
        channels: 2,
        sample_format: SampleFormat::F32,
    };

    fn range(
        channels: u16,
        min: u32,
        max: u32,
        format: SampleFormat,
    ) -> SupportedStreamConfigRange {
        SupportedStreamConfigRange::new(channels, min, max, SupportedBufferSize::Unknown, format)
    }

    #[test]
    fn preferred_uses_a_rate_inside_the_range_without_querying_default() {
        let supported = [range(1, 8_000, 48_000, SampleFormat::I16)];
        let result = negotiate(
            &supported,
            || panic!("default isn't needed"),
            &Overrides::default(),
        )
        .unwrap();
        assert_eq!(result.effective, PREFERRED);
        assert!(!result.fell_back);
        assert!(!result.requires_conversion());
    }

    #[test]
    fn falls_back_to_device_default() {
        let supported = [range(2, 44_100, 48_000, SampleFormat::F32)];
        let result = negotiate(&supported, || Ok(DEFAULT), &Overrides::default()).unwrap();
        assert_eq!(result.effective, DEFAULT);
        assert!(result.fell_back);
        assert!(result.requires_conversion());
    }

    #[test]
    fn parses_and_applies_combined_overrides() {
        let options = Options::parse(
            [
                "--device",
                "alsa:hw:CARD=USB,DEV=0",
                "--channels",
                "2",
                "--sample-rate",
                "48000",
                "--sample-format",
                "f32",
            ]
            .into_iter()
            .map(OsString::from),
        )
        .unwrap();
        assert_eq!(
            options.device.unwrap().to_string(),
            "alsa:hw:CARD=USB,DEV=0"
        );
        let supported = [
            range(1, 16_000, 16_000, SampleFormat::I16),
            range(2, 44_100, 48_000, SampleFormat::F32),
        ];
        let result = negotiate(
            &supported,
            || panic!("default isn't needed"),
            &options.overrides,
        )
        .unwrap();
        assert_eq!(result.effective, DEFAULT);
        assert!(!result.fell_back);
        assert!(result.requires_conversion());
    }

    #[test]
    fn partial_override_inherits_other_fields_from_fallback() {
        let overrides = Overrides {
            sample_rate: NonZeroU32::new(44_100),
            ..Overrides::default()
        };
        let supported = [range(2, 44_100, 48_000, SampleFormat::F32)];
        let result = negotiate(&supported, || Ok(DEFAULT), &overrides).unwrap();
        assert_eq!(
            result.effective,
            CaptureConfig {
                sample_rate: 44_100,
                ..DEFAULT
            }
        );
        assert!(result.fell_back);
    }

    #[test]
    fn rejects_values_only_supported_in_different_combinations() {
        let supported = [
            range(1, 16_000, 48_000, SampleFormat::I16),
            range(2, 16_000, 16_000, SampleFormat::I16),
        ];
        let overrides = Overrides {
            sample_rate: NonZeroU32::new(48_000),
            channels: NonZeroU16::new(2),
            ..Overrides::default()
        };
        let error = negotiate(&supported, || Ok(DEFAULT), &overrides).unwrap_err();
        assert!(error.contains("unsupported input configuration (48000 Hz, 2 channel(s), i16)"));
        assert!(error.contains("voxd devices"));
    }

    #[test]
    fn includes_both_rate_bounds_and_rejects_rates_outside_them() {
        let supported = [range(1, 8_000, 48_000, SampleFormat::I16)];
        for (rate, expected) in [
            (7_999, false),
            (8_000, true),
            (48_000, true),
            (48_001, false),
        ] {
            let overrides = Overrides {
                sample_rate: NonZeroU32::new(rate),
                ..Overrides::default()
            };
            assert_eq!(
                negotiate(&supported, || Ok(DEFAULT), &overrides).is_ok(),
                expected,
                "rate {rate}"
            );
        }
    }

    #[test]
    fn rejects_display_names_and_empty_device_ids() {
        for id in ["USB Microphone", "alsa:", "other:hw:0"] {
            let error = parse_device_id(id).unwrap_err();
            assert!(error.contains("invalid ALSA device ID"));
            assert!(error.contains("voxd devices"));
        }
    }
}
