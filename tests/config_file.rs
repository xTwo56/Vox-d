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
            use std::os::unix::fs::DirBuilderExt;
            match fs::DirBuilder::new().mode(0o700).create(&path) {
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
            "-v",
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
    let report = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "Resolved configuration",
        "Device           system default",
        "Sample rate      44100 Hz",
        "Channels         2",
        "VAD mode          Quality",
        "Trailing padding  0 ms",
        "ASR model        \"missing.bin\"",
        "ASR language     fr",
        "Threads           native default",
        "Translate         false",
        "Drain timeout     0ns",
        "Audio levels      false",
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

fn daemon(dir: &TestDir, model: impl AsRef<Path>) -> Command {
    let mut cmd = dir.cli();
    cmd.env("XDG_RUNTIME_DIR", &dir.0)
        .args(["daemon", "--model"])
        .arg(model.as_ref());
    cmd
}

#[test]
fn daemon_validates_before_startup_and_reports_model_failure_without_capture() {
    let dir = TestDir::new();
    let invalid = dir
        .cli()
        .args(["daemon", "--model", "Cargo.toml", "--channels", "0"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        stderr.contains("invalid channel count") && !stderr.contains("state="),
        "{stderr}"
    );

    for flags in [&[][..], &["-q"], &["-v"], &["-vv", "--no-color"]] {
        let failure = daemon(&dir, manifest_path())
            .env("GST_DEBUG", "9")
            .env("VOXD_ASR_STATS", "1")
            .args(flags)
            .args(["--language", "en", "--device", "pulse:absent"])
            .output()
            .unwrap();
        assert_eq!(failure.status.code(), Some(1));
        assert!(failure.stdout.is_empty());
        assert!(!failure.stderr.contains(&27));
        let stderr = String::from_utf8_lossy(&failure.stderr);
        assert!(stderr.contains("checksum mismatch"), "{stderr}");
        assert!(
            !stderr.contains("whisper_") && !stderr.contains("ggml_"),
            "{stderr}"
        );
        assert_eq!(stderr.contains("elapsed_ms="), flags.contains(&"-vv"));
        let states = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("state="))
            .collect::<Vec<_>>();
        if flags.contains(&"-q") {
            assert!(states.is_empty());
            assert_eq!(stderr.lines().count(), 1);
        } else {
            assert_eq!(states, ["Starting", "Stopping", "Failed"]);
        }
    }
}

fn manifest_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")
}

