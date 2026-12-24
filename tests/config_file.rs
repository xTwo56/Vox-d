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
