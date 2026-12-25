#![cfg(target_os = "linux")]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "voxd-config-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create test directory: {err}"),
            }
        }
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_voxd"));
        cmd.env_clear().env("HOME", &self.0).current_dir(&self.0);
        cmd
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn failure(output: Output, expected: &[&str]) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    for value in expected {
        assert!(stderr.contains(value), "{stderr}");
    }
}

fn transcribe(cmd: &mut Command) -> Output {
    cmd.args(["transcribe", "speech.wav"]).output().unwrap()
}

#[test]
fn discovers_xdg_and_home_configuration() {
    let dir = TestDir::new();
    let xdg_home = dir.0.join("xdg");
    dir.write(
        ".config/voxd/config.toml",
        "[asr]\nmodel = 'home-model.bin'",
    );
    dir.write("xdg/voxd/config.toml", "[asr]\nmodel = 'xdg-model.bin'");

    failure(
        transcribe(dir.cli().env("XDG_CONFIG_HOME", &xdg_home)),
        &["open model", "xdg-model.bin"],
    );
    for xdg in [None, Some(""), Some("xdg")] {
        let mut cmd = dir.cli();
        if let Some(value) = xdg {
            cmd.env("XDG_CONFIG_HOME", value);
        }
        failure(transcribe(&mut cmd), &["open model", "home-model.bin"]);
    }
    failure(
        transcribe(dir.cli().env("XDG_CONFIG_HOME", dir.0.join("unset-config"))),
        &["provide --model"],
    );
}

#[test]
fn missing_default_is_optional_and_does_not_create_directories() {
    let dir = TestDir::new();
    failure(transcribe(&mut dir.cli()), &["provide --model"]);
    assert!(!dir.0.join(".config").exists());
}

#[test]
fn explicit_path_replaces_discovery_and_can_follow_other_flags() {
    let dir = TestDir::new();
    dir.write(".config/voxd/config.toml", "broken = [");
    let config = dir.write("chosen config.toml", "[asr]\nmodel = 'chosen.bin'");

    let run = |args: &[&str]| dir.cli().args(args).output().unwrap();
    let path = config.to_str().unwrap();
    for args in [
        vec!["--config", path, "transcribe", "speech.wav"],
        vec!["transcribe", "speech.wav", "--config", "chosen config.toml"],
    ] {
        failure(run(&args), &["open model", "chosen.bin"]);
    }
    failure(
        run(&[
            "transcribe",
            "--model",
            "cli.bin",
            "--config",
            path,
            "speech.wav",
        ]),
        &["open model", "cli.bin"],
    );
    failure(
        run(&[
            "--config",
            path,
            "transcribe",
            "--config",
            path,
            "speech.wav",
        ]),
        &["duplicate option --config"],
    );
    failure(
        run(&["transcribe", "--config"]),
        &["--config requires a path"],
    );
    failure(
        dir.cli()
            .env("XDG_CONFIG_HOME", dir.0.join("empty"))
            .args(["transcribe", "--model", "--config", path, "speech.wav"])
            .output()
            .unwrap(),
        &["--model requires a path"],
    );
}