#[test]
fn daemon_lock_blocks_other_processes_and_recovers_after_sigkill() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::fs::MetadataExt,
        process::{Child, Stdio},
        sync::mpsc,
        time::Duration,
    };
    struct Holder(Child);
    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = TestDir::new();
    let fifo = dir.0.join("startup.fifo");
    // Stall model open after claiming the lock, without a model or microphone.
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR).unwrap();
    let mut holder = Holder(
        daemon(&dir, &fifo)
            .arg("-v")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = holder.0.stderr.take().unwrap();
    let (ready, started) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stderr).read_line(&mut line).unwrap();
        let _ = ready.send(line);
    });
    assert_eq!(
        started.recv_timeout(Duration::from_secs(5)).unwrap(),
        "state=Starting\n"
    );

    let control = |args: &[&str]| {
        dir.cli()
            .env("XDG_RUNTIME_DIR", &dir.0)
            .args(args)
            .output()
            .unwrap()
    };
    let status = control(&["status", "-vv"]);
    assert!(status.status.success());
    let stdout = String::from_utf8(status.stdout).unwrap();
    assert!(stdout.contains("Starting") && stdout.contains("inactive"));
    assert!(String::from_utf8_lossy(&status.stderr).contains("method=status"));
    failure(control(&["pause"]), &["starting or stopping"]);
    let socket = dir.0.join("voxd/voxd.sock");
    {
        use voxd::ipc::{
            framing::{read_message, write_message},
            protocol::{Method, Outcome, Request, Response, ResultValue, VERSION},
        };
        let mut peer = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write_message(
            &mut peer,
            &Request {
                version: VERSION,
                id: 11,
                method: Method::Ping,
            },
        )
        .unwrap();
        assert_eq!(
            read_message::<Response>(&mut peer).unwrap(),
            Response {
                version: VERSION,
                id: Some(11),
                outcome: Outcome::Ok {
                    result: ResultValue::Pong
                },
            }
        );
    }
    let path = dir.0.join("voxd/daemon.lock");
    let before = fs::metadata(&path).unwrap();
    assert_eq!(before.mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    let mut contender = daemon(&dir, manifest_path());
    let (finished, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = finished.send(contender.output().unwrap());
    });
    failure(
        result
            .recv_timeout(Duration::from_secs(5))
            .expect("lock attempt must not wait"),
        &["already running", "daemon.lock"],
    );

    // Other commands still run while the daemon owns the lock.
    failure(
        dir.cli()
            .args(["listen", "--model"])
            .arg(manifest_path())
            .output()
            .unwrap(),
        &["checksum mismatch"],
    );

    // Wait for the CLI's subscription acknowledgement before killing its peer.
    let mut subscriber = Holder(
        dir.cli()
            .env("XDG_RUNTIME_DIR", &dir.0)
            .args(["subscribe", "-v"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = subscriber.0.stderr.take().unwrap();
    let (events, lines) = mpsc::sync_channel(4);
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if events.send(line).is_err() {
                break;
            }
        }
    });
    assert_eq!(
        lines.recv_timeout(Duration::from_secs(5)).unwrap(),
        "Connected to voxd.sock"
    );
    assert_eq!(
        lines.recv_timeout(Duration::from_secs(5)).unwrap(),
        "Subscribed to live transcripts"
    );

    // The native model open is still blocked, so shutdown can be requested again.
    for _ in 0..2 {
        let output = control(&["stop"]);
        assert!(output.status.success());
        assert_eq!(output.stdout, b"Shutdown requested\n");
        assert!(output.stderr.is_empty());
    }
    holder.0.kill().unwrap();
    assert!(!holder.0.wait().unwrap().success());
    assert!(socket.exists());
    assert!(matches!(
        lines.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(subscriber.0.wait().unwrap().success());
    assert_eq!(
        BufReader::new(subscriber.0.stdout.take().unwrap())
            .lines()
            .count(),
        0
    );
    failure(control(&["status"]), &["Daemon unavailable"]);
    // The first restart fails at model validation and releases normally.
    for _ in 0..2 {
        failure(
            daemon(&dir, manifest_path()).output().unwrap(),
            &["checksum mismatch"],
        );
        assert!(!socket.exists());
        assert_eq!(fs::metadata(&path).unwrap().ino(), before.ino());
    }
}

#[test]
fn daemon_rejects_missing_insecure_and_unsafe_runtime_paths() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = TestDir::new();
    let run = |path: &Path| {
        daemon(&dir, manifest_path())
            .env("XDG_RUNTIME_DIR", path)
            .output()
            .unwrap()
    };
    failure(
        daemon(&dir, manifest_path())
            .env_remove("XDG_RUNTIME_DIR")
            .output()
            .unwrap(),
        &["XDG_RUNTIME_DIR must be set"],
    );
    failure(run(Path::new("relative")), &["absolute path"]);
    failure(run(&dir.0.join("missing")), &["open XDG_RUNTIME_DIR"]);
    let insecure = dir.0.join("insecure");
    fs::create_dir(&insecure).unwrap();
    fs::set_permissions(&insecure, fs::Permissions::from_mode(0o755)).unwrap();
    failure(run(&insecure), &["permissions 0700"]);

    let alias = dir.0.join("alias");
    symlink(&dir.0, &alias).unwrap();
    failure(run(&alias), &["open XDG_RUNTIME_DIR"]);

    let app = dir.0.join("voxd");
    symlink(&dir.0, &app).unwrap();
    failure(run(&dir.0), &["open daemon directory"]);
    fs::remove_file(&app).unwrap();
    fs::create_dir(&app).unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = app.join("daemon.lock");
    let target = dir.write("untouched", "keep");
    symlink(&target, &lock).unwrap();
    failure(run(&dir.0), &["open daemon lock"]);
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    fs::remove_file(&lock).unwrap();
    fs::hard_link(&target, &lock).unwrap();
    failure(run(&dir.0), &["invalid file type or link count"]);
    fs::remove_file(lock).unwrap();
    let lock = dir.write("voxd/daemon.lock", "");
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
    failure(run(&dir.0), &["permissions 0600"]);
}

