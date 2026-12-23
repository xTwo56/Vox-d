use std::{env, ffi::OsStr, process::ExitCode};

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
        return report_result(recognize(args, option == "listen"));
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
fn recognize(
    mut args: impl Iterator<Item = std::ffi::OsString>,
    listen: bool,
) -> Result<(), String> {
    use std::{io::Write, path::PathBuf};
    use voxd::asr::{Config, Recognizer};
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
        .or_else(|| env::var_os("VOXD_ASR_MODEL"))
        .filter(|p| !p.is_empty())
        .ok_or("provide --model or set VOXD_ASR_MODEL")?;
    let language = language
        .or_else(|| env::var_os("VOXD_ASR_LANGUAGE"))
        .unwrap_or_else(|| "auto".into());
    let threads = threads
        .or_else(|| env::var_os("VOXD_ASR_THREADS"))
        .map(|v| {
            v.to_str()
                .and_then(|s| s.parse().ok())
                .ok_or("ASR thread count must be an integer")
        })
        .transpose()?;
    if !translate {
        translate = match env::var_os("VOXD_ASR_TRANSLATE").as_deref() {
            None => false,
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            _ => return Err("VOXD_ASR_TRANSLATE must be 0 or 1".into()),
        };
    }
    let config = Config::new(
        language.to_str().ok_or("ASR language must be UTF-8")?,
        threads,
        translate,
    )?;
    let Some(input) = input else {
        return devices::listen(audio.into_iter(), path.into(), config);
    };
    let engine = Recognizer::load_with_config(path.as_ref(), config)?;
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
