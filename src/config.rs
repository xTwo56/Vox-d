pub(super) mod file;

use std::{
    ffi::{OsStr, OsString},
    num::{NonZeroI32, NonZeroU16, NonZeroU32},
    path::PathBuf,
    time::Duration,
};
use voxd::{
    asr::{
        self,
        worker::{Capacity, Drain},
    },
    runtime::Mode,
    segmentation,
    vad::Sensitivity,
};

/// Command-specific application configuration. Only the selected command's
/// settings are resolved.
pub(super) enum Config {
    Audio {
        command: Audio,
        watchdog: Watchdog,
    },
    Continuous {
        mode: Mode,
        source: Source,
        asr: Asr,
        worker: InferenceWorker,
        processing: Processing,
    },
    Transcribe {
        input: PathBuf,
        asr: Asr,
    },
}

pub(super) enum Audio {
    Devices,
    Inspect(Source),
    Capture(Source, Processing),
}

pub(super) struct Watchdog {
    pub(super) poll_interval: Duration,
    pub(super) stall_timeout: Duration,
    pub(super) shutdown_timeout: Duration,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(100),
            stall_timeout: Duration::from_secs(8),
            shutdown_timeout: Duration::from_secs(3),
        }
    }
}

pub(super) struct Asr {
    pub(super) model: PathBuf,
    pub(super) decoding: asr::Config,
}

#[derive(Debug, Default)]
pub(super) struct InferenceWorker {
    pub(super) capacity: Capacity,
    pub(super) drain: Drain,
}

#[derive(Debug)]
pub(super) struct Processing {
    pub(super) sensitivity: Sensitivity,
    pub(super) segmentation: segmentation::Config,
    pub(super) diagnostics: Diagnostics,
    pub(super) eos_timeout: Duration,
    pub(super) audio_timeout: Duration,
}

#[derive(Debug)]
pub(super) struct Diagnostics {
    pub(super) audio_levels: bool,
    pub(super) vad_stats: bool,
    pub(super) segment_stats: bool,
    pub(super) interval: Duration,
}

impl Default for Processing {
    fn default() -> Self {
        Self {
            sensitivity: Sensitivity::default(),
            segmentation: segmentation::Config::default(),
            diagnostics: Diagnostics {
                audio_levels: false,
                vad_stats: false,
                segment_stats: false,
                interval: Duration::from_secs(1),
            },
            eos_timeout: Duration::from_secs(1),
            audio_timeout: Duration::from_secs(5),
        }
    }
}