#[test]
fn verbosity_keeps_resolved_output_plain_and_separate() {
    let dir = TestDir::new();
    dir.write(
        "settings.toml",
        "[diagnostics]\nvad_stats = true\n[worker]\nstats = true\n",
    );
    let run = |before: &[&str], after: &[&str]| {
        let result = dir
            .cli()
            .args(before)
            .args(["--config", "settings.toml", "config", "--resolved"])
            .args(after)
            .env("VOXD_AUDIO_LEVELS", "1")
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(!result.stdout.contains(&27) && !result.stderr.contains(&27));
        result
    };
    let normal = run(&[], &[]);
    assert!(normal.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&normal.stdout).contains("Diagnostics"));
    for (before, after, expected) in [
        (&["-q"][..], &[][..], ""),
        (&[][..], &["--quiet", "--no-color"], ""),
        (&["--verbose"], &[], "Loaded configuration settings.toml\n"),
        (&[], &["-v"], "Loaded configuration settings.toml\n"),
        (
            &["-v"],
            &["--verbose"],
            "Checking configuration settings.toml\nLoaded configuration settings.toml\n",
        ),
        (
            &[],
            &["-vv"],
            "Checking configuration settings.toml\nLoaded configuration settings.toml\n",
        ),
    ] {
        let result = run(before, after);
        if expected.is_empty() {
            assert_eq!(result.stdout, normal.stdout);
        } else {
            let report = String::from_utf8(result.stdout).unwrap();
            assert!(report.contains("Audio levels      true"));
            assert!(report.contains("VAD statistics    true"));
            assert_eq!(
                report.contains("Configuration sources"),
                expected.starts_with("Checking")
            );
            if expected.starts_with("Checking") {
                assert!(report.contains("VOXD_AUDIO_LEVELS") && report.contains("settings.toml"));
            }
        }
        assert_eq!(result.stderr, expected.as_bytes());
    }
}

