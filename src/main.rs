use std::{
    env,
    ffi::{OsStr, OsString},
    process::ExitCode,
};
mod output;
use output::{Level, Output};

#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod daemon_lock;
#[cfg(target_os = "linux")]
mod devices;

const USAGE: &str =
    "Usage: voxd [--help | --version | devices | config | capture | listen | daemon | transcribe]
       voxd <config|capture> [--device <id>] [--sample-rate <hz>] [--channels <count>]
                   [--sample-format <format>]

       voxd daemon [listen options]
                   Run in the foreground and discard transcripts.
       voxd listen [--device <id>] [--sample-rate <hz>] [--channels <count>]
                   [--sample-format <format>] [--model <ggml-file>]
                   [--language <auto|code>] [--threads <count>] [--translate | --no-translate]
       voxd transcribe [--model <ggml-file>] [--language <auto|code>]
                       [--threads <count>] [--translate | --no-translate] <audio.wav>
       voxd config --resolved [capture options]
       voxd config [--init | --print-default] [--config <path>]
       Use --config <path> before or after an audio command to select a TOML file.
       VOXD_ASR_MODEL supplies the default model path.

Global options before or after a command:
  -v, --verbose   Show progress and timing. Repeat for debug details (-vv).
  -q, --quiet     Suppress optional diagnostics. Conflicts with --verbose.
      --no-color  Disable terminal colours (also NO_COLOR).

Press Ctrl+C to stop capture and drain accepted transcripts.
Use device IDs from `voxd devices`.
Sample formats: i16, i24, i32, u8, f32 (Pulse source caps).";

fn main() -> ExitCode {
    let (output, args) = Output::parse(env::args_os().skip(1));
    match args.and_then(|args| dispatch(output, args.into_iter())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            output.error(format_args!("{error}"));
            ExitCode::FAILURE
        }
    }
}

// Keep option/value pairs intact through both global parsing passes.
fn takes_value(arg: &OsStr) -> bool {
    matches!(
        arg.to_str(),
        Some(
            "--config"
                | "--device"
                | "--sample-rate"
                | "--channels"
                | "--sample-format"
                | "--model"
                | "--language"
                | "--threads"
        )
    )
}

fn dispatch(output: Output, mut args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let option = args.next();
    #[cfg(target_os = "linux")]
    let mut option = option;
    #[cfg(target_os = "linux")]
    let mut config_path = None;
    #[cfg(target_os = "linux")]
    while option.as_deref() == Some(OsStr::new("--config")) {
        config::file::take_path(&mut config_path, &mut args)?;
        option = args.next();
    }
    let Some(option) = option.as_deref() else {
        return output.result(format_args!("{USAGE}\n"));
    };

    #[cfg(target_os = "linux")]
    if matches!(
        option.to_str(),
        Some("devices" | "config" | "capture" | "listen" | "daemon" | "transcribe")
    ) {
        let (args, mode) = config::file::command_args(args, &mut config_path, option == "config")?;
        if option == "devices"
            && let Some(arg) = args.first()
        {
            return unexpected_argument(arg);
        }
        return run_audio_command(
            output,
            option,
            args.into_iter(),
            config_path.as_deref(),
            mode,
        );
    }
    if option != "config" && option != "capture" {
        if option != "--help" && option != "--version" && option != "devices" {
            return unexpected_argument(option);
        }
        if let Some(arg) = args.next() {
            return unexpected_argument(&arg);
        }
    }
    if option == "devices" || option == "config" || option == "capture" {
        Err("audio commands require Linux with GStreamer".into())
    } else if option == "--version" {
        output.result(format_args!("voxd {}\n", env!("CARGO_PKG_VERSION")))
    } else {
        output.result(format_args!("{USAGE}\n"))
    }
}

fn unexpected_argument(arg: &OsStr) -> Result<(), String> {
    Err(format!("unexpected argument {arg:?}\n{USAGE}"))
}

#[cfg(target_os = "linux")]
fn run_audio_command(
    output: Output,
    command: &OsStr,
    mut args: impl Iterator<Item = std::ffi::OsString>,
    path: Option<&std::path::Path>,
    mode: config::file::ConfigMode,
) -> Result<(), String> {
    use config::file::{self, ConfigMode};

    if matches!(mode, ConfigMode::Init | ConfigMode::PrintDefault) {
        if let Some(arg) = args.next() {
            return Err(format!(
                "unexpected argument {arg:?} for configuration generation"
            ));
        }
        return match mode {
            ConfigMode::Init => {
                let path = file::init(path)?;
                output.result(format_args!("Created configuration {}\n", path.display()))
            }
            _ => output.result(format_args!("{}", file::default_toml()?)),
        };
    }
    let file = config::file::File::load(path, output)?;
    if matches!(mode, ConfigMode::Resolved) {
        let report = config::inspect_resolved(args, &file, |key| env::var_os(key))?;
        return output.result(format_args!("{report}\n"));
    }
    use voxd::runtime::Mode;
    let lookup = |key: &str| env::var_os(key);
    let settings = match command.to_str() {
        Some("listen") => config::recognition(args, Some(Mode::Listen), &file, lookup)?,
        Some("daemon") => config::recognition(args, Some(Mode::Daemon), &file, lookup)?,
        Some("transcribe") => config::recognition(args, None, &file, lookup)?,
        _ => config::Config::audio(command, args, &file, lookup)?,
    };
    run(settings, output)
}

#[cfg(target_os = "linux")]
fn run(config: config::Config, output: Output) -> Result<(), String> {
    use config::Config;

    use voxd::asr::Recognizer;

    // Suppress unfiltered native logs, including in daemon debug mode.
    whisper_rs::install_logging_hooks();
    let (input, asr) = match config {
        Config::Audio { command, watchdog } => return devices::run(command, watchdog, output),
        Config::Continuous {
            mode,
            source,
            asr,
            worker,
            processing,
        } => return devices::continuous(mode, source, asr, worker, processing, output),
        Config::Transcribe { input, asr } => (input, asr),
    };
    let engine = Recognizer::load_with_config(&asr.model, asr.decoding)?;
    let result = engine.transcribe_file(&input)?;
    output.try_diagnostic(
        Level::Verbose,
        format_args!(
            "source_start={:?} source_end={:?} inference={:?} language={}",
            result.start,
            result.end,
            result.inference,
            result.language.unwrap_or("none")
        ),
    )?;
    if !result.is_empty() {
        output.result(format_args!("{}\n", result.text))?;
    }
    Ok(())
}