#[test]
fn errors_identify_missing_files_syntax_unknown_keys_and_types() {
    let dir = TestDir::new();
    let run = |path: &Path| {
        dir.cli()
            .args(["transcribe", "speech.wav", "--config"])
            .arg(path)
            .output()
            .unwrap()
    };
    failure(
        run(&dir.0.join("missing.toml")),
        &["read configuration", "missing.toml"],
    );
    for (contents, expected) in [
        ("[asr", "unclosed table"),
        ("unexpected = true", "unknown field"),
        ("[asr]\nlangauge = 'en'", "unknown field"),
        ("[asr]\nthreads = 'four'", "invalid type"),
        ("[vad]\nmode = false", "invalid type"),
    ] {
        let path = dir.write("bad.toml", contents);
        failure(run(&path), &["parse configuration", "bad.toml", expected]);
    }
    dir.write(".config/voxd/config.toml", "[asr");
    failure(
        transcribe(&mut dir.cli()),
        &["parse configuration", "config.toml"],
    );
    assert!(dir.cli().arg("--help").output().unwrap().status.success());
    assert!(
        dir.cli()
            .arg("--version")
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn resolved_config_shows_effective_values_without_audio_or_a_model() {
    let dir = TestDir::new();
    dir.write(
        ".config/voxd/config.toml",
        r#"
        [capture]
        sample_rate = 48000
        channels = 0
        [vad]
        mode = 3
        [segmentation]
        padding_ms = 0
        [asr]
        model = "missing.bin"
        language = "fr"
        translate = true
        [worker]
        drain_ms = 800
        stats = true
        [diagnostics]
        audio_levels = true
        "#,
    );
    let output = dir
        .cli()
        .env("VOXD_VAD_MODE", "0")
        .env("VOXD_ASR_DRAIN_MS", "0")
        .env("VOXD_ASR_STATS", "0")
        .env("VOXD_ASR_TRANSLATE", "0")
        .env("VOXD_AUDIO_LEVELS", "0")
        .args([
            "config",
            "--channels",
            "2",
            "--sample-rate",
            "2147483648",
            "--resolved",
            "--sample-rate",
            "44100",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    let report = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "Resolved configuration",
        "device=default sample_rate=44100 channels=2 sample_format=auto",
        "vad: mode=Quality",
        "padding_ms=0",
        "model=\"missing.bin\" language=fr threads=native default translate=false",
        "worker: drain_ms=0 stats=false",
        "diagnostics: audio_levels=false",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    failure(
        dir.cli().args(["config", "--resolved"]).output().unwrap(),
        &["[capture].channels", "invalid channel count"],
    );
}

#[test]
fn rejects_invalid_effective_values_and_cross_field_constraints() {
    let dir = TestDir::new();
    for (contents, args, diagnostic) in [
        (
            "[capture]\nsample_rate = 2147483648",
            &["config"][..],
            "[capture].sample_rate: invalid sample rate",
        ),
        (
            "[segmentation]\nonset_window_ms = 40",
            &["capture"][..],
            "onset_votes must be between one and the onset_window_ms frame count",
        ),
        (
            "[segmentation]\nmax_ms = 300020",
            &["capture"][..],
            "max_ms) must be at most 300 s",
        ),
        (
            "[segmentation]\npadding_ms = 700",
            &["config", "--resolved"][..],
            "padding_ms) must fit endpoint silence (silence_ms)",
        ),
        (
            "[asr]\nmodel = 'missing.bin'\nthreads = 0",
            &["transcribe", "speech.wav"][..],
            "[asr].threads: ASR thread count",
        ),
        (
            "[asr]\nmodel = 'missing.bin'\n[worker]\ndrain_ms = -1",
            &["listen"][..],
            "[worker].drain_ms must be a non-negative",
        ),
    ] {
        dir.write(".config/voxd/config.toml", contents);
        failure(dir.cli().args(args).output().unwrap(), &[diagnostic]);
    }
}

#[test]
fn command_scopes_and_override_failures_are_preserved() {
    let dir = TestDir::new();
    dir.write(
        ".config/voxd/config.toml",
        "[asr]\nmodel = 'missing.bin'\n[worker]\ndrain_ms = -1\n[capture]\nchannels = -1",
    );
    failure(transcribe(&mut dir.cli()), &["open model", "missing.bin"]);
    failure(
        dir.cli().arg("listen").output().unwrap(),
        &["[capture].channels"],
    );
    failure(
        transcribe(dir.cli().env("VOXD_ASR_THREADS", "0")),
        &["VOXD_ASR_THREADS: ASR thread count"],
    );
    failure(
        dir.cli()
            .env("VOXD_SEGMENT_STATS", "yes")
            .arg("capture")
            .args(["--channels", "1"])
            .output()
            .unwrap(),
        &["VOXD_SEGMENT_STATS must be 0 or 1"],
    );
}

#[test]
fn print_default_ignores_overrides_and_existing_configuration() {
    let dir = TestDir::new();
    let file = dir.write(".config/voxd/config.toml", "[broken");
    let output = dir
        .cli()
        .env("VOXD_ASR_MODEL", "machine-specific-model.bin")
        .env("VOXD_VAD_MODE", "invalid")
        .env("VOXD_ASR_TRANSLATE", "1")
        .args(["config", "--print-default"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    let explicit = dir
        .cli()
        .args(["config", "--print-default", "--config", "missing.toml"])
        .output()
        .unwrap();
    assert!(explicit.status.success(), "{:?}", explicit.stderr);
    assert_eq!(explicit.stdout, output.stdout);
    assert!(!dir.0.join("missing.toml").exists());
    let contents = String::from_utf8(output.stdout).unwrap();
    let parsed: toml::Table = toml::from_str(&contents).unwrap();
    let asr = parsed["asr"].as_table().unwrap();
    assert!(!asr.contains_key("model"));
    assert!(!asr.contains_key("threads"));
    assert_eq!(asr["translate"].as_bool(), Some(false));
    assert!(parsed["capture"].as_table().unwrap().is_empty());
    assert_eq!(fs::read_to_string(file).unwrap(), "[broken");

    let generated = dir.write("generated.toml", &contents);
    let output = dir
        .cli()
        .args(["config", "--resolved", "--config"])
        .arg(generated)
        .output()
        .unwrap();
    let empty = dir.write("empty.toml", "");
    let defaults = dir
        .cli()
        .args(["config", "--resolved", "--config"])
        .arg(empty)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(defaults.status.success(), "{:?}", defaults.stderr);
    assert_eq!(output.stdout, defaults.stdout);
}

#[test]
fn init_creates_default_and_custom_files_with_identical_contents() {
    let dir = TestDir::new();
    let printed = dir
        .cli()
        .args(["config", "--print-default"])
        .output()
        .unwrap();
    assert!(printed.status.success(), "{:?}", printed.stderr);
    assert!(!dir.0.join(".config").exists());

    for (args, dest) in [
        (vec!["config", "--init"], ".config/voxd/config.toml"),
        (
            vec!["--config", "nested/settings.toml", "config", "--init"],
            "nested/settings.toml",
        ),
        (
            vec!["config", "--init", "--config", "local.toml"],
            "local.toml",
        ),
    ] {
        let created = dir.cli().args(args).output().unwrap();
        assert!(created.status.success(), "{:?}", created.stderr);
        assert_eq!(fs::read(dir.0.join(dest)).unwrap(), printed.stdout);
    }
    let xdg = dir.0.join("xdg");
    let created = dir
        .cli()
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["config", "--init"])
        .output()
        .unwrap();
    assert!(created.status.success(), "{:?}", created.stderr);
    assert_eq!(
        fs::read(xdg.join("voxd/config.toml")).unwrap(),
        printed.stdout
    );
}

#[test]
fn init_refuses_existing_entries_and_reports_parent_errors() {
    let dir = TestDir::new();
    let existing = dir.write(".config/voxd/config.toml", "keep this even if broken [");
    failure(
        dir.cli().args(["config", "--init"]).output().unwrap(),
        &["already exists", "config.toml"],
    );
    assert_eq!(
        fs::read_to_string(existing).unwrap(),
        "keep this even if broken ["
    );

    let blocked = dir.write("blocked", "regular file");
    let attempt = |path: &Path| {
        dir.cli()
            .args(["config", "--init", "--config"])
            .arg(path)
            .output()
            .unwrap()
    };
    failure(
        attempt(&blocked.join("settings.toml")),
        &["create configuration directory", "blocked"],
    );

    let link = dir.0.join("link.toml");
    let target = dir.0.join("absent.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    failure(attempt(&link), &["already exists", "link.toml"]);
    assert_eq!(fs::read_link(link).unwrap(), target);
    assert!(!target.exists());
}

#[test]
fn generation_rejects_conflicting_flags_without_writing() {
    let dir = TestDir::new();
    failure(
        dir.cli()
            .args(["config", "--init", "--resolved"])
            .output()
            .unwrap(),
        &["specify only one of"],
    );
    failure(
        dir.cli()
            .args(["config", "--init", "--channels", "2"])
            .output()
            .unwrap(),
        &["unexpected argument", "--channels"],
    );
    assert!(!dir.0.join(".config").exists());
}