#[test]
fn output_options_do_not_steal_values_or_mask_missing_paths() {
    let dir = TestDir::new();
    dir.write("-v", "[capture]\nchannels = 2\n");
    let out = dir
        .cli()
        .args(["--config", "-v", "config", "--resolved", "-q"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Channels         2"));
    failure(
        dir.cli()
            .args(["transcribe", "--model", "--verbose", "input.wav"])
            .output()
            .unwrap(),
        &["--model requires a path"],
    );
}

#[test]
fn default_toml_is_identical_and_config_errors_add_verbose_context() {
    let dir = TestDir::new();
    let print = |flags: &[&str]| {
        dir.cli()
            .args(["config", "--print-default"])
            .args(flags)
            .output()
            .unwrap()
    };
    let normal = print(&[]);
    assert!(normal.status.success());
    for flags in ["-q", "-v", "-vv"] {
        let out = print(&[flags]);
        assert!(out.status.success() && out.stderr.is_empty());
        assert_eq!(out.stdout, normal.stdout);
    }
    dir.write("broken.toml", "[asr]\nunknown = true\n");
    for flag in ["-q", "-v", "-vv"] {
        let out = dir
            .cli()
            .args(["config", "--resolved", "--config", "broken.toml", flag])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains("unknown field") && stderr.contains("Hint:"));
        assert_eq!(stderr.contains("Cause:"), flag != "-q");
    }
}

#[test]
fn control_cli_checks_daemon_and_correlates_replies() {
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    use voxd::ipc::{
        framing::{read_message, write_message},
        protocol::*,
    };
    let dir = TestDir::new();
    let cli = |name: &str| {
        let mut command = dir.cli();
        command.env("XDG_RUNTIME_DIR", &dir.0).arg(name);
        command
    };
    for name in ["status", "stats", "pause", "resume", "stop", "subscribe"] {
        failure(
            cli(name).arg("-q").output().unwrap(),
            &["Daemon unavailable"],
        );
        failure(
            cli(name).arg("extra").output().unwrap(),
            &["unexpected argument"],
        );
        assert!(cli(name).arg("--help").output().unwrap().status.success());
    }
    let app = dir.0.join("voxd");
    fs::create_dir(&app).unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
    let path = app.join("voxd.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    // A partial acknowledgement must never be mistaken for a successful stop.
    let interrupted = cli("stop")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    let request: Request = read_message(&mut peer).unwrap();
    assert_eq!(request.method, Method::Stop);
    std::io::Write::write_all(&mut peer, &[0, 0]).unwrap();
    drop(peer);
    let output = interrupted.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    failure(
        output,
        &["disconnected before confirming stop", "voxd status"],
    );

    for (name, result, expected) in [
        ("pause", ResultValue::Paused, "Paused\n"),
        ("resume", ResultValue::Running, "Running\n"),
        (
            "stop",
            ResultValue::ShutdownRequested,
            "Shutdown requested\n",
        ),
        (
            "status",
            ResultValue::Status {
                state: voxd::runtime::State::Recovering,
                uptime_secs: 42,
                microphone_active: false,
            },
            "State       Recovering\nUptime      42 s\nMicrophone  inactive\n",
        ),
        ("stop", ResultValue::ShutdownRequested, ""),
    ] {
        let child = cli(name)
            .arg("-q")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let request: Request = read_message(&mut peer).unwrap();
        assert_eq!(request.method, Method::from(name.to_owned()));
        write_message(
            &mut peer,
            &Response {
                version: VERSION,
                id: Some(request.id + u64::from(expected.is_empty())),
                outcome: Outcome::Ok { result },
            },
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        if expected.is_empty() {
            failure(output, &["request ID"]);
        } else {
            assert!(output.status.success());
            assert_eq!(output.stdout, expected.as_bytes());
            assert!(output.stderr.is_empty());
        }
    }
    let mut normal = None;
    for flags in [None, Some("-q"), Some("-v"), Some("-vv")] {
        let child = cli("stats")
            .args(flags)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let request: Request = read_message(&mut peer).unwrap();
        assert_eq!(request.method, Method::Stats);
        write_message(
            &mut peer,
            &Response {
                version: VERSION,
                id: Some(request.id),
                outcome: Outcome::Ok {
                    result: ResultValue::Stats(Box::new(voxd::metrics::Snapshot {
                        asr: Some(voxd::metrics::Asr {
                            queue_wait: Some(voxd::metrics::Timing {
                                samples: 1,
                                total_us: 0,
                                max_us: 0,
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })),
                },
            },
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        match flags {
            None => normal = Some(stdout.clone()),
            Some("-q") => assert_eq!(Some(&stdout), normal.as_ref()),
            _ => assert!(stdout.starts_with(normal.as_ref().unwrap())),
        }
        assert!(stdout.contains("0 chunks") && !stdout.contains('\x1b'));
        assert_eq!(
            stdout.contains("ASR queue"),
            matches!(flags, Some("-v" | "-vv"))
        );
        assert_eq!(
            stdout.contains("1 samples, 0 µs total"),
            flags == Some("-vv")
        );
        assert_eq!(
            stdout
                .lines()
                .any(|line| line.split_whitespace().eq(["Inference", "unavailable"])),
            flags == Some("-vv")
        );
        assert_eq!(
            stderr.contains("Connected"),
            matches!(flags, Some("-v" | "-vv"))
        );
    }
}

#[test]
fn subscription_cli_keeps_events_off_stderr_and_cancels_idle_reads() {
    use std::{
        io::{BufRead, BufReader, Read},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        process::Stdio,
        time::Duration,
    };
    use voxd::ipc::{
        framing::{read_message, write_message},
        protocol::*,
    };
    let dir = TestDir::new();
    let app = dir.0.join("voxd");
    fs::create_dir(&app).unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
    let path = app.join("voxd.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    for flag in ["-q", "-vv"] {
        let mut child = dir
            .cli()
            .env("XDG_RUNTIME_DIR", &dir.0)
            .args(["subscribe", flag])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let request: Request = read_message(&mut peer).unwrap();
        assert_eq!(request.method, Method::Subscribe);
        write_message(
            &mut peer,
            &Response {
                version: VERSION,
                id: Some(request.id),
                outcome: Outcome::Ok {
                    result: ResultValue::Subscribed,
                },
            },
        )
        .unwrap();
        write_message(
            &mut peer,
            &Event::Transcript {
                version: VERSION,
                session_id: 2,
                sequence_id: 17,
                start: Duration::from_secs(3),
                end: Duration::from_secs(5),
                start_pts: None,
                inference: Duration::from_millis(10),
                language: None,
                text: "private speech".into(),
            },
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "private speech\n");
        if flag == "-vv" {
            assert!(
                Command::new("kill")
                    .args(["-TERM", &child.id().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
        drop(peer);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stderr.contains("private speech"));
        if flag == "-q" {
            assert!(stderr.is_empty());
        } else {
            assert!(stderr.contains("session=2 id=17"));
        }
    }
}
