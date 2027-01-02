use super::*;
use crate::{
    pipeline::{AudioPipeline, Delivery, canonical},
    segmentation::{CompletedSegment, Termination},
    vad::{Detector, Sensitivity},
};
use gst::prelude::*;
use std::{
    io::{self, Write},
    sync::mpsc::Sender,
};

struct Lines(Vec<u8>, Sender<String>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.1
            .send(String::from_utf8(std::mem::take(&mut self.0)).unwrap())
            .map_err(io::Error::other)
    }
}

fn done(id: u64) -> CompletedSegment {
    CompletedSegment {
        segment: request(id).segment,
        reason: Termination::Silence,
    }
}

#[test]
fn synthetic_stream_delivers_during_silence_and_drains_shutdown_speech() {
    gst::init().unwrap();
    let worker =
        Worker::spawn(Capacity::default(), || Ok(|s: &Segment| Ok(transcript(s)))).unwrap();
    let (write, lines) = channel();
    let (log, logs) = channel();
    worker
        .listen(
            |live| {
                let source = gst_app::AppSrc::builder()
                    .format(gst::Format::Time)
                    .caps(&canonical())
                    .build();
                let mut stream = AudioPipeline::new(source.clone().upcast(), &canonical())?;
                stream.sink().set_leaky_type(gst_app::AppLeakyType::None);
                stream.start()?;
                let fixture = include_bytes!("../../../../tests/fixtures/jfk-speech.s16le");
                let pcm = [&fixture[..], &[0; 32000], &fixture[..]].concat();
                let mut buffer = gst::Buffer::from_mut_slice(pcm);
                buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
                buffer
                    .get_mut()
                    .unwrap()
                    .set_duration(gst::ClockTime::from_seconds(7));
                source.push_buffer(buffer).unwrap();
                source.end_of_stream().unwrap();
                let mut vad = Detector::new(Sensitivity::default());
                let mut segments = Segmenter::default();
                let mut emitted = 0;
                loop {
                    live.check()?;
                    match stream.poll()? {
                        Delivery::Audio(chunk) => {
                            if let Some(completed) = segments.push(vad.classify(chunk)?) {
                                assert_eq!(completed.reason, Termination::Silence);
                                let start = completed.segment.start().as_millis();
                                let end = completed.segment.end().as_millis();
                                live.submit(completed)?;
                                // No subsequent submission or poll can trigger delivery.
                                let line = lines.recv().unwrap();
                                assert!(line.starts_with(&format!(
                                    "[id=1 start_ms={start} end_ms={end}] "
                                )));
                                emitted += 1;
                            }
                        }
                        Delivery::Pending => (),
                        Delivery::End => break,
                    }
                }
                assert_eq!(emitted, 1);
                live.submit(segments.end_capture(CaptureEnd::Shutdown).unwrap())?;
                stream.stop()
            },
            Lines(Vec::new(), write),
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
    let tail = lines.try_recv().unwrap();
    assert!(
        tail.starts_with("[id=2 ") && tail.contains("end_ms=7000]"),
        "{tail}"
    );
    assert!(lines.try_recv().is_err());
    let log = logs.try_iter().collect::<Vec<_>>().join("\n");
    assert!(log.contains("id=1 reason=Silence"));
    assert!(log.contains("id=2 reason=Shutdown"));
    assert!(log.contains("inference=13ms start_pts=Some"));
}

#[test]
fn reports_saturation_and_drains_accepted_work_after_capture_failure() {
    let (entered, running) = sync_channel(0);
    let (resume, wait) = sync_channel(0);
    let worker = Worker::spawn(
        Capacity {
            requests: 1,
            results: 1,
        },
        move || {
            Ok(move |s: &Segment| {
                if s.start().is_zero() {
                    entered.send(()).unwrap();
                    wait.recv().unwrap();
                }
                Ok(transcript(s))
            })
        },
    )
    .unwrap();
    let mut output = Vec::new();
    let (log, logs) = channel();
    let failure = worker
        .listen(
            |live| {
                live.submit(done(0))?;
                running.recv().unwrap();
                live.submit(done(1))?;
                live.submit(done(2))?;
                resume.send(()).unwrap();
                Err("microphone removed".into())
            },
            &mut output,
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap_err();
    assert!(failure.contains("microphone removed"));
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "[id=1 start_ms=0 end_ms=200] 0\n[id=2 start_ms=200 end_ms=400] 1\n"
    );
    assert!(
        logs.try_iter()
            .any(|msg| msg.starts_with("id=3 ") && msg.contains("rejected: ASR queue full"))
    );
}

#[test]
fn inference_error_is_reported_and_next_transcript_keeps_its_id() {
    let worker = Worker::spawn(Capacity::default(), || {
        Ok(|s: &Segment| {
            if s.start().is_zero() {
                Err("bad audio".into())
            } else {
                Ok(transcript(s))
            }
        })
    })
    .unwrap();
    let (log, logs) = channel();
    let mut output = Vec::new();
    worker
        .listen(
            |live| {
                live.submit(done(0))?;
                live.submit(done(1))
            },
            &mut output,
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
    assert!(
        logs.try_iter()
            .any(|msg| msg.contains("id=1 inference failed") && msg.contains("bad audio"))
    );
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "[id=2 start_ms=200 end_ms=400] 1\n"
    );
}

#[test]
fn worker_panic_reports_missing_accepted_requests() {
    let worker = Worker::spawn(Capacity::default(), || Ok(|_: &Segment| panic!("fatal"))).unwrap();
    let error = worker
        .listen(|live| live.submit(done(1)), io::sink(), |_| {})
        .unwrap_err();
    assert!(error.contains("Panicked") && error.contains("0 of 1 accepted"));
}

#[test]
fn output_failure_still_drains_accepted_work() {
    let (write, lines) = channel();
    drop(lines);
    let worker =
        Worker::spawn(Capacity::default(), || Ok(|s: &Segment| Ok(transcript(s)))).unwrap();
    let error = worker
        .listen(
            |live| {
                live.submit(done(1))?;
                live.submit(done(2))
            },
            Lines(Vec::new(), write),
            |_| {},
        )
        .unwrap_err();
    assert!(error.contains("transcript output"));
    assert!(error.contains("undelivered=2"), "{error}");
}

fn stats() -> Drain {
    Drain {
        stats: true,
        ..Drain::default()
    }
}

#[test]
fn repeated_close_during_inference_drains_once_and_counts_rejections() {
    let (entered, running) = sync_channel(0);
    let (resume, wait) = sync_channel(0);
    let worker = Worker::spawn(
        Capacity {
            requests: 1,
            results: 1,
        },
        move || {
            Ok(move |s: &Segment| {
                if s.start().is_zero() {
                    entered.send(()).unwrap();
                    wait.recv().unwrap();
                    return Err("invalid audio".into());
                }
                Ok(transcript(s))
            })
        },
    )
    .unwrap();
    let (log, logs) = channel();
    let mut output = Vec::new();
    worker
        .listen_with(
            stats(),
            |live| {
                live.submit(done(0))?;
                running.recv().unwrap();
                live.submit(done(1))?;
                live.submit(done(2))?;
                live.close();
                live.close();
                assert!(live.submit(done(3)).unwrap_err().contains("disconnected"));
                resume.send(()).unwrap();
                Ok(())
            },
            &mut output,
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "[id=2 start_ms=200 end_ms=400] 1\n"
    );
    let summary = logs.try_iter().last().unwrap();
    assert!(summary.contains("submitted=2 completed=1 rejected=2 failed=1 cancelled=0 undelivered=0 queue_high_watermark=1"), "{summary}");
    assert!(summary.contains("queue_wait_us=") && summary.contains("queue_wait_max_us="));
}

#[test]
fn deadline_cancels_inference_and_skips_queued_work() {
    let (entered, running) = sync_channel(0);
    let (timeout, expired) = sync_channel(1);
    let worker = Worker::spawn_with_progress(Capacity::default(), move |progress| {
        Ok(move |s: &Segment| {
            assert!(
                s.start().is_zero(),
                "queued inference ran after cancellation"
            );
            entered.send(()).unwrap();
            expired.recv().unwrap();
            assert!(progress.cancel.load(Relaxed));
            Err("aborted".into())
        })
    })
    .unwrap();
    let (log, logs) = channel();
    let mut output = Vec::new();
    let failure = worker
        .listen_with(
            Drain {
                timeout: Duration::ZERO,
                stats: true,
            },
            |live| {
                live.submit(done(0))?;
                running.recv().unwrap();
                live.submit(done(1))
            },
            &mut output,
            |msg| {
                if msg.contains("deadline expired") {
                    timeout.send(()).unwrap();
                }
                log.send(msg.to_owned()).unwrap();
            },
        )
        .unwrap_err();
    assert!(failure.contains("deadline expired"));
    assert!(output.is_empty());
    assert!(
        logs.try_iter()
            .last()
            .unwrap()
            .contains("submitted=2 completed=0 rejected=0 failed=0 cancelled=2 undelivered=0")
    );
}

struct SlowWriter {
    entered: Option<SyncSender<()>>,
    wait: Receiver<()>,
}

impl Write for SlowWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).unwrap();
            self.wait.recv().unwrap();
        }
        Ok(())
    }
}

