use std::{env, ffi::OsStr, process::ExitCode};

#[cfg(target_os = "linux")]
mod devices;

const USAGE: &str = "Usage: voxd [--help | --version | devices | config | capture]
       voxd <config|capture> [--device <id>] [--sample-rate <hz>] [--channels <count>]
                   [--sample-format <format>]

       voxd transcribe [--model <ggml-file>] <audio.wav>
       VOXD_ASR_MODEL supplies the default model path.

Press Ctrl+C to stop capture.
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
    if option == "transcribe" {
        return report_result(transcribe(args));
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
        return devices::run(option, args);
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
fn transcribe(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<(), String> {
    use std::{io::Write, path::PathBuf};
    let mut model = None;
    let mut input = None;
    while let Some(arg) = args.next() {
        if arg == "--model" && model.is_none() {
            model = Some(args.next().ok_or("--model requires a path")?);
        } else if arg.as_encoded_bytes().starts_with(b"-") || input.is_some() {
            return Err(format!("unexpected transcribe argument {arg:?}"));
        } else {
            input = Some(PathBuf::from(arg));
        }
    }
    let input = input.ok_or("transcribe requires a local WAV file")?;
    let path = model
        .or_else(|| env::var_os("VOXD_ASR_MODEL"))
        .filter(|p| !p.is_empty())
        .ok_or("provide --model or set VOXD_ASR_MODEL")?;
    let engine = voxd::asr::Recognizer::load(path.as_ref())?;
    let result = engine.transcribe_file(&input)?;
    writeln!(
        std::io::stderr(),
        "source_start={:?} source_end={:?} inference={:?}",
        result.start,
        result.end,
        result.inference
    )
    .map_err(|e| e.to_string())?;
    writeln!(std::io::stdout(), "{}", result.text).map_err(|e| e.to_string())
}
