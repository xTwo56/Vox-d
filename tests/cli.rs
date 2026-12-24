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
    let usage = String::from_utf8(help.stdout.clone()).expect("help is UTF-8");
    assert!(usage.starts_with(
        "Usage: voxd [--help | --version | devices | config | capture | listen | transcribe]\n"
    ));
    for option in ["--device", "--sample-rate", "--channels", "--sample-format"] {
        assert!(usage.contains(option));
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
        let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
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
    let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
        .args(["capture", "--channels", "0"])
        .output()
        .expect("run voxd capture with invalid channels");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid channel count"));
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

#[cfg(target_os = "linux")]
#[test]
fn capture_rejects_invalid_vad_mode_before_connecting_to_audio() {
    let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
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
        let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_voxd"));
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
        let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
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
fn listen_keeps_model_startup_before_capture_settings_validation() {
    let output = Command::new(env!("CARGO_BIN_EXE_voxd"))
        .env_clear()
        .env("VOXD_VAD_MODE", "invalid")
        .args(["listen", "--model", "Cargo.toml"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ASR startup failed"), "{stderr}");
    assert!(stderr.contains("checksum mismatch"), "{stderr}");
}
