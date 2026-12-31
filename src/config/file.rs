use super::{InferenceWorker, Processing};
use crate::output::{Level, Output};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Optional inputs only. Effective defaults and validation belong to the
/// command resolver and the component types.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct File {
    #[serde(skip)]
    pub loaded_from: Option<PathBuf>,
    pub capture: Capture,
    pub vad: Vad,
    pub segmentation: Segmentation,
    pub asr: Asr,
    pub worker: Worker,
    pub diagnostics: Diagnostics,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capture {
    pub device: Option<String>,
    pub sample_rate: Option<i64>,
    pub channels: Option<i64>,
    pub sample_format: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Vad {
    pub mode: Option<i64>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Segmentation {
    pub pre_roll_ms: Option<i64>,
    pub onset_window_ms: Option<i64>,
    pub onset_votes: Option<i64>,
    pub max_ms: Option<i64>,
    pub silence_ms: Option<i64>,
    pub min_speech_ms: Option<i64>,
    pub padding_ms: Option<i64>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Asr {
    pub model: Option<PathBuf>,
    pub language: Option<String>,
    pub threads: Option<i64>,
    pub translate: Option<bool>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Worker {
    pub drain_ms: Option<i64>,
    pub stats: Option<bool>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Diagnostics {
    pub audio_levels: Option<bool>,
    pub vad_stats: Option<bool>,
    pub segment_stats: Option<bool>,
}

impl File {
    pub fn load(explicit: Option<&Path>, output: Output) -> Result<Self, String> {
        if let Some(path) = explicit {
            return Self::read(path, false, output);
        }
        match default_path() {
            Some(path) => Self::read(&path, true, output),
            None => Ok(Self::default()),
        }
    }

    fn read(path: &Path, optional: bool, output: Output) -> Result<Self, String> {
        output.diagnostic(
            Level::Debug,
            format_args!("Checking configuration {}", path.display()),
        );
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if optional && err.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(err) => {
                output.error_detail(&err);
                return Err(format!(
                    "read configuration {}: {err}\nHint: Check the path and read permissions.",
                    path.display()
                ));
            }
        };
        let mut settings: Self = toml::from_str(&contents)
            .map_err(|err| {
                output.error_detail(&err);
                format!("parse configuration {}: {}\nHint: Check the TOML against `voxd config --print-default`.", path.display(), err.message())
            })?;
        output.diagnostic(
            Level::Verbose,
            format_args!("Loaded configuration {}", path.display()),
        );
        settings.loaded_from = Some(path.to_path_buf());
        Ok(settings)
    }
}

fn default_path() -> Option<PathBuf> {
    xdg::BaseDirectories::with_prefix("voxd").get_config_file("config.toml")
}

pub(crate) fn default_toml() -> Result<String, String> {
    use voxd::{asr, segmentation::Config as Segment};

    let processing = Processing::default();
    let drain = InferenceWorker::default().drain;
    let decoding = asr::Config::default();
    let defaults = File {
        loaded_from: None,
        capture: Capture::default(),
        vad: Vad {
            mode: Some(processing.sensitivity as i64),
        },
        segmentation: Segmentation {
            pre_roll_ms: Some(Segment::DEFAULT_PRE_ROLL_MS as i64),
            onset_window_ms: Some(Segment::DEFAULT_ONSET_WINDOW_MS as i64),
            onset_votes: Some(Segment::DEFAULT_ONSET_VOTES as i64),
            max_ms: Some(Segment::DEFAULT_LIMIT_MS as i64),
            silence_ms: Some(Segment::DEFAULT_ENDPOINT_SILENCE_MS as i64),
            min_speech_ms: Some(Segment::DEFAULT_MINIMUM_SPEECH_MS as i64),
            padding_ms: Some(Segment::DEFAULT_TRAILING_PADDING_MS as i64),
        },
        asr: Asr {
            model: None,
            language: Some(decoding.language().into()),
            threads: decoding.thread_count().map(i64::from),
            translate: Some(decoding.translates()),
        },
        worker: Worker {
            drain_ms: Some(drain.timeout.as_millis() as i64),
            stats: Some(drain.stats),
        },
        diagnostics: Diagnostics {
            audio_levels: Some(processing.diagnostics.audio_levels),
            vad_stats: Some(processing.diagnostics.vad_stats),
            segment_stats: Some(processing.diagnostics.segment_stats),
        },
    };
    let body = toml::to_string_pretty(&defaults)
        .map_err(|err| format!("generate configuration: {err}"))?;
    Ok(format!(
        "# Vox-d default configuration\n\
         # Add model under [asr] for listen and transcribe, or supply --model or VOXD_ASR_MODEL.\n\
         # Capture constraints and ASR threads are optional.\n\n{body}"
    ))
}

pub(crate) fn init(explicit: Option<&Path>, output: Output) -> Result<PathBuf, String> {
    let path = explicit
        .map(Path::to_path_buf)
        .or_else(default_path)
        .ok_or("cannot locate the default configuration directory. Use --config <path>")?;
    let contents = default_toml()?;
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create configuration directory {}: {err}", parent.display()))?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|err| {
            output.error_detail(&err);
            if err.kind() == io::ErrorKind::AlreadyExists {
                format!(
                    "configuration already exists: {}\nHint: Choose another path with --config.",
                    path.display()
                )
            } else {
                format!("create configuration {}: {err}", path.display())
            }
        })?;
    file.write_all(contents.as_bytes())
        .map_err(|err| format!("write configuration {}: {err}", path.display()))?;
    Ok(path)
}

#[derive(Clone, Copy, Default)]
pub(crate) enum ConfigMode {
    #[default]
    Check,
    Resolved,
    Init,
    PrintDefault,
}

pub(crate) fn take_path(
    path: &mut Option<PathBuf>,
    args: &mut impl Iterator<Item = OsString>,
) -> Result<(), String> {
    if path.is_some() {
        return Err("duplicate option --config".into());
    }
    *path = Some(
        args.next()
            .filter(|arg| !arg.is_empty() && !arg.as_encoded_bytes().starts_with(b"--"))
            .ok_or("--config requires a path")?
            .into(),
    );
    Ok(())
}

pub(crate) fn command_args(
    mut args: impl Iterator<Item = OsString>,
    path: &mut Option<PathBuf>,
    allow_config_mode: bool,
) -> Result<(Vec<OsString>, ConfigMode), String> {
    let mut remaining = Vec::new();
    let mut mode = ConfigMode::Check;
    while let Some(arg) = args.next() {
        if arg == "--config" {
            take_path(path, &mut args)?;
        } else if allow_config_mode
            && matches!(
                arg.to_str(),
                Some("--resolved" | "--init" | "--print-default")
            )
        {
            if !matches!(mode, ConfigMode::Check) {
                return Err("specify only one of --resolved, --init or --print-default".into());
            }
            mode = match arg.to_str() {
                Some("--resolved") => ConfigMode::Resolved,
                Some("--init") => ConfigMode::Init,
                _ => ConfigMode::PrintDefault,
            };
        } else {
            let takes_value = crate::takes_value(&arg);
            remaining.push(arg);
            // Leave option/value pairs intact so existing parsers can report
            // a missing value when the following token is itself an option.
            if takes_value {
                remaining.extend(args.next());
            }
        }
    }
    Ok((remaining, mode))
}