#[test]
fn slow_output_resumes_and_drains_both_full_channels() {
    full_channels(false);
}

#[test]
fn expiry_releases_full_result_queue_even_while_output_is_blocked() {
    full_channels(true);
}

fn full_channels(expire: bool) {
    let (entered, writing) = sync_channel(0);
    let (resume, wait) = sync_channel(1);
    let (called, calls) = channel();
    let calls = std::sync::Mutex::new(calls);
    let worker = Worker::spawn(
        Capacity {
            requests: 1,
            results: 1,
        },
        move || {
            Ok(move |s: &Segment| {
                called.send(s.start()).unwrap();
                Ok(transcript(s))
            })
        },
    )
    .unwrap();
    let (log, logs) = channel();
    let result = worker.listen_with(
        if expire {
            Drain {
                timeout: Duration::ZERO,
                stats: true,
            }
        } else {
            stats()
        },
        |live| {
            live.submit(done(0))?;
            writing.recv().unwrap();
            calls.lock().unwrap().recv().unwrap();
            for id in [1, 2] {
                live.submit(done(id))?;
                calls.lock().unwrap().recv().unwrap();
            }
            // First response is flushing, second fills the result queue,
            // third cannot be delivered and the fourth fills input.
            live.submit(done(3))?;
            live.submit(done(4))?;
            if !expire {
                resume.send(()).unwrap();
            }
            Ok(())
        },
        SlowWriter {
            entered: Some(entered),
            wait,
        },
        |msg| {
            if msg.contains("deadline expired") {
                // The inference closure must have dropped its sender
                // before the blocked writer is allowed to return.
                assert!(calls.lock().unwrap().recv().is_err());
                resume.send(()).unwrap();
            }
            log.send(msg.to_owned()).unwrap();
        },
    );
    let summary = logs.try_iter().last().unwrap();
    if expire {
        assert!(result.unwrap_err().contains("deadline expired"));
        assert!(summary.contains("submitted=4 completed=3 rejected=1 failed=0 cancelled=1 undelivered=2 queue_high_watermark=1"), "{summary}");
    } else {
        result.unwrap();
        assert!(summary.contains("submitted=4 completed=4 rejected=1 failed=0 cancelled=0 undelivered=0 queue_high_watermark=1"), "{summary}");
    }
}

#[test]
fn consumer_panic_disconnects_delivery_and_accounts_for_finished_result() {
    let worker =
        Worker::spawn(Capacity::default(), || Ok(|s: &Segment| Ok(transcript(s)))).unwrap();
    let error = worker
        .listen(
            |live| live.submit(done(0)),
            io::sink(),
            |msg| {
                assert!(!msg.contains("inference="), "consumer panic");
            },
        )
        .unwrap_err();
    assert!(
        error.contains("consumer panicked") && error.contains("undelivered=1"),
        "{error}"
    );
}

