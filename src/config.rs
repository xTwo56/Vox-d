pub(super) mod file;

use std::{
    ffi::{OsStr, OsString},
    num::{NonZeroU16, NonZeroU32},
    path::PathBuf,
    time::Duration,
};
use voxd::{
    asr::{
        self,
        worker::{Capacity, Drain},
    },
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
    Listen {
        source: Source,
        asr: Asr,
        worker: InferenceWorker,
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

impl Processing {
    // Listen resolves these settings at capture startup, after the worker
    // reports readiness. Standalone capture resolves them before audio I/O.
    pub(super) fn resolve(
        file: &file::File,
        mut lookup: impl FnMut(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        let sensitivity = match lookup("VOXD_VAD_MODE") {
            None => file
                .vad
                .mode
                .map(Sensitivity::try_from)
                .transpose()
                .map_err(|err| format!("[vad].mode: {err}"))?
                .unwrap_or_default(),
            Some(mode) => mode
                .to_str()
                .and_then(|mode| mode.parse::<u8>().ok())
                .and_then(|mode| Sensitivity::try_from(mode).ok())
                .ok_or("VOXD_VAD_MODE must be 0, 1, 2, or 3")?,
        };
        let segmentation = segmentation(&file.segmentation, &mut lookup)?;
        let mut enabled = |key, fallback: Option<bool>| {
            lookup(key).map_or(fallback.unwrap_or_default(), |value| value == "1")
        };
        Ok(Self {
            sensitivity,
            segmentation,
            diagnostics: Diagnostics {
                audio_levels: enabled("VOXD_AUDIO_LEVELS", file.diagnostics.audio_levels),
                vad_stats: enabled("VOXD_VAD_STATS", file.diagnostics.vad_stats),
                segment_stats: enabled("VOXD_SEGMENT_STATS", file.diagnostics.segment_stats),
                interval: Duration::from_secs(1),
            },
            eos_timeout: Duration::from_secs(1),
            audio_timeout: Duration::from_secs(5),
        })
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

fn worker(
    file: &file::Worker,
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Result<InferenceWorker, String> {
    let mut worker = InferenceWorker::default();
    let drain = &mut worker.drain;
    let ms = if let Some(value) = lookup("VOXD_ASR_DRAIN_MS") {
        Some(
            value
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or("VOXD_ASR_DRAIN_MS must be a non-negative 32-bit millisecond count")?,
        )
    } else {
        file.drain_ms
    };
    if let Some(ms) = ms {
        drain.timeout = Duration::from_millis(ms.into());
    }
    drain.stats = match lookup("VOXD_ASR_STATS").as_deref().map(OsStr::to_str) {
        None => file.stats.unwrap_or(drain.stats),
        Some(Some("1")) => true,
        Some(Some("0")) => false,
        _ => return Err("VOXD_ASR_STATS must be 0 or 1".into()),
    };
    Ok(worker)
}

fn segmentation(
    file: &file::Segmentation,
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Result<segmentation::Config, String> {
    use segmentation::Config;

    let mut setting = |key, fallback: Option<u64>, default| match lookup(key) {
        None => Ok(fallback.unwrap_or(default)),
        Some(value) => value
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| format!("{key} must be a non-negative whole number")),
    };
    let pre_roll = Duration::from_millis(setting(
        "VOXD_SEGMENT_PRE_ROLL_MS",
        file.pre_roll_ms,
        Config::DEFAULT_PRE_ROLL_MS,
    )?);
    let window = Duration::from_millis(setting(
        "VOXD_SEGMENT_ONSET_WINDOW_MS",
        file.onset_window_ms,
        Config::DEFAULT_ONSET_WINDOW_MS,
    )?);
    let votes = usize::try_from(setting(
        "VOXD_SEGMENT_ONSET_VOTES",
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
            file.max_ms,
            Config::DEFAULT_LIMIT_MS,
        )?),
        Duration::from_millis(setting(
            "VOXD_SEGMENT_SILENCE_MS",
            file.silence_ms,
            Config::DEFAULT_ENDPOINT_SILENCE_MS,
        )?),
        Duration::from_millis(setting(
            "VOXD_SEGMENT_MIN_SPEECH_MS",
            file.min_speech_ms,
            Config::DEFAULT_MINIMUM_SPEECH_MS,
        )?),
        Duration::from_millis(setting(
            "VOXD_SEGMENT_PADDING_MS",
            file.padding_ms,
            Config::DEFAULT_TRAILING_PADDING_MS,
        )?),
    )
    .map_err(|err| {
        format!("invalid VOXD_SEGMENT_* configuration or [segmentation] settings: {err}")
    })
}

#[derive(Default)]
pub(super) struct Overrides {
    sample_rate: Option<NonZeroU32>,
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
        self.overrides.channels = self.overrides.channels.or(file.channels);
        self.overrides.sample_rate = self.overrides.sample_rate.or(file.sample_rate);
        Ok(self)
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

pub(super) fn recognition(
    mut args: impl Iterator<Item = OsString>,
    listen: bool,
    file: &file::File,
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Result<Config, String> {
    let mut model = None;
    let mut language = None;
    let mut threads = None;
    let mut translate = false;
    let mut input = None;
    let mut audio = Vec::new();
    while let Some(arg) = args.next() {
        let slot = match arg.to_str() {
            Some("--model") => &mut model,
            Some("--language") => &mut language,
            Some("--threads") => &mut threads,
            Some("--translate") if !translate => {
                translate = true;
                continue;
            }
            Some("--device" | "--channels" | "--sample-rate" | "--sample-format") if listen => {
                let value = args
                    .next()
                    .filter(|v| !v.as_encoded_bytes().starts_with(b"--"))
                    .ok_or_else(|| format!("{arg:?} requires a value"))?;
                audio.extend([arg, value]);
                continue;
            }
            _ if listen => return Err(format!("unexpected listen argument {arg:?}")),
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
    if !listen && input.is_none() {
        return Err("transcribe requires a local WAV file".into());
    }
    let path = model
        .or_else(|| lookup("VOXD_ASR_MODEL"))
        .map(PathBuf::from)
        .or_else(|| file.asr.model.clone())
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or("provide --model or set VOXD_ASR_MODEL or [asr].model")?;
    let language = language.or_else(|| lookup("VOXD_ASR_LANGUAGE"));
    let threads = threads
        .or_else(|| lookup("VOXD_ASR_THREADS"))
        .map(|v| {
            v.to_str()
                .and_then(|s| s.parse().ok())
                .ok_or("ASR thread count must be an integer")
        })
        .transpose()?
        .or(file.asr.threads);
    let translate = if translate {
        Some(true)
    } else {
        match lookup("VOXD_ASR_TRANSLATE").as_deref() {
            None => file.asr.translate,
            Some(value) if value == "0" => Some(false),
            Some(value) if value == "1" => Some(true),
            _ => return Err("VOXD_ASR_TRANSLATE must be 0 or 1".into()),
        }
    };
    let language = language
        .as_deref()
        .map(|value| value.to_str().ok_or("ASR language must be UTF-8"))
        .transpose()?
        .or(file.asr.language.as_deref());
    let asr = Asr {
        model: path,
        decoding: asr::Config::with_overrides(language, threads, translate)?,
    };
    if let Some(input) = input {
        Ok(Config::Transcribe { input, asr })
    } else {
        let source = Source::parse(audio.into_iter())?.with_file(&file.capture)?;
        let worker = worker(&file.worker, lookup)?;
        Ok(Config::Listen {
            source,
            asr,
            worker,
        })
    }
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
                "VOXD_SEGMENT_STATS" => Some("yes".into()),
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
            false,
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

        let Config::Listen {
            source,
            asr,
            worker,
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
            true,
            &file::File::default(),
            |key| match key {
                "VOXD_ASR_DRAIN_MS" => Some("125".into()),
                "VOXD_ASR_STATS" => Some("1".into()),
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
            source.overrides.sample_rate.map(NonZeroU32::get),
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

        let Config::Listen {
            source,
            asr,
            worker,
        } = recognition(args(&["--threads", "4"]), true, &file, |key| match key {
            "VOXD_ASR_MODEL" => Some("env.bin".into()),
            "VOXD_ASR_THREADS" => panic!("CLI threads must override environment"),
            "VOXD_ASR_DRAIN_MS" => Some("250".into()),
            _ => None,
        })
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
        assert!(recognition(args(&["speech.wav"]), false, &file, |_| None).is_ok());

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