impl Processing {
    fn resolve(
        file: &file::File,
        mut lookup: impl FnMut(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        let mut settings = Self::default();
        settings.sensitivity = integer(
            &mut lookup,
            "VOXD_VAD_MODE",
            "[vad].mode",
            file.vad.mode,
            "must be 0, 1, 2, or 3",
            |mode| {
                u8::try_from(mode)
                    .ok()
                    .and_then(|mode| Sensitivity::try_from(mode).ok())
            },
        )?
        .unwrap_or(settings.sensitivity);
        settings.segmentation = segmentation(&file.segmentation, &mut lookup)?;
        let diagnostics = &mut settings.diagnostics;
        let mut enabled = |key, fallback, default| {
            switch(lookup(key), key, fallback).map(|value| value.unwrap_or(default))
        };
        diagnostics.audio_levels = enabled(
            "VOXD_AUDIO_LEVELS",
            file.diagnostics.audio_levels,
            diagnostics.audio_levels,
        )?;
        diagnostics.vad_stats = enabled(
            "VOXD_VAD_STATS",
            file.diagnostics.vad_stats,
            diagnostics.vad_stats,
        )?;
        diagnostics.segment_stats = enabled(
            "VOXD_SEGMENT_STATS",
            file.diagnostics.segment_stats,
            diagnostics.segment_stats,
        )?;
        Ok(settings)
    }
}

impl Config {
    pub(super) fn audio(
        command: &OsStr,
        args: impl Iterator<Item = OsString>,
        file: &file::File,
        lookup: impl FnMut(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        let command = if command == "devices" {
            Audio::Devices
        } else {
            let source = Source::parse(args)?.with_file(&file.capture)?;
            if command == "config" {
                Audio::Inspect(source)
            } else {
                Audio::Capture(source, Processing::resolve(file, lookup)?)
            }
        };
        Ok(Self::Audio {
            command,
            watchdog: Watchdog::default(),
        })
    }
}

// Validate the effective integer. A supplied value, including zero, always
// takes precedence over the lower layer.
fn integer<T>(
    lookup: &mut impl FnMut(&str) -> Option<OsString>,
    env_key: &str,
    file_key: &str,
    fallback: Option<i64>,
    constraint: &str,
    validate: impl FnOnce(i64) -> Option<T>,
) -> Result<Option<T>, String> {
    let (value, key) = match lookup(env_key) {
        Some(raw) => (
            raw.to_str()
                .and_then(|text| text.parse().ok())
                .ok_or_else(|| format!("{env_key} {constraint}"))?,
            env_key,
        ),
        None => match fallback {
            Some(value) => (value, file_key),
            None => return Ok(None),
        },
    };
    validate(value)
        .map(Some)
        .ok_or_else(|| format!("{key} {constraint}, got {value}"))
}

fn switch(
    raw: Option<OsString>,
    key: &str,
    fallback: Option<bool>,
) -> Result<Option<bool>, String> {
    match raw.as_deref() {
        None => Ok(fallback),
        Some(value) if value == "0" => Ok(Some(false)),
        Some(value) if value == "1" => Ok(Some(true)),
        _ => Err(format!("{key} must be 0 or 1")),
    }
}

fn worker(
    file: &file::Worker,
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Result<InferenceWorker, String> {
    let mut worker = InferenceWorker::default();
    if let Some(ms) = integer(
        &mut lookup,
        "VOXD_ASR_DRAIN_MS",
        "[worker].drain_ms",
        file.drain_ms,
        "must be a non-negative 32-bit millisecond count",
        |ms| u32::try_from(ms).ok(),
    )? {
        worker.drain.timeout = Duration::from_millis(ms.into());
    }
    worker.drain.stats = switch(lookup("VOXD_ASR_STATS"), "VOXD_ASR_STATS", file.stats)?
        .unwrap_or(worker.drain.stats);
    Ok(worker)
}

fn segmentation(
    file: &file::Segmentation,
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Result<segmentation::Config, String> {
    use segmentation::Config;

    let mut setting = |env_key, file_key, fallback, default| {
        integer(
            &mut lookup,
            env_key,
            file_key,
            fallback,
            "must be a non-negative whole number",
            |value| u64::try_from(value).ok(),
        )
        .map(|value| value.unwrap_or(default))
    };
    let pre_roll = Duration::from_millis(setting(
        "VOXD_SEGMENT_PRE_ROLL_MS",
        "[segmentation].pre_roll_ms",
        file.pre_roll_ms,
        Config::DEFAULT_PRE_ROLL_MS,
    )?);
    let window = Duration::from_millis(setting(
        "VOXD_SEGMENT_ONSET_WINDOW_MS",
        "[segmentation].onset_window_ms",
        file.onset_window_ms,
        Config::DEFAULT_ONSET_WINDOW_MS,
    )?);
    let votes = usize::try_from(setting(
        "VOXD_SEGMENT_ONSET_VOTES",
        "[segmentation].onset_votes",
        file.onset_votes,
        Config::DEFAULT_ONSET_VOTES as u64,
    )?)
    .map_err(|_| "VOXD_SEGMENT_ONSET_VOTES exceeds the supported range")?;
    Config::new(
        pre_roll,
        window,
        votes,
        Duration::from_millis(setting(
            "VOXD_SEGMENT_MAX_MS",
            "[segmentation].max_ms",
            file.max_ms,
            Config::DEFAULT_LIMIT_MS,
        )?),
        Duration::from_millis(setting(
            "VOXD_SEGMENT_SILENCE_MS",
            "[segmentation].silence_ms",
            file.silence_ms,
            Config::DEFAULT_ENDPOINT_SILENCE_MS,
        )?),
        Duration::from_millis(setting(
            "VOXD_SEGMENT_MIN_SPEECH_MS",
            "[segmentation].min_speech_ms",
            file.min_speech_ms,
            Config::DEFAULT_MINIMUM_SPEECH_MS,
        )?),
        Duration::from_millis(setting(
            "VOXD_SEGMENT_PADDING_MS",
            "[segmentation].padding_ms",
            file.padding_ms,
            Config::DEFAULT_TRAILING_PADDING_MS,
        )?),
    )
    .map_err(|err| {
        format!("invalid segmentation settings ([segmentation] or VOXD_SEGMENT_*): {err}")
    })
}

#[derive(Default)]
pub(super) struct Overrides {
    sample_rate: Option<NonZeroI32>,
    channels: Option<NonZeroU16>,
    sample_format: Option<&'static str>,
}

pub(super) struct Source {
    pub(super) device: Option<String>,
    pub(super) overrides: Overrides,
    pub(super) buffer_us: i64,
    pub(super) latency_us: i64,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            device: None,
            overrides: Overrides::default(),
            buffer_us: 40_000,
            latency_us: 10_000,
        }
    }
}

impl Source {
    pub(super) fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let mut options = Self::default();
        let mut requested_rate = None;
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
                "--device" => {
                    options.device =
                        Some(parse_device_id(value).map_err(|err| format!("--device: {err}"))?)
                }
                "--sample-rate" => {
                    requested_rate =
                        Some(value.parse::<NonZeroU32>().map_err(|_| {
                            format!("invalid sample rate {value:?} (--sample-rate)")
                        })?);
                }
                "--channels" => {
                    options.overrides.channels = Some(channel_count(
                        value
                            .parse()
                            .map_err(|_| format!("invalid channel count {value:?} (--channels)"))?,
                        "--channels",
                    )?)
                }
                _ => {
                    options.overrides.sample_format = Some(
                        parse_sample_format(value)
                            .map_err(|err| format!("--sample-format: {err}"))?,
                    )
                }
            }
        }
        // Keep the legacy last-value rule for repeated source flags before
        // applying the backend range check.
        options.overrides.sample_rate = requested_rate
            .map(|rate| sample_rate(i64::from(rate.get()), "--sample-rate"))
            .transpose()?;
        Ok(options)
    }

    fn with_file(mut self, file: &file::Capture) -> Result<Self, String> {
        if self.device.is_none() {
            self.device = file
                .device
                .as_deref()
                .map(parse_device_id)
                .transpose()
                .map_err(|err| format!("[capture].device: {err}"))?;
        }
        if self.overrides.sample_format.is_none() {
            self.overrides.sample_format = file
                .sample_format
                .as_deref()
                .map(parse_sample_format)
                .transpose()
                .map_err(|err| format!("[capture].sample_format: {err}"))?;
        }
        if self.overrides.channels.is_none() {
            self.overrides.channels = file
                .channels
                .map(|n| channel_count(n, "[capture].channels"))
                .transpose()?;
        }
        if self.overrides.sample_rate.is_none() {
            self.overrides.sample_rate = file
                .sample_rate
                .map(|n| sample_rate(n, "[capture].sample_rate"))
                .transpose()?;
        }
        Ok(self)
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Display;
        fn constraint(value: Option<impl Display>) -> String {
            value
                .map(|v| v.to_string())
                .unwrap_or_else(|| "auto".into())
        }
        let device = self.device.as_ref().map(|id| format!("pulse:{id}"));
        write!(
            f,
            "device={} sample_rate={} channels={} sample_format={} buffer_us={} latency_us={}",
            device.as_deref().unwrap_or("default"),
            constraint(self.overrides.sample_rate),
            constraint(self.overrides.channels),
            self.overrides.sample_format.unwrap_or("auto"),
            self.buffer_us,
            self.latency_us
        )
    }
}

