use std::{env, ffi::OsStr, process::ExitCode};

#[cfg(target_os = "linux")]
mod devices;

const USAGE: &str = "Usage: voxd [--help | --version | devices | config | capture]
       voxd <config|capture> [--device <id>] [--sample-rate <hz>] [--channels <count>]
                   [--sample-format <format>]

Press Ctrl+C to stop capture.
Use device IDs from `voxd devices`.
Sample formats: i8, i16, i24, i32, i64, u8, u16, u24, u32, u64, f32, f64,
                dsdu8, dsdu16, dsdu32.";

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let option = args.next();
    let Some(option) = option.as_deref() else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };

    if option == "config" || option == "capture" {
        #[cfg(target_os = "linux")]
        let result = if option == "capture" {
            devices::capture(args)
        } else {
            devices::show_config(args)
        };
        #[cfg(not(target_os = "linux"))]
        let result = Err("capture configuration requires Linux with ALSA".into());
        return report_result(result);
    }

    if option != "--help" && option != "--version" && option != "devices" {
        return unexpected_argument(option);
    }

    if let Some(arg) = args.next() {
        return unexpected_argument(&arg);
    }

    if option == "devices" {
        #[cfg(target_os = "linux")]
        let result = devices::list();
        #[cfg(not(target_os = "linux"))]
        let result = Err("device discovery requires Linux with ALSA".into());
        return report_result(result);
    } else if option == "--version" {
        println!("voxd {}", env!("CARGO_PKG_VERSION"));
    } else {
        println!("{USAGE}");
    }
    ExitCode::SUCCESS
}

fn report_result(result: Result<(), String>) -> ExitCode {
    if let Err(error) = result {
        eprintln!("voxd: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn unexpected_argument(arg: &OsStr) -> ExitCode {
    eprintln!("voxd: unexpected argument {arg:?}");
    eprintln!("{USAGE}");
    ExitCode::FAILURE
}
