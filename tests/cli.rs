use std::process::Command;

#[test]
fn help_matches_running_without_arguments() {
    let help = Command::new(env!("CARGO_BIN_EXE_voxd"))
        .arg("--help")
        .output()
        .expect("run voxd --help");
    let default = Command::new(env!("CARGO_BIN_EXE_voxd"))
        .output()
        .expect("run voxd without arguments");

    assert!(help.status.success());
    assert!(default.status.success());
    assert_eq!(help.stdout, b"Usage: voxd [--help | --version | devices]\n");
    assert_eq!(default.stdout, help.stdout);
    assert!(help.stderr.is_empty());
    assert!(default.stderr.is_empty());
}

#[test]
fn version_comes_from_cargo_metadata() {
    let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
        .arg("--version")
        .output()
        .expect("run voxd --version");

    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        concat!("voxd ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn unknown_argument_fails_and_reports_the_argument() {
    let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
        .arg("--unknown")
        .output()
        .expect("run voxd --unknown");

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--unknown"));
}

#[test]
fn devices_rejects_extra_arguments_before_querying_audio() {
    let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
        .args(["devices", "--unknown"])
        .output()
        .expect("run voxd devices --unknown");

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument \"--unknown\""));
}