fn sample_rate(value: i64, key: &str) -> Result<NonZeroI32, String> {
    i32::try_from(value).ok().filter(|&n| n > 0).and_then(NonZeroI32::new)
        .ok_or_else(|| format!("{key}: invalid sample rate {value}. Provide a value from 1 to {} Hz (GStreamer limit).", i32::MAX))
}

fn channel_count(value: i64, key: &str) -> Result<NonZeroU16, String> {
    u16::try_from(value)
        .ok()
        .and_then(NonZeroU16::new)
        .ok_or_else(|| {
            format!(
                "{key}: invalid channel count {value}. Provide a value from 1 to {}.",
                u16::MAX
            )
        })
}

fn parse_device_id(value: &str) -> Result<String, String> {
    value
        .strip_prefix("pulse:")
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("invalid Pulse device ID {value:?}. Use an ID from `voxd devices -v`.")
        })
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
    pub(super) fn caps(&self) -> gst::Caps {
        let mut caps = gst::Caps::builder("audio/x-raw").field("layout", "interleaved");
        if let Some(rate) = self.sample_rate {
            caps = caps.field("rate", rate.get());
        }
        if let Some(channels) = self.channels {
            caps = caps.field("channels", i32::from(channels.get()));
        }
        if let Some(format) = self.sample_format {
            caps = caps.field("format", format);
        }
        caps.build()
    }
}

