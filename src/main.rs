use std::{env, ffi::OsStr, process::ExitCode};

#[cfg(target_os = "linux")]
mod devices;

const USAGE: &str = "Usage: voxd [--help | --version | devices]";

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let option = args.next();
    let Some(option) = option.as_deref() else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };

    if option != "--help" && option != "--version" && option != "devices" {
        return unexpected_argument(option);
    }

    if let Some(arg) = args.next() {
        return unexpected_argument(&arg);
    }

    if option == "devices" {
        return list_devices();
    } else if option == "--version" {
        println!("voxd {}", env!("CARGO_PKG_VERSION"));
    } else {
        println!("{USAGE}");
    }
    ExitCode::SUCCESS
}

fn list_devices() -> ExitCode {
    #[cfg(target_os = "linux")]
    let result = devices::list();
    #[cfg(not(target_os = "linux"))]
    let result: Result<(), String> = Err("device discovery requires Linux with ALSA".into());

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
