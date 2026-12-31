use std::process::Command;

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_voxd"));
    command.env_clear().env(
        "XDG_CONFIG_HOME",
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/absent-xdg-config"
        ),
    );
    command
}

#[test]
fn help_matches_running_without_arguments() {
    let help = cli().arg("--help").output().expect("run voxd --help");
    let default = cli().output().expect("run voxd without arguments");

    assert!(help.status.success());
    assert!(default.status.success());
    let usage = String::from_utf8(help.stdout.clone()).expect("help is UTF-8");
    assert!(usage.starts_with("Usage: voxd [GLOBAL OPTIONS] <COMMAND>\n"));
    for section in ["Commands", "Global options", "voxd <command> --help"] {
        assert!(usage.contains(section));
    }
    assert_eq!(default.stdout, help.stdout);
    assert!(help.stderr.is_empty());
    assert!(default.stderr.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn config_rejects_invalid_options_before_querying_audio() {
    for (args, diagnostic) in [
        (["--device", "USB microphone"], "invalid Pulse device ID"),
        (["--device", "alsa:default"], "invalid Pulse device ID"),
        (["--device", "pulse:"], "invalid Pulse device ID"),
        (["--sample-format", "dsdu8"], "does not support"),
        (["--sample-format", "f64"], "does not support"),
        (["--sample-rate", "0"], "invalid sample rate"),
        (["--channels", "0"], "invalid channel count"),
        (["--sample-format", "pcm"], "unknown sample format"),
        (["--channels", "--device"], "requires a value"),
    ] {
        let output = cli()
            .arg("config")
            .args(args)
            .output()
            .expect("run voxd config with invalid arguments");
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn capture_reuses_configuration_validation() {
    let output = cli()
        .args(["capture", "--channels", "0"])
        .output()
        .expect("run voxd capture with invalid channels");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid channel count"));
}

#[test]
fn version_comes_from_cargo_metadata() {
    let output = cli().arg("--version").output().expect("run voxd --version");

    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        concat!("voxd ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn unknown_argument_fails_and_reports_the_argument() {
    let output = cli().arg("--unknown").output().expect("run voxd --unknown");

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--unknown"));
}

#[test]
fn devices_rejects_extra_arguments_before_querying_audio() {
    let output = cli()
        .args(["devices", "--unknown"])
        .output()
        .expect("run voxd devices --unknown");

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument \"--unknown\""));
}

#[cfg(target_os = "linux")]
#[test]
fn capture_rejects_invalid_vad_mode_before_connecting_to_audio() {
    let output = cli()
        .env("VOXD_VAD_MODE", "4")
        .arg("capture")
        .output()
        .expect("run voxd capture with invalid VAD mode");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("VOXD_VAD_MODE must be 0, 1, 2, or 3")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn transcribe_checks_arguments_and_model_before_inference() {
    for (args, error) in [
        (vec!["transcribe"], "WAV file"),
        (vec!["transcribe", "speech.wav"], "VOXD_ASR_MODEL"),
        (vec!["transcribe", "--model"], "requires a path"),
        (
            vec!["transcribe", "--model", "Cargo.toml", "speech.wav"],
            "checksum mismatch",
        ),
    ] {
        let output = cli()
            .env_remove("VOXD_ASR_MODEL")
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(error));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn asr_overrides_validate_before_native_loading() {
    for (key, value, diagnostic) in [
        ("VOXD_ASR_THREADS", "0", "thread count"),
        ("VOXD_ASR_THREADS", "abc", "integer"),
        ("VOXD_ASR_LANGUAGE", "invalid", "unsupported ASR language"),
        ("VOXD_ASR_TRANSLATE", "yes", "0 or 1"),
    ] {
        let mut cmd = cli();
        cmd.env_remove("VOXD_ASR_THREADS")
            .env_remove("VOXD_ASR_LANGUAGE")
            .env_remove("VOXD_ASR_TRANSLATE")
            .env("VOXD_ASR_MODEL", "Cargo.toml")
            .env(key, value)
            .args(["transcribe", "sample.wav"]);
        let failed = cmd.output().unwrap();
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).contains(diagnostic));
        let overridden = cmd
            .args(["--threads", "2", "--language", "en", "--translate"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&overridden.stderr).contains("checksum mismatch"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn listen_validates_audio_and_asr_before_opening_the_microphone() {
    for (args, expected) in [
        (vec![], "provide --model"),
        (
            vec!["--model", "Cargo.toml", "--channels", "0"],
            "invalid channel count",
        ),
        (
            vec!["--threads", "0", "--model", "Cargo.toml"],
            "thread count",
        ),
        (
            vec![
                "--device",
                "pulse:absent",
                "--language",
                "en",
                "--model",
                "Cargo.toml",
                "--translate",
            ],
            "checksum mismatch",
        ),
        (vec!["file.wav"], "unexpected listen argument"),
    ] {
        let output = cli()
            .env_remove("VOXD_ASR_MODEL")
            .env_remove("VOXD_ASR_LANGUAGE")
            .env_remove("VOXD_ASR_THREADS")
            .env_remove("VOXD_ASR_TRANSLATE")
            .arg("listen")
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!stderr.contains("ASR ready"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn listen_validates_capture_settings_before_model_startup() {
    let output = cli()
        .env("VOXD_VAD_MODE", "invalid")
        .args(["listen", "--model", "Cargo.toml"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("VOXD_VAD_MODE must be 0, 1, 2, or 3"),
        "{stderr}"
    );
    assert!(!stderr.contains("ASR startup"), "{stderr}");
}

#[test]
fn global_flags_apply_to_meta_commands_and_reject_conflicts() {
    for args in [vec!["-q", "--version"], vec!["--version", "--no-color"]] {
        let result = cli().args(args).output().unwrap();
        assert!(result.status.success());
        assert_eq!(
            result.stdout,
            concat!("voxd ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
        );
        assert!(result.stderr.is_empty());
    }
    for args in [
        vec!["-q", "listen", "-v"],
        vec!["--verbose", "config", "--quiet"],
        vec!["-vv", "--version", "--verbose"],
        vec!["--help", "-vvv"],
    ] {
        let result = cli().args(args).output().unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("--verbose"));
        assert!(!result.stderr.contains(&27));
    }
    let result = cli()
        .env("NO_COLOR", "1")
        .args(["--quiet", "--unknown"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("unexpected argument"));
    assert!(!result.stderr.contains(&27));
}

#[test]
fn command_help_and_verbose_version_are_plain_results() {
    for (command, option) in [
        ("devices", "Pulse IDs"),
        ("config", "--print-default"),
        ("capture", "--device"),
        ("listen", "--language"),
        ("daemon", "--model"),
        ("transcribe", "<AUDIO.wav>"),
    ] {
        let result = cli().args(["-q", command, "--help"]).output().unwrap();
        assert!(result.status.success());
        assert!(result.stderr.is_empty());
        let help = String::from_utf8(result.stdout).unwrap();
        assert!(help.starts_with(&format!("Usage: voxd {command}")));
        assert!(help.contains(option));
    }
    let version = cli().args(["--version", "-v"]).output().unwrap();
    assert!(version.status.success() && version.stderr.is_empty());
    let version = String::from_utf8(version.stdout).unwrap();
    assert!(version.starts_with(concat!("voxd ", env!("CARGO_PKG_VERSION"), "\n")));
    assert!(version.contains(std::env::consts::ARCH));
}

#[cfg(target_os = "linux")]
#[test]
fn command_output_contract_with_redirected_streams_at_each_verbosity() {
    for verbosity in [None, Some("-q"), Some("-v"), Some("-vv")] {
        for (args, succeeds, expected) in [
            (&["devices", "--help"][..], true, "Usage: voxd devices"),
            (&["devices", "--invalid"], false, "unexpected argument"),
            (&["config", "--resolved"], true, "Resolved configuration"),
            (
                &["capture", "--channels", "0"],
                false,
                "invalid channel count",
            ),
            (&["listen"], false, "provide --model"),
            (&["transcribe"], false, "WAV file"),
            (&["daemon"], false, "provide --model"),
        ] {
            let result = cli()
                .args(args)
                .args(verbosity)
                .arg("--no-color")
                .env("NO_COLOR", "1")
                .output()
                .unwrap();
            assert_eq!(
                result.status.code(),
                Some(if succeeds { 0 } else { 1 }),
                "{args:?}"
            );
            assert!(
                !result.stdout.contains(&27) && !result.stderr.contains(&27),
                "{args:?}"
            );
            assert!(!result.stderr.contains(&b'\r'), "{args:?}");
            let stream = if succeeds {
                &result.stdout
            } else {
                assert!(result.stdout.is_empty(), "{args:?}");
                &result.stderr
            };
            assert!(
                String::from_utf8_lossy(stream).contains(expected),
                "{args:?}: {result:?}"
            );
        }
    }
}
