use std::{
    env,
    ffi::{OsStr, OsString},
    process::ExitCode,
};
mod help;
mod output;
#[cfg(target_os = "linux")]
mod presentation;
use output::{Level, Output};

#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod control;
#[cfg(target_os = "linux")]
mod devices;

fn general_help(output: Output) -> Result<(), String> {
    output.result(format_args!("{}\n\n{}\n", help::USAGE, help::GLOBAL))
}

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
        return general_help(output);
    };

    let args: Vec<_> = args.collect();
    if let Some(name) = option.to_str()
        && let Some((usage, section, more)) = help::command(name)
        && wants_help(&args)
    {
        return output.result(format_args!(
            "Usage: voxd {name}{}{usage}\n\n{section}{}{}\n\n{}\n",
            if usage.is_empty() { "" } else { " " },
            if more.is_empty() { "" } else { "\n\n" },
            more,
            help::GLOBAL
        ));
    }

    #[cfg(target_os = "linux")]
    if let Some(name @ ("subscribe" | "stats" | "status" | "pause" | "resume" | "stop")) =
        option.to_str()
    {
        if let Some(arg) = args.first() {
            return unexpected_argument(arg);
        }
        if config_path.is_some() {
            return unexpected_argument(OsStr::new("--config"));
        }
        return control::run(output, name);
    }
    let mut args = args.into_iter();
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
        if option != "--help" && option != "-h" && option != "--version" && option != "devices" {
            return unexpected_argument(option);
        }
        if let Some(arg) = args.next() {
            return unexpected_argument(&arg);
        }
    }
    if option == "devices" || option == "config" || option == "capture" {
        Err("audio commands require Linux with GStreamer".into())
    } else if option == "--version" {
        output.result(format_args!("voxd {}\n", env!("CARGO_PKG_VERSION")))?;
        if output.enabled(Level::Verbose) {
            output.result(format_args!(
                "  Target OS           {}\n  Target architecture {}\n  Debug assertions    {}\n",
                env::consts::OS,
                env::consts::ARCH,
                cfg!(debug_assertions)
            ))?;
        }
        Ok(())
    } else {
        general_help(output)
    }
}

fn wants_help(args: &[OsString]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            return true;
        }
        if takes_value(arg) {
            args.next();
        }
    }
    false
}

fn unexpected_argument(arg: &OsStr) -> Result<(), String> {
    Err(format!(
        "unexpected argument {arg:?}\nHint: Run `voxd --help` for usage."
    ))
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
                let path = file::init(path, output)?;
                output.result(format_args!(
                    "Created configuration at {}\n",
                    path.display()
                ))
            }
            _ => output.result(format_args!("{}", file::default_toml()?)),
        };
    }
    let file = config::file::File::load(path, output)?;
    if matches!(mode, ConfigMode::Resolved) {
        let report = config::inspect_resolved(args, &file, |key| env::var_os(key), output)?;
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
        } => {
            if mode == voxd::runtime::Mode::Daemon {
                // SAFETY: This is the CLI main thread before the signal
                // handler, ASR worker or any GStreamer code starts threads.
                // Disable native output before GStreamer reads its settings.
                unsafe {
                    env::set_var("GST_DEBUG", "0");
                    env::remove_var("GST_DEBUG_FILE");
                    env::remove_var("GST_TRACERS");
                }
                // A backend panic may carry arbitrary data. Worker joins still
                // report failure through the existing runtime error path.
                std::panic::set_hook(Box::new(move |_| {
                    output.error(format_args!("daemon thread panicked"));
                }));
            }
            return devices::continuous(mode, source, asr, worker, processing, output);
        }

        Config::Transcribe { input, asr } => (input, asr),
    };
    let engine = Recognizer::load_with_config(&asr.model, asr.decoding)?;
    let result = engine.transcribe_file(&input)?;
    if output.enabled(Level::Verbose) {
        let summary = presentation::summary(&input, &asr, &result, output.enabled(Level::Debug));
        output.try_diagnostic(Level::Verbose, format_args!("{summary}"))?;
    }
    if !result.is_empty() {
        output.result(format_args!("{}\n", result.text))?;
    }
    Ok(())
}
