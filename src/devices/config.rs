use std::{
    ffi::OsString,
    num::{NonZeroU16, NonZeroU32},
    time::Duration,
};
use voxd::{asr::worker::Drain, segmentation::Config};

pub(super) fn drain(mut lookup: impl FnMut(&str) -> Option<OsString>) -> Result<Drain, String> {
    let mut drain = Drain::default();
    if let Some(value) = lookup("VOXD_ASR_DRAIN_MS") {
        let ms = value
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or("VOXD_ASR_DRAIN_MS must be a non-negative 32-bit millisecond count")?;
        drain.timeout = Duration::from_millis(ms.into());
    }
    if let Some(value) = lookup("VOXD_ASR_STATS") {
        drain.stats = match value.to_str() {
            Some("1") => true,
            Some("0") => false,
            _ => return Err("VOXD_ASR_STATS must be 0 or 1".into()),
        };
    }
    Ok(drain)
}

pub(super) fn segmentation(
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Result<Config, String> {
    let mut setting = |key, default| match lookup(key) {
        None => Ok(default),
        Some(value) => value
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| format!("{key} must be a non-negative whole number")),
    };
    let ms = Duration::from_millis;
    let pre_roll = ms(setting("VOXD_SEGMENT_PRE_ROLL_MS", 300)?);
    let window = ms(setting("VOXD_SEGMENT_ONSET_WINDOW_MS", 100)?);
    let votes = usize::try_from(setting("VOXD_SEGMENT_ONSET_VOTES", 3)?)
        .map_err(|_| "VOXD_SEGMENT_ONSET_VOTES exceeds the supported range")?;
    Config::new(
        pre_roll,
        window,
        votes,
        ms(setting("VOXD_SEGMENT_MAX_MS", 30_000)?),
        ms(setting("VOXD_SEGMENT_SILENCE_MS", 600)?),
        ms(setting("VOXD_SEGMENT_MIN_SPEECH_MS", 200)?),
        ms(setting("VOXD_SEGMENT_PADDING_MS", 200)?),
    )
    .map_err(|err| format!("invalid VOXD_SEGMENT_* configuration: {err}"))
}

#[derive(Default)]
pub(super) struct Overrides {
    sample_rate: Option<NonZeroU32>,
    channels: Option<NonZeroU16>,
    sample_format: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct Options {
    pub(super) device: Option<String>,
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
                        "unexpected audio option {flag:?}. Run `voxd --help` for usage."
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

fn parse_device_id(value: &str) -> Result<String, String> {
    value
        .strip_prefix("pulse:")
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("invalid Pulse device ID {value:?}. Use an ID from `voxd devices`."))
}

fn parse_sample_format(value: &str) -> Result<&'static str, String> {
    match value {
        "i16" => Ok("S16LE"),
        "i24" => Ok("S24LE"),
        "i32" => Ok("S32LE"),
        "u8" => Ok("U8"),
        "f32" => Ok("F32LE"),
        "i8" | "i64" | "u16" | "u24" | "u32" | "u64" | "f64" | "dsdu8" | "dsdu16" | "dsdu32" => {
            Err(format!(
                "pulsesrc does not support {value}. Run `voxd --help` for formats."
            ))
        }
        _ => Err(format!(
            "unknown sample format {value:?}. Run `voxd --help` for format names."
        )),
    }
}

impl Overrides {
    pub(super) fn caps(&self) -> Result<gst::Caps, String> {
        let mut caps = gst::Caps::builder("audio/x-raw").field("layout", "interleaved");
        if let Some(rate) = self.sample_rate {
            let rate =
                i32::try_from(rate.get()).map_err(|_| "sample rate exceeds GStreamer limits")?;
            caps = caps.field("rate", rate);
        }
        if let Some(channels) = self.channels {
            caps = caps.field("channels", i32::from(channels.get()));
        }
        if let Some(format) = self.sample_format {
            caps = caps.field("format", format);
        }
        Ok(caps.build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_settings() {
        let defaults = drain(|_| None).unwrap();
        assert_eq!(defaults.timeout, Duration::from_secs(10));
        assert!(!defaults.stats);
        let enabled =
            drain(|key| Some(if key == "VOXD_ASR_STATS" { "1" } else { "125" }.into())).unwrap();
        assert_eq!(enabled.timeout, Duration::from_millis(125));
        assert!(enabled.stats);
        for (name, value) in [
            ("VOXD_ASR_DRAIN_MS", "-1"),
            ("VOXD_ASR_DRAIN_MS", "4294967296"),
            ("VOXD_ASR_STATS", "yes"),
        ] {
            assert!(
                drain(|key| (key == name).then(|| value.into()))
                    .unwrap_err()
                    .contains(name)
            );
        }
    }

    #[test]
    fn segmentation_settings_validate_overrides_before_capture() {
        assert!(segmentation(|_| None).is_ok());
        assert!(segmentation(|key| (key == "VOXD_SEGMENT_MAX_MS").then(|| "2000".into())).is_ok());

        let invalid = segmentation(|key| (key == "VOXD_SEGMENT_ONSET_VOTES").then(|| "-1".into()));
        assert!(matches!(invalid, Err(message) if message.contains("VOXD_SEGMENT_ONSET_VOTES")));

        let misaligned =
            segmentation(|key| (key == "VOXD_SEGMENT_SILENCE_MS").then(|| "601".into()));
        assert!(matches!(misaligned, Err(message) if message.contains("multiples of 20 ms")));
    }
}
