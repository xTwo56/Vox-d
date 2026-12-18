use std::{
    ffi::OsString,
    num::{NonZeroU16, NonZeroU32},
};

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