#[derive(Default)]
struct AsrOverrides {
    model: Option<OsString>,
    language: Option<OsString>,
    threads: Option<OsString>,
    translate: Option<bool>,
}

impl AsrOverrides {
    fn resolve(
        self,
        file: &file::Asr,
        lookup: &mut impl FnMut(&str) -> Option<OsString>,
    ) -> Result<(Option<PathBuf>, asr::Config), String> {
        let (model, model_key) = if let Some(value) = self.model {
            (Some(value.into()), "--model")
        } else if let Some(value) = lookup("VOXD_ASR_MODEL") {
            (Some(value.into()), "VOXD_ASR_MODEL")
        } else {
            (file.model.clone(), "[asr].model")
        };
        if model
            .as_ref()
            .is_some_and(|p: &PathBuf| p.as_os_str().is_empty())
        {
            return Err(format!(
                "{model_key}: empty model path. Provide --model or set VOXD_ASR_MODEL or [asr].model"
            ));
        }

        let (threads, threads_key) = if let Some(raw) = self.threads {
            (Some(parse_threads(&raw, "--threads")?), "--threads")
        } else if let Some(raw) = lookup("VOXD_ASR_THREADS") {
            (
                Some(parse_threads(&raw, "VOXD_ASR_THREADS")?),
                "VOXD_ASR_THREADS",
            )
        } else {
            let threads = file
                .threads
                .map(|n| {
                    i32::try_from(n)
                        .map_err(|_| format!("[asr].threads: ASR thread count out of range: {n}"))
                })
                .transpose()?;
            (threads, "[asr].threads")
        };
        let translate = match self.translate {
            Some(value) => Some(value),
            None => switch(
                lookup("VOXD_ASR_TRANSLATE"),
                "VOXD_ASR_TRANSLATE",
                file.translate,
            )?,
        };

        let (raw, language_key) = if self.language.is_some() {
            (self.language, "--language")
        } else {
            (lookup("VOXD_ASR_LANGUAGE"), "VOXD_ASR_LANGUAGE")
        };
        let (language, language_key) = match raw.as_deref() {
            Some(value) => (
                Some(
                    value
                        .to_str()
                        .ok_or_else(|| format!("{language_key}: ASR language must be UTF-8"))?,
                ),
                language_key,
            ),
            None => (file.language.as_deref(), "[asr].language"),
        };
        let decoding = asr::Config::with_overrides(language, None, translate)
            .map_err(|err| format!("{language_key}: {err}"))?
            .with_thread_count(threads)
            .map_err(|err| format!("{threads_key}: {err}"))?;
        Ok((model, decoding))
    }
}

fn parse_threads(raw: &OsStr, key: &str) -> Result<i32, String> {
    raw.to_str()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| format!("{key}: ASR thread count must be a 32-bit integer"))
}

