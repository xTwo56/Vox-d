use std::{env, ffi::OsStr, process::ExitCode};

const USAGE: &str = "Usage: voxd [--help | --version]";

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let option = args.next();
    let show_version = match option.as_deref() {
        None => false,
        Some(arg) if arg == "--help" => false,
        Some(arg) if arg == "--version" => true,
        Some(arg) => return unexpected_argument(arg),
    };

    if let Some(arg) = args.next() {
        return unexpected_argument(&arg);
    }

    if show_version {
        println!("voxd {}", env!("CARGO_PKG_VERSION"));
    } else {
        println!("{USAGE}");
    }
    ExitCode::SUCCESS
}

fn unexpected_argument(arg: &OsStr) -> ExitCode {
    eprintln!("voxd: unexpected argument {arg:?}");
    eprintln!("{USAGE}");
    ExitCode::FAILURE
}