#[test]
fn worker_panic_counts_failed_request_and_cancelled_backlog() {
    let (entered, running) = sync_channel(0);
    let (resume, wait) = sync_channel(0);
    let worker = Worker::spawn(Capacity::default(), move || {
        Ok(move |_: &Segment| {
            entered.send(()).unwrap();
            wait.recv().unwrap();
            panic!("mock crash");
        })
    })
    .unwrap();
    let (log, logs) = channel();
    let failure = worker
        .listen_with(
            stats(),
            |live| {
                live.submit(done(0))?;
                running.recv().unwrap();
                live.submit(done(1))?;
                resume.send(()).unwrap();
                Ok(())
            },
            io::sink(),
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap_err();
    assert!(failure.contains("Panicked"));
    let summary = logs.try_iter().last().unwrap();
    assert!(
        summary.contains("submitted=2 completed=0 rejected=0 failed=1 cancelled=1 undelivered=0"),
        "{summary}"
    );
}

#[test]
fn empty_completions_leave_id_gaps_and_preserve_repeated_unicode_speech() {
    let worker = Worker::spawn(Capacity::default(), || {
        Ok(|segment: &Segment| {
            let mut t = transcript(segment);
            t.language = Some("hi");
            t.text = match segment.onset().samples[0] {
                0 => "",
                2 => "\t \n\u{2003}",
                _ => "हाँ हाँ  yes yes! नमस्ते 🌍",
            }
            .into();
            Ok(t)
        })
    })
    .unwrap();
    let mut output = Vec::new();
    let (log, logs) = channel();
    worker
        .listen_with(
            stats(),
            |live| {
                for id in 0..4 {
                    live.submit(done(id))?;
                }
                Ok(())
            },
            &mut output,
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "[id=2 start_ms=200 end_ms=400] हाँ हाँ  yes yes! नमस्ते 🌍\n[id=4 start_ms=600 end_ms=800] हाँ हाँ  yes yes! नमस्ते 🌍\n"
    );
    let messages = logs.try_iter().collect::<Vec<_>>();
    assert_eq!(
        messages
            .iter()
            .filter(|s| s.contains("language=hi"))
            .count(),
        2
    );
    let summary = messages.last().unwrap();
    assert!(
        summary.contains("submitted=4 completed=4 rejected=0 failed=0 cancelled=0 undelivered=0"),
        "{summary}"
    );
    assert!(summary.contains("empty=2"), "{summary}");
}

#[test]
fn blank_result_never_reaches_a_closed_output_pipe() {
    let worker = Worker::spawn(Capacity::default(), || {
        Ok(|s: &Segment| {
            let mut t = transcript(s);
            t.text = " \t ".into();
            Ok(t)
        })
    })
    .unwrap();
    let (write, lines) = channel();
    drop(lines);
    worker
        .listen(
            |live| live.submit(done(0)),
            Lines(Vec::new(), write),
            |msg| assert!(!msg.contains("empty=")),
        )
        .unwrap();
}

mod lifecycle {
    use super::*;
    use crate::runtime::{self, Mode};
    use std::sync::atomic::AtomicBool;

    fn backend() -> Result<Worker, String> {
        Worker::spawn(Capacity::default(), || {
            Ok(|segment: &Segment| {
                let mut result = transcript(segment);
                result.text = "private words".into();
                Ok(result)
            })
        })
        .map_err(|err| format!("{err:?}"))
    }

    #[test]
    fn daemon_reports_only_metadata_even_for_backend_errors() {
        let (log, messages) = channel();
        let mut output = Vec::new();
        runtime::run_reporting(
            (Mode::Daemon, None),
            &AtomicBool::new(false),
            stats(),
            || {
                Worker::spawn(Capacity::default(), || {
                    Ok(|_: &Segment| Err("private words".into()))
                })
                .map_err(|err| format!("{err:?}"))
            },
            |live, lifecycle| {
                lifecycle.ready();
                live.submit(done(1))
            },
            &mut output,
            |kind, msg| log.send((kind, msg.to_string())).unwrap(),
        )
        .unwrap();
        let events: Vec<_> = messages.try_iter().collect();
        assert!(output.is_empty());
        assert!(
            events
                .iter()
                .all(|(_, text)| !text.contains("private words"))
        );
        assert!(events.contains(&(crate::Diagnostic::Warning, "id=1 inference failed".into())));
        assert!(
            events
                .iter()
                .any(|(kind, _)| *kind == crate::Diagnostic::Debug)
        );
        assert!(
            events
                .iter()
                .any(|(kind, _)| *kind == crate::Diagnostic::Statistics)
        );
    }

    #[test]
    fn daemon_drains_without_exposing_transcripts_and_listen_keeps_fifo() {
        for mode in [Mode::Daemon, Mode::Listen] {
            let (log, messages) = channel();
            let mut output = Vec::new();
            let stop = AtomicBool::new(false);
            runtime::run(
                mode,
                &stop,
                stats(),
                backend,
                |live, lifecycle| {
                    live.check()?;
                    lifecycle.ready();
                    lifecycle.ready();
                    live.submit(done(1))?;
                    stop.store(true, Relaxed);
                    lifecycle.stopping();
                    lifecycle.ready();
                    live.submit(done(2))
                },
                &mut output,
                |msg| log.send(msg.to_owned()).unwrap(),
            )
            .unwrap();
            let messages: Vec<_> = messages.try_iter().collect();
            assert!(
                messages
                    .iter()
                    .any(|msg| msg.contains("submitted=2 completed=2"))
            );
            assert!(messages.iter().all(|msg| !msg.contains("private words")));
            let states: Vec<_> = messages
                .iter()
                .filter_map(|msg| msg.strip_prefix("state="))
                .collect();
            if mode == Mode::Daemon {
                assert!(output.is_empty());
                assert_eq!(states, ["Starting", "Running", "Stopping", "Stopped"]);
                assert_eq!(messages.last().unwrap(), "state=Stopped");
            } else {
                assert!(states.is_empty());
                let text = String::from_utf8(output).unwrap();
                let lines: Vec<_> = text.lines().collect();
                assert_eq!(lines.len(), 2);
                assert!(lines[0].starts_with("[id=1 ") && lines[1].starts_with("[id=2 "));
                assert!(lines.iter().all(|line| line.ends_with("private words")));
            }
        }
    }

    #[test]
    fn capture_failure_joins_backend_before_failed_even_during_startup() {
        for ready in [false, true] {
            let (log, messages) = channel();
            let (held, released) = channel::<()>();
            let error = runtime::run(
                Mode::Daemon,
                &AtomicBool::new(false),
                Drain::default(),
                || {
                    Worker::spawn(Capacity::default(), move || {
                        Ok(move |segment: &Segment| {
                            let _guard = &held;
                            Ok(transcript(segment))
                        })
                    })
                    .map_err(|err| format!("{err:?}"))
                },
                |live, lifecycle| {
                    if ready {
                        lifecycle.ready();
                        live.submit(done(1))?;
                    }
                    Err("capture failed".into())
                },
                io::sink(),
                |msg| log.send(msg.to_owned()).unwrap(),
            )
            .unwrap_err();
            assert_eq!(error, "capture failed");
            assert_eq!(released.try_recv(), Err(TryRecvError::Disconnected));
            let messages: Vec<_> = messages.try_iter().collect();
            let states: Vec<_> = messages
                .iter()
                .filter_map(|msg| msg.strip_prefix("state="))
                .collect();
            if ready {
                assert_eq!(states, ["Starting", "Running", "Stopping", "Failed"]);
                assert!(messages.iter().any(|msg| msg.contains("id=1 inference=")));
            } else {
                assert_eq!(states, ["Starting", "Stopping", "Failed"]);
            }
            assert_eq!(messages.last().unwrap(), "state=Failed");
        }
    }

    #[test]
    fn interrupted_startup_skips_capture_and_drains_worker() {
        let stop = AtomicBool::new(false);
        let (log, messages) = channel();
        runtime::run(
            Mode::Daemon,
            &stop,
            Drain::default(),
            || {
                let worker = backend()?;
                stop.store(true, Relaxed);
                Ok(worker)
            },
            |_, _| panic!("capture must not start"),
            io::sink(),
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            messages
                .try_iter()
                .filter(|line| line.starts_with("state="))
                .collect::<Vec<_>>(),
            ["state=Starting", "state=Stopping", "state=Stopped"]
        );
    }

    #[test]
    fn cancellation_before_readiness_with_zero_drain_is_clean() {
        let stop = AtomicBool::new(false);
        let (log, messages) = channel();
        runtime::run(
            Mode::Daemon,
            &stop,
            Drain {
                timeout: Duration::ZERO,
                stats: true,
            },
            backend,
            |_, lifecycle| {
                stop.store(true, Relaxed);
                lifecycle.ready();
                assert!(lifecycle.stop_requested());
                lifecycle.stopping();
                Ok(())
            },
            io::sink(),
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
        let messages: Vec<_> = messages.try_iter().collect();
        assert_eq!(
            messages
                .iter()
                .filter_map(|m| m.strip_prefix("state="))
                .collect::<Vec<_>>(),
            ["Starting", "Stopping", "Stopped"]
        );
        assert!(messages.iter().any(|m| m.contains("submitted=0")));
    }

    #[test]
    fn startup_error_survives_simultaneous_stop() {
        let stop = AtomicBool::new(false);
        let (log, messages) = channel();
        let result = runtime::run(
            Mode::Daemon,
            &stop,
            Drain::default(),
            || {
                stop.store(true, Relaxed);
                Err("model startup failed".into())
            },
            |_, _| panic!("capture must not start"),
            io::sink(),
            |msg| log.send(msg.to_owned()).unwrap(),
        );
        assert_eq!(result.unwrap_err(), "model startup failed");
        assert_eq!(
            messages
                .try_iter()
                .filter(|line| line.starts_with("state="))
                .collect::<Vec<_>>(),
            ["state=Starting", "state=Stopping", "state=Failed"]
        );
    }

    #[test]
    fn signals_drain_saturated_session_once() {
        use std::process::Command;
        const CHILD: &str = "VOXD_TEST_SIGNAL_CHILD";
        let Ok(signal) = std::env::var(CHILD) else {
            // A process-wide handler belongs exclusively to this child test.
            for signal in ["INT", "TERM"] {
                let child = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .env(CHILD, signal)
                    .output()
                    .unwrap();
                assert!(child.status.success(), "{child:?}");
                assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
            }
            return;
        };
        let stop = runtime::install_stop_handler().unwrap();
        let (entered, running) = sync_channel(1);
        let (release, wait) = sync_channel(1);
        let (log, messages) = channel();
        let mut output = Vec::new();
        let mode = if signal == "INT" {
            Mode::Daemon
        } else {
            Mode::Listen
        };
        let timeout = Duration::from_secs(5);
        runtime::run(
            mode,
            &stop,
            stats(),
            || {
                Worker::spawn(
                    Capacity {
                        requests: 1,
                        results: 1,
                    },
                    move || {
                        Ok(move |segment: &Segment| {
                            if segment.start().is_zero() {
                                entered.send(()).unwrap();
                                wait.recv_timeout(timeout).unwrap();
                            }
                            Ok(transcript(segment))
                        })
                    },
                )
                .map_err(|e| format!("{e:?}"))
            },
            |live, lifecycle| {
                lifecycle.ready();
                live.submit(done(0))?;
                running.recv_timeout(timeout).unwrap();
                live.submit(done(1))?;
                let send = |name: &str| {
                    let status = Command::new("kill")
                        .args(["-s", name, &std::process::id().to_string()])
                        .status()
                        .unwrap();
                    assert!(status.success());
                };
                send(if signal == "INT" { "INT" } else { "TERM" });
                let deadline = Instant::now() + timeout;
                while !lifecycle.stop_requested() {
                    assert!(Instant::now() < deadline, "signal was not handled");
                    std::thread::park_timeout(Duration::from_millis(10));
                }
                send("TERM");
                send("INT");
                assert!(lifecycle.stop_requested());
                // Final eligible speech still follows the bounded admission policy.
                live.submit(done(2))?;
                release.send(()).unwrap();
                Ok(())
            },
            &mut output,
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
        let messages: Vec<_> = messages.try_iter().collect();
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.contains("submitted=2 completed=2 rejected=1"))
                .count(),
            1
        );
        if mode == Mode::Daemon {
            assert!(output.is_empty());
            assert_eq!(
                messages
                    .iter()
                    .filter_map(|m| m.strip_prefix("state="))
                    .collect::<Vec<_>>(),
                ["Starting", "Running", "Stopping", "Stopped"]
            );
        } else {
            assert_eq!(
                String::from_utf8(output).unwrap(),
                "[id=1 start_ms=0 end_ms=200] 0\n[id=2 start_ms=200 end_ms=400] 1\n"
            );
        }
    }
}

mod sessions {
    use super::*;
    use crate::pipeline::CaptureError;
    use crate::runtime::{self, Lifecycle, Mode};
    use std::sync::atomic::AtomicBool;

    fn until_pause(live: &mut Live<'_>, lifecycle: &mut Lifecycle<'_>) -> Result<(), String> {
        lifecycle.wait_for_control(live, Duration::from_secs(5))
    }

    fn backend() -> Result<Worker, String> {
        Worker::spawn(Capacity::default(), || Ok(|s: &Segment| Ok(transcript(s))))
            .map_err(|err| format!("{err:?}"))
    }

    #[test]
    fn socket_controls_drive_real_sessions_and_acknowledge_stop() {
        use crate::ipc::{
            framing::{read_message, write_message},
            protocol::*,
            tests::Runtime,
        };
        let dir = Runtime::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (server, requests) = dir.controlled(stop.clone());
        let mut subscriber = dir.subscribe();
        let (ready, started) = channel();
        let mut attempts = 0;
        let call = |method, id| {
            let mut peer = dir.peer();
            write_message(
                &mut peer,
                &Request {
                    version: VERSION,
                    id,
                    method,
                },
            )
            .unwrap();
            let response: Response = read_message(&mut peer).unwrap();
            assert_eq!(response.id, Some(id));
            response.outcome
        };
        let ok = |result| Outcome::Ok { result };
        let snapshot = || {
            let Outcome::Ok {
                result: ResultValue::Stats(stats),
            } = call(Method::Stats, 20)
            else {
                panic!("missing metrics snapshot");
            };
            stats
        };
        assert!(snapshot().asr.is_none());
        let status = |expected, active| {
            let Outcome::Ok {
                result:
                    ResultValue::Status {
                        state,
                        microphone_active,
                        ..
                    },
            } = call(Method::Status, 1)
            else {
                panic!("missing status")
            };
            assert_eq!((state, microphone_active), (expected, active));
        };
        use runtime::State;
        status(State::Starting, false);
        assert!(matches!(
            call(Method::Pause, 2),
            Outcome::Error {
                error: ProtocolError {
                    code: ErrorCode::InvalidState,
                    ..
                }
            }
        ));
        thread::scope(|scope| {
            let daemon = scope.spawn(|| {
                runtime::run_reporting(
                    (Mode::Daemon, Some(server)),
                    &stop,
                    stats(),
                    backend,
                    |live, lifecycle| {
                        lifecycle.daemon_sessions(live, requests, |live, lifecycle| {
                            attempts += 1;
                            if attempts == 2 {
                                return Err("negotiation failed".into());
                            }
                            lifecycle.ready();
                            let counters = lifecycle.capture_counters().unwrap();
                            counters.publish(
                                counters.snapshot(),
                                crate::metrics::Capture {
                                    chunks: 6,
                                    speech_frames: 4,
                                    segments: 1,
                                    ..Default::default()
                                },
                            );
                            live.submit(done(attempts))?;
                            ready.send(()).unwrap();
                            until_pause(live, lifecycle)?;
                            Ok(())
                        })
                    },
                    io::sink(),
                    |_, _| {},
                )
            });
            started.recv_timeout(Duration::from_secs(3)).unwrap();
            let Event::Transcript {
                session_id: initial,
                sequence_id,
                ..
            } = read_message(&mut subscriber).unwrap();
            assert_eq!(sequence_id, 1);
            status(State::Running, true);
            let other = scope.spawn(|| call(Method::Status, 3));
            assert_eq!(call(Method::Pause, 4), ok(ResultValue::Paused));
            assert!(matches!(
                other.join().unwrap(),
                Outcome::Ok {
                    result: ResultValue::Status { .. }
                }
            ));
            status(State::Paused, false);
            let paused = snapshot();
            assert_eq!(paused.capture.chunks, 6);
            assert_eq!(paused.asr.as_ref().unwrap().completed, 1);
            assert_eq!(call(Method::Pause, 5), ok(ResultValue::Paused));
            assert!(matches!(
                call(Method::Resume, 6),
                Outcome::Error {
                    error: ProtocolError {
                        code: ErrorCode::TransitionFailed,
                        ..
                    }
                }
            ));
            status(State::Paused, false);
            assert_eq!(call(Method::Resume, 7), ok(ResultValue::Running));
            let Event::Transcript {
                session_id,
                sequence_id,
                ..
            } = read_message(&mut subscriber).unwrap();
            assert!(session_id > initial);
            assert_eq!(sequence_id, 2);
            let resumed = snapshot();
            assert_eq!(resumed.capture.chunks, 12);
            assert_eq!(resumed.capture.segments, 2);
            assert!(resumed.ipc.requests > paused.ipc.requests);
            let asr = resumed.asr.unwrap();
            assert_eq!((asr.submitted, asr.completed), (2, 2));
            assert_eq!(asr.queue_wait.unwrap().samples, 2);
            assert_eq!(asr.inference.unwrap().total_us, 26_000);
            assert_eq!(call(Method::Resume, 8), ok(ResultValue::Running));
            status(State::Running, true);
            assert_eq!(call(Method::Pause, 9), ok(ResultValue::Paused));
            assert_eq!(call(Method::Stop, 10), ok(ResultValue::ShutdownRequested));
            daemon.join().unwrap().unwrap();
        });
        assert!(stop.load(Relaxed));
        assert_eq!(attempts, 3);
    }

    #[test]
    fn sleep_discards_inference_then_retries_capture_with_the_same_worker_and_subscriber() {
        use crate::ipc::{framing::read_message, protocol::Event, tests::Runtime};
        let dir = Runtime::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (server, requests) = dir.controlled(stop.clone());
        let sleep = requests.sleep.clone();
        let metrics = server.metrics.clone();
        let mut subscriber = dir.subscribe();
        let (entered, started) = sync_channel(1);
        let (release, wait) = sync_channel(1);
        let (log, events) = channel();
        let mut attempts = 0;
        let mut delays = Vec::new();
        runtime::run_reporting(
            (Mode::Daemon, Some(server)),
            &stop,
            stats(),
            || {
                Worker::spawn(Capacity::default(), move || {
                    Ok(move |segment: &Segment| {
                        if segment.onset().samples[0] == 1 {
                            entered.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                        Ok(transcript(segment))
                    })
                })
                .map_err(|e| format!("{e:?}"))
            },
            |live, state| {
                state.sessions_with_wait(
                    live,
                    requests,
                    |live, state| {
                        attempts += 1;
                        match attempts {
                            1 => {
                                state.ready();
                                live.submit(done(1))?;
                                started.recv_timeout(Duration::from_secs(5)).unwrap();
                                live.submit(done(2))?;
                                sleep.notify(true);
                                sleep.notify(true);
                                assert!(state.pause_requested(live));
                            }
                            2 | 3 => {
                                return Err(CaptureError::Unavailable("backend restarting".into()));
                            }
                            4 => {
                                state.ready();
                                live.submit(done(3))?;
                                release.send(()).unwrap();
                                stop.store(true, Relaxed);
                            }
                            _ => panic!("unexpected reacquisition"),
                        }
                        Ok(())
                    },
                    |_, _, delay| {
                        delays.push(delay.as_secs());
                        Ok(())
                    },
                )
            },
            io::sink(),
            |_, message| {
                let line = message.to_string();
                if line == "state=Suspended" {
                    sleep.notify(false);
                    sleep.notify(false);
                }
                log.send(line).unwrap();
            },
        )
        .unwrap();
        assert_eq!(delays, [1, 2]);
        assert_eq!(metrics.recovery_failures.load(Relaxed), 2);
        assert_eq!(metrics.recoveries.load(Relaxed), 1);
        let asr = metrics.asr.get().unwrap().snapshot();
        assert_eq!((asr.submitted, asr.discarded, asr.completed), (3, 2, 1));
        let states: Vec<_> = events
            .try_iter()
            .filter(|s| s.starts_with("state="))
            .collect();
        assert_eq!(
            states,
            [
                "state=Starting",
                "state=Running",
                "state=Suspended",
                "state=Starting",
                "state=Recovering",
                "state=Running",
                "state=Stopping",
                "state=Stopped"
            ]
        );
        let Event::Transcript {
            session_id,
            sequence_id,
            text,
            ..
        } = read_message(&mut subscriber).unwrap();
        assert_eq!(sequence_id, 3);
        assert!(session_id > 1);
        assert_eq!(text, "3");
    }

    #[test]
    fn manual_pause_before_or_during_sleep_requires_explicit_resume() {
        for pause_first in [true, false] {
            let (control, requests) = runtime::controls();
            let sleep = requests.sleep.clone();
            let stop = AtomicBool::new(false);
            let (tx, rx) = channel();
            let mut opens = 0;
            thread::scope(|scope| {
                let daemon = scope.spawn(|| {
                    runtime::run(
                        Mode::Daemon,
                        &stop,
                        stats(),
                        backend,
                        |live, state| {
                            state.daemon_sessions(live, requests, |live, state| {
                                opens += 1;
                                state.ready();
                                until_pause(live, state)?;
                                Ok(())
                            })
                        },
                        io::sink(),
                        |line| {
                            if line.starts_with("state=") {
                                tx.send(line.to_owned()).unwrap();
                            }
                        },
                    )
                });
                let state = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(state(), "state=Starting");
                assert_eq!(state(), "state=Running");
                if pause_first {
                    control.pause().unwrap();
                    sleep.notify(true);
                } else {
                    sleep.notify(true);
                    assert_eq!(state(), "state=Suspended");
                    control.pause().unwrap();
                }
                assert_eq!(state(), "state=Paused");
                assert!(control.resume().is_err());
                sleep.notify(false);
                control.pause().unwrap();
                assert!(rx.try_recv().is_err());
                control.resume().unwrap();
                assert_eq!(state(), "state=Starting");
                assert_eq!(state(), "state=Running");
                stop.store(true, Relaxed);
                daemon.join().unwrap().unwrap();
            });
            assert_eq!(opens, 2);
        }
    }

    #[test]
    fn sleep_interrupts_recovery_and_shutdown_or_queued_pause_wins_over_wake() {
        for pause in [true, false] {
            let (control, requests) = runtime::controls();
            let sleep = requests.sleep.clone();
            let stop = AtomicBool::new(false);
            let mut attempts = 0;
            let (reply, result) = channel();
            runtime::run(
                Mode::Daemon,
                &stop,
                stats(),
                backend,
                |live, state| {
                    state.sessions_with_wait(
                        live,
                        requests,
                        |_, _| {
                            attempts += 1;
                            assert_eq!(attempts, 1);
                            Err(CaptureError::Unavailable("offline".into()))
                        },
                        |state, live, delay| {
                            sleep.notify(true);
                            state.wait_for_control(live, delay)
                        },
                    )
                },
                io::sink(),
                |line| {
                    if line == "state=Suspended" {
                        if pause {
                            reply.send(control.submit(true).unwrap()).unwrap();
                        } else {
                            stop.store(true, Relaxed);
                        }
                        sleep.notify(false);
                    } else if line == "state=Paused" {
                        stop.store(true, Relaxed);
                    }
                },
            )
            .unwrap();
            assert!(stop.load(Relaxed));
            if pause {
                assert_eq!(result.try_recv().unwrap().try_recv().unwrap(), Ok(()));
            }
        }
    }

    #[test]
    fn recovery_reuses_worker_caps_backoff_and_discards_old_audio() {
        use crate::ipc::{framing::read_message, protocol::Event, tests::Runtime};
        let dir = Runtime::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (server, requests) = dir.controlled(stop.clone());
        let mut subscriber = dir.subscribe();
        let (entered, running) = channel();
        let (release, wait) = channel();
        let (log, messages) = channel();
        let worker = Worker::spawn_with_progress(
            Capacity {
                requests: 1,
                results: 1,
            },
            move |progress| {
                Ok(move |segment: &Segment| {
                    let id = segment.onset().samples[0];
                    if id == 1 {
                        entered.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(5)).unwrap();
                        assert!(progress.interrupt.load(SeqCst));
                    } else {
                        assert_eq!(id, 3, "stale queued audio reached inference");
                        assert!(!progress.interrupt.load(SeqCst));
                    }
                    Ok(transcript(segment))
                })
            },
        )
        .unwrap();
        let mut attempts = 0;
        let mut delays = vec![];
        runtime::run_reporting(
            (Mode::Daemon, Some(server)),
            &stop,
            stats(),
            || Ok(worker),
            |live, state| {
                state.sessions_with_wait(
                    live,
                    requests,
                    |live, state| {
                        attempts += 1;
                        if attempts == 1 {
                            state.ready();
                            live.submit(done(1))?;
                            running.recv_timeout(Duration::from_secs(5)).unwrap();
                            live.submit(done(2))?;
                            return Err(CaptureError::Unavailable("USB removed".into()));
                        }
                        assert!(state.recovering());
                        if attempts == 5 {
                            state.ready(); // A brief reconnect must not reset the delay.
                        }
                        if attempts < 9 {
                            return Err(CaptureError::Unavailable("input missing".into()));
                        }
                        state.ready();
                        live.submit(done(3))?;
                        release.send(()).unwrap();
                        stop.store(true, Relaxed);
                        Ok(())
                    },
                    |state, _, delay| {
                        assert!(state.recovering());
                        delays.push(delay.as_secs());
                        Ok(())
                    },
                )
            },
            io::sink(),
            |_, line| log.send(line.to_string()).unwrap(),
        )
        .unwrap();
        let Event::Transcript {
            session_id,
            sequence_id,
            text,
            ..
        } = read_message(&mut subscriber).unwrap();
        assert_eq!((session_id, sequence_id, text.as_str()), (3, 3, "3"));
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30, 30]);
        let messages = messages.try_iter().collect::<Vec<_>>().join("\n");
        assert_eq!(messages.matches("state=Recovering").count(), 2);
        assert_eq!(messages.matches("state=Running").count(), 3);
        assert_eq!(messages.matches("microphone unavailable:").count(), 2);
        assert_eq!(messages.matches("Microphone recovered").count(), 2);
        assert!(messages.contains("id=3 inference="));
        assert!(!messages.contains("id=1 inference"));
        assert!(messages.contains("discarded=2"));
    }

    #[test]
    fn pause_interrupts_recovery_and_manual_resume_never_retries_on_failure() {
        let (control, requests) = runtime::controls();
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let (paused, states) = channel();
        thread::scope(|scope| {
            let daemon = scope.spawn(|| {
                runtime::run(
                    Mode::Daemon,
                    &stop,
                    stats(),
                    backend,
                    |live, state| {
                        state.daemon_sessions(live, requests, |_, state| {
                            attempts += 1;
                            if attempts == 1 {
                                state.ready();
                            }
                            Err(CaptureError::Unavailable("USB missing".into()))
                        })
                    },
                    io::sink(),
                    |line| paused.send(line.to_string()).unwrap(),
                )
            });
            control.pause().unwrap();
            assert!(control.resume().unwrap_err().contains("USB missing"));
            control.pause().unwrap();
            stop.store(true, Relaxed);
            daemon.join().unwrap().unwrap();
        });
        assert_eq!(attempts, 2);
        let states: Vec<_> = states
            .try_iter()
            .filter(|s| s.starts_with("state="))
            .collect();
        assert_eq!(
            states,
            [
                "state=Starting",
                "state=Running",
                "state=Recovering",
                "state=Paused",
                "state=Starting",
                "state=Paused",
                "state=Stopping",
                "state=Stopped"
            ]
        );
    }

    #[test]
    fn shutdown_during_resume_supersedes_device_loss_but_preserves_fatal_errors() {
        for fatal in [false, true] {
            let (control, requests) = runtime::controls();
            let stop = AtomicBool::new(false);
            thread::scope(|scope| {
                let daemon = scope.spawn(|| {
                    let mut first = true;
                    runtime::run(
                        Mode::Daemon,
                        &stop,
                        stats(),
                        backend,
                        |live, state| {
                            state.daemon_sessions(live, requests, |live, state| {
                                if first {
                                    first = false;
                                    state.ready();
                                    return until_pause(live, state).map_err(Into::into);
                                }
                                stop.store(true, Relaxed);
                                if fatal {
                                    Err(CaptureError::Fatal("teardown failed".into()))
                                } else {
                                    Err(CaptureError::Unavailable("device gone".into()))
                                }
                            })
                        },
                        io::sink(),
                        |_| {},
                    )
                });
                control.pause().unwrap();
                assert_eq!(control.resume().unwrap_err(), "shutdown during resume");
                let result = daemon.join().unwrap();
                if fatal {
                    assert_eq!(result.unwrap_err(), "teardown failed");
                } else {
                    result.unwrap();
                }
            });
        }
    }

    #[test]
    fn shutdown_during_recovery_skips_reacquisition() {
        let (_control, requests) = runtime::controls();
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        runtime::run(
            Mode::Daemon,
            &stop,
            stats(),
            backend,
            |live, state| {
                state.daemon_sessions(live, requests, |_, _| {
                    attempts += 1;
                    assert_eq!(attempts, 1);
                    Err(CaptureError::Unavailable("backend down".into()))
                })
            },
            io::sink(),
            |line| {
                if line == "state=Recovering" {
                    stop.store(true, Relaxed);
                }
            },
        )
        .unwrap();
        assert!(stop.load(Relaxed));
    }

    #[test]
    fn configuration_error_ends_recovery() {
        let (_control, requests) = runtime::controls();
        let mut attempts = 0;
        let failure = runtime::run(
            Mode::Daemon,
            &AtomicBool::new(false),
            stats(),
            backend,
            |live, state| {
                state.sessions_with_wait(
                    live,
                    requests,
                    |_, _| {
                        attempts += 1;
                        match attempts {
                            1 => Err(CaptureError::Unavailable("device missing".into())),
                            2 => Err("unsupported caps".into()),
                            _ => panic!("fatal configuration failure retried"),
                        }
                    },
                    |_, _, _| Ok(()),
                )
            },
            io::sink(),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(failure, "unsupported caps");
    }

    #[test]
    fn concurrent_requests_retry_failed_negotiation_and_stop_while_paused() {
        let (control, requests) = runtime::controls();
        let stop = AtomicBool::new(false);
        let mic_open = AtomicBool::new(false);
        let (log, messages) = channel();
        let mut attempts = 0;
        thread::scope(|scope| {
            let daemon = scope.spawn(|| {
                runtime::run(
                    Mode::Daemon,
                    &stop,
                    stats(),
                    backend,
                    |live, lifecycle| {
                        lifecycle.daemon_sessions(live, requests, |live, lifecycle| {
                            attempts += 1;
                            if attempts == 2 {
                                return Err("no negotiated source caps".into());
                            }
                            assert!(!mic_open.swap(true, Relaxed));
                            lifecycle.ready();
                            until_pause(live, lifecycle)?;
                            mic_open.store(false, Relaxed);
                            Ok(())
                        })
                    },
                    io::sink(),
                    |line| log.send(line.to_owned()).unwrap(),
                )
            });
            control.resume().unwrap();
            assert!(mic_open.load(Relaxed));
            let other = scope.spawn(|| control.pause());
            control.pause().unwrap();
            assert!(!mic_open.load(Relaxed));
            other.join().unwrap().unwrap();
            let error = control.resume().unwrap_err();
            assert!(error.contains("no negotiated source caps"), "{error}");
            control.pause().unwrap();
            assert!(!mic_open.load(Relaxed));
            let other = scope.spawn(|| control.resume());
            control.resume().unwrap();
            other.join().unwrap().unwrap();
            assert!(mic_open.load(Relaxed));
            control.pause().unwrap();
            stop.store(true, Relaxed);
            daemon.join().unwrap().unwrap();
        });
        assert_eq!(attempts, 3);
        assert!(control.resume().is_err());
        let states: Vec<_> = messages
            .try_iter()
            .filter(|s| s.starts_with("state="))
            .collect();
        assert_eq!(
            states,
            [
                "state=Starting",
                "state=Running",
                "state=Paused",
                "state=Starting",
                "state=Paused",
                "state=Starting",
                "state=Running",
                "state=Paused",
                "state=Stopping",
                "state=Stopped"
            ]
        );
    }

    #[test]
    fn pause_clears_full_inbox_and_suppresses_late_inference_after_resume() {
        let (control, requests) = runtime::controls();
        let stop = AtomicBool::new(false);
        let (entered, running) = channel();
        let (release, wait) = channel();
        let (log, messages) = channel();
        let mut output = Vec::new();
        let worker = Worker::spawn_with_progress(
            Capacity {
                requests: 1,
                results: 1,
            },
            move |p| {
                Ok(move |s: &Segment| {
                    let id = s.onset().samples[0];
                    entered.send(id).unwrap();
                    if id == 1 {
                        wait.recv_timeout(Duration::from_secs(5)).unwrap();
                        assert!(p.interrupt.load(SeqCst));
                    } else {
                        assert_eq!(id, 3);
                        assert!(!p.interrupt.load(SeqCst));
                    }
                    Ok(transcript(s))
                })
            },
        )
        .unwrap();
        thread::scope(|scope| {
            let daemon = scope.spawn(|| {
                let mut first = true;
                let running = running;
                runtime::run(
                    Mode::Daemon,
                    &stop,
                    stats(),
                    || Ok(worker),
                    |live, lifecycle| {
                        lifecycle.daemon_sessions(live, requests, |live, lifecycle| {
                            lifecycle.ready();
                            if first {
                                first = false;
                                live.submit(done(1))?;
                                assert_eq!(
                                    running.recv_timeout(Duration::from_secs(5)).unwrap(),
                                    1
                                );
                                live.submit(done(2))?;
                                until_pause(live, lifecycle).map_err(Into::into)
                            } else {
                                // The old inference is still blocked and the queue has one slot.
                                live.submit(done(3))?;
                                release.send(()).unwrap();
                                assert_eq!(
                                    running.recv_timeout(Duration::from_secs(5)).unwrap(),
                                    3
                                );
                                stop.store(true, Relaxed);
                                Ok(())
                            }
                        })
                    },
                    &mut output,
                    |line| log.send(line.to_owned()).unwrap(),
                )
            });
            control.pause().unwrap();
            control.resume().unwrap();
            daemon.join().unwrap().unwrap();
        });
        assert!(output.is_empty());
        let log = messages.try_iter().collect::<Vec<_>>().join("\n");
        assert!(!log.contains("id=1 inference"), "{log}");
        assert!(log.contains("id=3 inference="), "{log}");
        assert!(log.contains("discarded=2"), "{log}");
    }

    #[test]
    fn failed_microphone_stop_never_acknowledges_paused() {
        let (control, requests) = runtime::controls();
        let stop = AtomicBool::new(false);
        let (log, messages) = channel();
        thread::scope(|scope| {
            let daemon = scope.spawn(|| {
                runtime::run(
                    Mode::Daemon,
                    &stop,
                    stats(),
                    backend,
                    |live, lifecycle| {
                        lifecycle.daemon_sessions(live, requests, |live, lifecycle| {
                            lifecycle.ready();
                            until_pause(live, lifecycle)?;
                            Err("cannot stop pipeline".into())
                        })
                    },
                    io::sink(),
                    |line| log.send(line.to_owned()).unwrap(),
                )
            });
            assert!(
                control
                    .pause()
                    .unwrap_err()
                    .contains("cannot stop pipeline")
            );
            assert_eq!(daemon.join().unwrap().unwrap_err(), "cannot stop pipeline");
        });
        assert!(!messages.try_iter().any(|line| line == "state=Paused"));
    }
}