pub(super) fn recognition(
    mut args: impl Iterator<Item = OsString>,
    mode: Option<Mode>,
    file: &file::File,
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Result<Config, String> {
    let mut overrides = AsrOverrides::default();
    let mut input = None;
    let mut audio = Vec::new();
    while let Some(arg) = args.next() {
        let slot = match arg.to_str() {
            Some("--model") => &mut overrides.model,
            Some("--language") => &mut overrides.language,
            Some("--threads") => &mut overrides.threads,
            Some("--translate" | "--no-translate") => {
                if overrides.translate.replace(arg == "--translate").is_some() {
                    return Err("specify --translate or --no-translate only once".into());
                }
                continue;
            }
            Some("--device" | "--channels" | "--sample-rate" | "--sample-format")
                if mode.is_some() =>
            {
                let value = args
                    .next()
                    .filter(|v| !v.as_encoded_bytes().starts_with(b"--"))
                    .ok_or_else(|| format!("{arg:?} requires a value"))?;
                audio.extend([arg, value]);
                continue;
            }
            _ if mode.is_some() => {
                let command = if mode == Some(Mode::Daemon) {
                    "daemon"
                } else {
                    "listen"
                };
                return Err(format!("unexpected {command} argument {arg:?}"));
            }
            _ if !arg.as_encoded_bytes().starts_with(b"-") && input.is_none() => {
                input = Some(PathBuf::from(arg));
                continue;
            }
            _ => return Err(format!("unexpected transcribe argument {arg:?}")),
        };
        if slot.is_some() {
            return Err(format!("duplicate option {arg:?}"));
        }
        *slot = Some(
            args.next()
                .filter(|v| !v.as_encoded_bytes().starts_with(b"--") && !v.is_empty())
                .ok_or_else(|| {
                    if arg == "--model" {
                        "--model requires a path".to_owned()
                    } else {
                        format!("{arg:?} requires a value")
                    }
                })?,
        );
    }
    if mode.is_none() && input.is_none() {
        return Err("transcribe requires a local WAV file".into());
    }
    let (model, decoding) = overrides.resolve(&file.asr, &mut lookup)?;
    let asr = Asr {
        model: model.ok_or("provide --model or set VOXD_ASR_MODEL or [asr].model")?,
        decoding,
    };
    if let Some(mode) = mode {
        let source = Source::parse(audio.into_iter())?.with_file(&file.capture)?;
        let worker = worker(&file.worker, &mut lookup)?;
        let processing = Processing::resolve(file, lookup)?;
        Ok(Config::Continuous {
            mode,
            source,
            asr,
            worker,
            processing,
        })
    } else {
        Ok(Config::Transcribe {
            input: input.expect("WAV input validated above"),
            asr,
        })
    }
}

/// Inspect every settings group without opening a device or loading a model.
pub(super) fn inspect_resolved(
    args: impl Iterator<Item = OsString>,
    file: &file::File,
    mut lookup: impl FnMut(&str) -> Option<OsString>,
    output: crate::output::Output,
) -> Result<String, String> {
    use crate::output::Level;
    use std::fmt::Write as _;

    let cli = Source::parse(args)?;
    let capture_sources = [
        (
            "Device",
            cli.device.is_some(),
            file.capture.device.is_some(),
        ),
        (
            "Sample rate",
            cli.overrides.sample_rate.is_some(),
            file.capture.sample_rate.is_some(),
        ),
        (
            "Channels",
            cli.overrides.channels.is_some(),
            file.capture.channels.is_some(),
        ),
        (
            "Sample format",
            cli.overrides.sample_format.is_some(),
            file.capture.sample_format.is_some(),
        ),
    ];
    let source = cli.with_file(&file.capture)?;
    let mut environment = Vec::new();
    let mut lookup = |key: &str| {
        let value = lookup(key);
        if value.is_some() && output.enabled(Level::Debug) {
            environment.push(key.to_owned());
        }
        value
    };
    let processing = Processing::resolve(file, &mut lookup)?;
    let (model, decoding) = AsrOverrides::default().resolve(&file.asr, &mut lookup)?;
    let worker = worker(&file.worker, lookup)?;
    let device = source
        .device
        .as_ref()
        .map_or("system default".into(), |id| format!("pulse:{id}"));
    let model = model.map_or("unset".into(), |path| format!("{path:?}"));
    let rate = source
        .overrides
        .sample_rate
        .map_or("auto".into(), |rate| format!("{rate} Hz"));
    let channels = source
        .overrides
        .channels
        .map_or("auto".into(), |n| n.to_string());
    let format = source.overrides.sample_format.unwrap_or("auto");
    let language = decoding.language();
    let mut report = format!(
        "Resolved configuration\n  Device           {device}\n  Sample rate      {rate}\n  Channels         {channels}\n  Sample format    {format}\n  ASR model        {model}\n  ASR language     {language}"
    );
    if output.enabled(Level::Verbose) {
        let diagnostics = processing.diagnostics;
        let watchdog = Watchdog::default();
        let threads = decoding
            .thread_count()
            .map_or("native default".into(), |n| n.to_string());
        let _ = write!(
            report,
            "\n\nCapture\n  Buffer / latency  {} / {} µs\n  EOS timeout       {:?}\n  Audio timeout     {:?}\n\nSpeech\n  VAD mode          {:?}\n{:#}\n\nRecognition\n  Threads           {threads}\n  Translate         {}\n  Drain timeout     {:?}\n  Queue capacities  {} requests / {} results\n\nDiagnostics\n  Audio levels      {}\n  VAD statistics    {}\n  Segment statistics {}\n  ASR statistics    {}\n  Report interval   {:?}\n  Watchdog          {:?} poll / {:?} stall / {:?} shutdown",
            source.buffer_us,
            source.latency_us,
            processing.eos_timeout,
            processing.audio_timeout,
            processing.sensitivity,
            processing.segmentation,
            decoding.translates(),
            worker.drain.timeout,
            worker.capacity.requests,
            worker.capacity.results,
            diagnostics.audio_levels,
            diagnostics.vad_stats,
            diagnostics.segment_stats,
            worker.drain.stats,
            diagnostics.interval,
            watchdog.poll_interval,
            watchdog.stall_timeout,
            watchdog.shutdown_timeout,
        );
    }
    if output.enabled(Level::Debug) {
        let file = file
            .loaded_from
            .as_ref()
            .map_or("none".into(), |path| format!("{path:?}"));
        let environment = if environment.is_empty() {
            "none".into()
        } else {
            environment.join(", ")
        };
        let _ = write!(
            report,
            "\n\nConfiguration sources\n  TOML file         {file}\n  Environment       {environment}"
        );
        for (label, cli, toml) in capture_sources {
            let origin = if cli {
                "CLI"
            } else if toml {
                "TOML"
            } else {
                "default"
            };
            let _ = write!(report, "\n  {label:<17} {origin}");
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> impl Iterator<Item = OsString> {
        values.iter().map(OsString::from)
    }

    #[test]
    fn capture_defaults_keep_source_constraints_unset() {
        let Config::Audio {
            command: Audio::Capture(source, processing),
            watchdog,
        } = Config::audio(
            OsStr::new("capture"),
            args(&[]),
            &file::File::default(),
            |_| None,
        )
        .unwrap()
        else {
            panic!("expected capture");
        };
        assert_eq!(watchdog.poll_interval, Duration::from_millis(100));
        assert_eq!(watchdog.stall_timeout, Duration::from_secs(8));
        assert_eq!(watchdog.shutdown_timeout, Duration::from_secs(3));
        assert!(source.device.is_none());
        assert!(source.overrides.sample_rate.is_none());
        assert!(source.overrides.channels.is_none());
        assert!(source.overrides.sample_format.is_none());
        assert_eq!((source.buffer_us, source.latency_us), (40_000, 10_000));
        assert_eq!(processing.sensitivity, Sensitivity::Quality);
        assert_eq!(processing.segmentation, segmentation::Config::default());
        assert_eq!(processing.eos_timeout, Duration::from_secs(1));
        assert_eq!(processing.audio_timeout, Duration::from_secs(5));
        assert_eq!(processing.diagnostics.interval, Duration::from_secs(1));
        assert!(!processing.diagnostics.audio_levels);
        assert!(!processing.diagnostics.vad_stats);
        assert!(!processing.diagnostics.segment_stats);
    }

    #[test]
    fn capture_resolves_options_and_environment_with_legacy_rules() {
        let Config::Audio {
            command: Audio::Capture(source, processing),
            ..
        } = Config::audio(
            OsStr::new("capture"),
            args(&[
                "--device",
                "pulse:usb",
                "--channels",
                "1",
                "--channels",
                "2",
            ]),
            &file::File::default(),
            |key| match key {
                "VOXD_VAD_MODE" => Some("3".into()),
                "VOXD_SEGMENT_MAX_MS" => Some("2000".into()),
                "VOXD_VAD_STATS" | "VOXD_AUDIO_LEVELS" => Some("1".into()),
                "VOXD_SEGMENT_STATS" => Some("0".into()),
                _ => None,
            },
        )
        .unwrap()
        else {
            panic!("expected capture");
        };
        assert_eq!(source.device.as_deref(), Some("usb"));
        assert_eq!(source.overrides.channels.map(NonZeroU16::get), Some(2));
        assert_eq!(processing.sensitivity, Sensitivity::VeryAggressive);
        let ms = Duration::from_millis;
        assert_eq!(
            processing.segmentation,
            segmentation::Config::new(ms(300), ms(100), 3, ms(2000), ms(600), ms(200), ms(200))
                .unwrap()
        );
        assert!(processing.diagnostics.audio_levels);
        assert!(processing.diagnostics.vad_stats);
        assert!(!processing.diagnostics.segment_stats);
    }

    #[test]
    fn recognition_resolves_only_settings_used_by_the_command() {
        let Config::Transcribe { input, asr } = recognition(
            args(&["speech.wav"]),
            None,
            &file::File::default(),
            |key| match key {
                "VOXD_ASR_MODEL" => Some("env.bin".into()),
                "VOXD_ASR_LANGUAGE" | "VOXD_ASR_THREADS" | "VOXD_ASR_TRANSLATE" => None,
                _ => panic!("unexpected lookup: {key}"),
            },
        )
        .unwrap() else {
            panic!("expected transcribe");
        };
        assert_eq!(input, PathBuf::from("speech.wav"));
        assert_eq!(asr.model, PathBuf::from("env.bin"));
        assert_eq!(asr.decoding, asr::Config::default());

        let Config::Continuous {
            source,
            asr,
            worker,
            ..
        } = recognition(
            args(&[
                "--device",
                "pulse:usb",
                "--model",
                "cli.bin",
                "--language",
                "en",
                "--threads",
                "2",
                "--translate",
            ]),
            Some(Mode::Listen),
            &file::File::default(),
            |key| match key {
                "VOXD_ASR_DRAIN_MS" => Some("125".into()),
                "VOXD_ASR_STATS" => Some("1".into()),
                key if key == "VOXD_VAD_MODE"
                    || key == "VOXD_VAD_STATS"
                    || key == "VOXD_AUDIO_LEVELS"
                    || key.starts_with("VOXD_SEGMENT_") =>
                {
                    None
                }
                _ => panic!("unexpected lookup: {key}"),
            },
        )
        .unwrap()
        else {
            panic!("expected listen");
        };
        assert_eq!(source.device.as_deref(), Some("usb"));
        assert_eq!(asr.model, PathBuf::from("cli.bin"));
        assert_eq!(asr.decoding, asr::Config::new("en", Some(2), true).unwrap());
        assert_eq!((worker.capacity.requests, worker.capacity.results), (4, 4));
        assert_eq!(worker.drain.timeout, Duration::from_millis(125));
        assert!(worker.drain.stats);

        for command in ["config", "devices"] {
            Config::audio(
                OsStr::new(command),
                args(&[]),
                &file::File::default(),
                |key| panic!("unexpected lookup: {key}"),
            )
            .unwrap();
        }
    }

    #[test]
    fn partial_file_settings_feed_capture_and_listen() {
        let file = toml::from_str(
            r#"
            [capture]
            device = "pulse:file"
            sample_rate = 48000
            channels = 2
            sample_format = "f32"

            [vad]
            mode = 2

            [segmentation]
            max_ms = 2000

            [asr]
            model = "file.bin"
            language = "fr"
            threads = 2
            translate = true

            [worker]
            drain_ms = 400
            stats = true

            [diagnostics]
            audio_levels = true
            vad_stats = true
        "#,
        )
        .unwrap();

        let Config::Audio {
            command: Audio::Capture(source, processing),
            ..
        } = Config::audio(
            OsStr::new("capture"),
            args(&["--channels", "1"]),
            &file,
            |key| match key {
                "VOXD_VAD_MODE" => Some("3".into()),
                "VOXD_VAD_STATS" => Some("0".into()),
                _ => None,
            },
        )
        .unwrap()
        else {
            panic!("expected capture");
        };
        assert_eq!(source.device.as_deref(), Some("file"));
        assert_eq!(
            source.overrides.sample_rate.map(NonZeroI32::get),
            Some(48000)
        );
        assert_eq!(source.overrides.channels.map(NonZeroU16::get), Some(1));
        assert_eq!(source.overrides.sample_format, Some("F32LE"));
        assert_eq!(processing.sensitivity, Sensitivity::VeryAggressive);
        let ms = Duration::from_millis;
        assert_eq!(
            processing.segmentation,
            segmentation::Config::new(ms(300), ms(100), 3, ms(2000), ms(600), ms(200), ms(200))
                .unwrap()
        );
        assert!(processing.diagnostics.audio_levels);
        assert!(!processing.diagnostics.vad_stats);
        assert!(!processing.diagnostics.segment_stats);

        let Config::Continuous {
            source,
            asr,
            worker,
            ..
        } = recognition(
            args(&["--threads", "4"]),
            Some(Mode::Listen),
            &file,
            |key| match key {
                "VOXD_ASR_MODEL" => Some("env.bin".into()),
                "VOXD_ASR_THREADS" => panic!("CLI threads must override environment"),
                "VOXD_ASR_DRAIN_MS" => Some("250".into()),
                _ => None,
            },
        )
        .unwrap()
        else {
            panic!("expected listen");
        };
        assert_eq!(source.device.as_deref(), Some("file"));
        assert_eq!(asr.model, PathBuf::from("env.bin"));
        assert_eq!(asr.decoding, asr::Config::new("fr", Some(4), true).unwrap());
        assert_eq!(worker.drain.timeout, ms(250));
        assert!(worker.drain.stats);
    }

    #[test]
    fn file_semantics_are_validated_for_the_selected_command() {
        let file = toml::from_str("[vad]\nmode = 4\n[asr]\nmodel = 'file.bin'").unwrap();
        let result = Config::audio(OsStr::new("capture"), args(&[]), &file, |_| None);
        assert!(matches!(result, Err(message) if message.contains("[vad].mode")));
        assert!(recognition(args(&["speech.wav"]), None, &file, |_| None).is_ok());
        assert!(
            matches!(recognition(args(&[]), Some(Mode::Listen), &file, |_| None),
            Err(message) if message.contains("[vad].mode"))
        );

        let file = toml::from_str("[segmentation]\nsilence_ms = 601").unwrap();
        let result = Processing::resolve(&file, |_| None);
        assert!(matches!(result, Err(message) if message.contains("multiples of 20 ms")));
        let resolved = Processing::resolve(&file, |key| {
            (key == "VOXD_SEGMENT_SILENCE_MS").then(|| "600".into())
        })
        .unwrap();
        assert_eq!(resolved.segmentation, segmentation::Config::default());
    }

    #[test]
    fn explicit_cli_false_overrides_environment_and_file_translation() {
        let file = toml::from_str("[asr]\nmodel = 'file.bin'\ntranslate = true").unwrap();
        let resolve = |options: &[&str]| {
            recognition(args(options), None, &file, |key| {
                (key == "VOXD_ASR_TRANSLATE").then(|| "1".into())
            })
        };
        let Config::Transcribe { asr, .. } = resolve(&["speech.wav", "--no-translate"]).unwrap()
        else {
            panic!("expected transcribe");
        };
        assert_eq!(asr.decoding, asr::Config::default());
        assert!(matches!(
            resolve(&["speech.wav", "--no-translate", "--translate"]),
            Err(message) if message.contains("specify --translate or --no-translate only once")
        ));
    }

    #[test]
    fn drain_settings() {
        let defaults = worker(&file::Worker::default(), |_| None).unwrap().drain;
        assert_eq!(defaults.timeout, Duration::from_secs(10));
        assert!(!defaults.stats);
        let enabled = worker(&file::Worker::default(), |key| {
            Some(if key == "VOXD_ASR_STATS" { "1" } else { "125" }.into())
        })
        .unwrap()
        .drain;
        assert_eq!(enabled.timeout, Duration::from_millis(125));
        assert!(enabled.stats);
        for (name, value) in [
            ("VOXD_ASR_DRAIN_MS", "-1"),
            ("VOXD_ASR_DRAIN_MS", "4294967296"),
            ("VOXD_ASR_STATS", "yes"),
        ] {
            assert!(
                worker(&file::Worker::default(), |key| (key == name)
                    .then(|| value.into()))
                .unwrap_err()
                .contains(name)
            );
        }
    }

    #[test]
    fn segmentation_settings_validate_overrides_before_capture() {
        assert!(segmentation(&file::Segmentation::default(), |_| None).is_ok());
        assert!(
            segmentation(&file::Segmentation::default(), |key| (key
                == "VOXD_SEGMENT_MAX_MS")
                .then(|| "2000".into()))
            .is_ok()
        );

        let invalid = segmentation(&file::Segmentation::default(), |key| {
            (key == "VOXD_SEGMENT_ONSET_VOTES").then(|| "-1".into())
        });
        assert!(matches!(invalid, Err(message) if message.contains("VOXD_SEGMENT_ONSET_VOTES")));

        let misaligned = segmentation(&file::Segmentation::default(), |key| {
            (key == "VOXD_SEGMENT_SILENCE_MS").then(|| "601".into())
        });
        assert!(matches!(misaligned, Err(message) if message.contains("multiples of 20 ms")));
    }
}
