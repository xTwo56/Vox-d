use std::{env, ffi::OsStr, process::ExitCode};

#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod devices;

const USAGE: &str =
    "Usage: voxd [--help | --version | devices | config | capture | listen | transcribe]
       voxd <config|capture> [--device <id>] [--sample-rate <hz>] [--channels <count>]
                   [--sample-format <format>]

       voxd listen [--device <id>] [--sample-rate <hz>] [--channels <count>]
                   [--sample-format <format>] [--model <ggml-file>]
                   [--language <auto|code>] [--threads <count>] [--translate]
       voxd transcribe [--model <ggml-file>] [--language <auto|code>]
                       [--threads <count>] [--translate] <audio.wav>
       Use --config <path> before or after an audio command to select a TOML file.
       VOXD_ASR_MODEL supplies the default model path.

Press Ctrl+C to stop capture and drain accepted transcripts.
Use device IDs from `voxd devices`.
Sample formats: i16, i24, i32, u8, f32 (Pulse source caps).";

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let option = args.next();
    #[cfg(target_os = "linux")]
    let mut option = option;
    #[cfg(target_os = "linux")]
    let mut config_path = None;
    #[cfg(target_os = "linux")]
    while option.as_deref() == Some(OsStr::new("--config")) {
        if let Err(err) = config::file::take_path(&mut config_path, &mut args) {
            return report_result(Err(err));
        }
        option = args.next();
    }
    let Some(option) = option.as_deref() else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };

    #[cfg(target_os = "linux")]
    if matches!(
        option.to_str(),
        Some("devices" | "config" | "capture" | "listen" | "transcribe")
    ) {
        let args = match config::file::command_args(args, &mut config_path) {
            Ok(args) => args,
            Err(err) => return report_result(Err(err)),
        };
        if option == "devices"
            && let Some(arg) = args.first()
        {
            return unexpected_argument(arg);
        }
        return report_result(run_audio_command(
            option,
            args.into_iter(),
            config_path.as_deref(),
        ));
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
        return report_result(Err("audio commands require Linux with GStreamer".into()));
    } else if option == "--version" {
        println!("voxd {}", env!("CARGO_PKG_VERSION"));
    } else {
        println!("{USAGE}");
    }
    ExitCode::SUCCESS
}

fn report_result(result: Result<(), String>) -> ExitCode {
    if let Err(error) = result {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "voxd: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn unexpected_argument(arg: &OsStr) -> ExitCode {
    eprintln!("voxd: unexpected argument {arg:?}");
    eprintln!("{USAGE}");
    ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn run_audio_command(
    command: &OsStr,
    args: impl Iterator<Item = std::ffi::OsString>,
    path: Option<&std::path::Path>,
) -> Result<(), String> {
    let file = config::file::File::load(path)?;
    let settings = if command == "listen" || command == "transcribe" {
        config::recognition(args, command == "listen", &file, |key| env::var_os(key))?
    } else {
        config::Config::audio(command, args, &file, |key| env::var_os(key))?
    };
    run(settings, &file)
}

#[cfg(target_os = "linux")]
fn run(config: config::Config, file: &config::file::File) -> Result<(), String> {
    use config::Config;
    use std::io::Write;
    use voxd::asr::Recognizer;

    let (input, asr) = match config {
        Config::Audio { command, watchdog } => return devices::run(command, watchdog),
        Config::Listen {
            source,
            asr,
            worker,
        } => {
            return devices::listen(source, asr, worker, || {
                config::Processing::resolve(file, |key| env::var_os(key))
            });
        }
        Config::Transcribe { input, asr } => (input, asr),
    };
    let engine = Recognizer::load_with_config(&asr.model, asr.decoding)?;
    let result = engine.transcribe_file(&input)?;
    writeln!(
        std::io::stderr(),
        "source_start={:?} source_end={:?} inference={:?} language={}",
        result.start,
        result.end,
        result.inference,
        result.language.unwrap_or("none")
    )
    .map_err(|e| e.to_string())?;
    if !result.is_empty() {
        writeln!(std::io::stdout(), "{}", result.text).map_err(|e| e.to_string())?;
    }
    Ok(())
}
