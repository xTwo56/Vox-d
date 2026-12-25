use serde::Deserialize;
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

/// Optional inputs only. Effective defaults and validation belong to the
/// command resolver and the component types.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct File {
    pub capture: Capture,
    pub vad: Vad,
    pub segmentation: Segmentation,
    pub asr: Asr,
    pub worker: Worker,
    pub diagnostics: Diagnostics,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capture {
    pub device: Option<String>,
    pub sample_rate: Option<i64>,
    pub channels: Option<i64>,
    pub sample_format: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Vad {
    pub mode: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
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

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Asr {
    pub model: Option<PathBuf>,
    pub language: Option<String>,
    pub threads: Option<i64>,
    pub translate: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Worker {
    pub drain_ms: Option<i64>,
    pub stats: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Diagnostics {
    pub audio_levels: Option<bool>,
    pub vad_stats: Option<bool>,
    pub segment_stats: Option<bool>,
}

impl File {
    pub fn load(explicit: Option<&Path>) -> Result<Self, String> {
        if let Some(path) = explicit {
            return Self::read(path, false);
        }
        let dirs = xdg::BaseDirectories::with_prefix("voxd");
        match dirs.get_config_file("config.toml") {
            Some(path) => Self::read(&path, true),
            None => Ok(Self::default()),
        }
    }

    fn read(path: &Path, optional: bool) -> Result<Self, String> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if optional && err.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(err) => return Err(format!("read configuration {}: {err}", path.display())),
        };
        toml::from_str(&contents)
            .map_err(|err| format!("parse configuration {}: {err}", path.display()))
    }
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
    allow_resolved: bool,
) -> Result<(Vec<OsString>, bool), String> {
    let mut remaining = Vec::new();
    let mut resolved = false;
    while let Some(arg) = args.next() {
        if arg == "--config" {
            take_path(path, &mut args)?;
        } else if allow_resolved && arg == "--resolved" {
            if resolved {
                return Err("duplicate option --resolved".into());
            }
            resolved = true;
        } else {
            let takes_value = matches!(
                arg.to_str(),
                Some(
                    "--device"
                        | "--sample-rate"
                        | "--channels"
                        | "--sample-format"
                        | "--model"
                        | "--language"
                        | "--threads"
                )
            );
            remaining.push(arg);
            // Leave option/value pairs intact so existing parsers can report
            // a missing value when the following token is itself an option.
            if takes_value {
                remaining.extend(args.next());
            }
        }
    }
    Ok((remaining, resolved))
}
