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
       VOXD_ASR_MODEL supplies the default model path.

Press Ctrl+C to stop capture and drain accepted transcripts.
Use device IDs from `voxd devices`.
Sample formats: i16, i24, i32, u8, f32 (Pulse source caps).";

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let option = args.next();
    let Some(option) = option.as_deref() else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };

    #[cfg(target_os = "linux")]
    if option == "transcribe" || option == "listen" {
        return report_result(
            config::recognition(args, option == "listen", |key| env::var_os(key)).and_then(run),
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
        #[cfg(target_os = "linux")]
        return report_result(
            config::Config::audio(option, args, |key| env::var_os(key)).and_then(run),
        );
        #[cfg(not(target_os = "linux"))]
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
fn run(config: config::Config) -> Result<(), String> {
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
                config::Processing::resolve(|key| env::var_os(key))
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
