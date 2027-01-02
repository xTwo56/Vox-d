use crate::config::{Asr, Audio, InferenceWorker, Processing, Source, Watchdog};
use crate::output::{Level, Output};
use crate::presentation::{Listen, REFRESH, Reading, Status};
use gst::prelude::*;
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use voxd::{
    asr::worker::{Live, Worker},
    chunk::CHUNK_SAMPLES,
    pipeline::{self, AudioPipeline, CaptureError, Delivery},
    runtime::{self, Lifecycle, Mode},
    segmentation::{CaptureEnd, CompletedSegment, Segmenter, Termination},
    vad::Detector,
};

pub fn continuous(
    mode: Mode,
    source: Source,
    asr: Asr,
    settings: InferenceWorker,
    processing: Processing,
    output: Output,
) -> Result<(), String> {
    let stop = runtime::install_stop_handler()?;
    // The guard outlives the capture session and both ASR thread joins.
    let (transport, requests) = match mode {
        Mode::Daemon => {
            let (server, mut requests) = voxd::ipc::Server::start(stop.clone())?;
            requests.watch_sleep();
            (Some(server), Some(requests))
        }
        Mode::Listen => (None, None),
    };
    let mut drain = settings.drain;
    if mode == Mode::Daemon {
        drain.stats = output.enabled(Level::Verbose);
        output.diagnostic(
            Level::Debug,
            format_args!(
                "ASR queues: {} requests / {} results; drain timeout {:?}",
                settings.capacity.requests, settings.capacity.results, drain.timeout
            ),
        );
    } else {
        drain.stats |= output.enabled(Level::Debug);
        output.try_diagnostic(
            Level::Verbose,
            format_args!(
                "Model       {}\nDecoder     {}",
                asr.model.display(),
                asr.decoding
            ),
        )?;
        output.try_diagnostic(
            Level::Debug,
            format_args!(
                "ASR capacity  {} requests / {} results",
                settings.capacity.requests, settings.capacity.results
            ),
        )?;
    }
    runtime::run_reporting(
        (mode, transport),
        &stop,
        drain,
        || {
            Worker::start(asr.model, asr.decoding, settings.capacity)
                .map_err(|e| format!("ASR startup failed: {e:?}"))
        },
        |live, lifecycle| {
            if mode == Mode::Daemon {
                output.try_diagnostic(Level::Verbose, format_args!("ASR ready"))?;
            }
            let audio = Audio::Capture(source, processing);
            let capture = |live: &mut Live<'_>, lifecycle: &mut Lifecycle<'_>| {
                execute(&audio, output, &stop, &|| {}, Some((live, lifecycle)))
            };
            match mode {
                Mode::Listen => capture(live, lifecycle).map_err(String::from),
                Mode::Daemon => {
                    lifecycle.daemon_sessions(live, requests.expect("daemon controls"), capture)
                }
            }
        },
        Listen::new(output),
        |kind, message| {
            if mode == Mode::Daemon {
                output.daemon_report(kind, message);
            } else {
                output.report(kind, message);
            }
        },
    )
}

// Scope the watchdog to standalone audio I/O.
pub fn run(audio: Audio, watchdog: Watchdog, output: Output) -> Result<(), String> {
    let stop = if matches!(audio, Audio::Capture(..)) {
        runtime::install_stop_handler()?
    } else {
        Arc::new(AtomicBool::new(false))
    };
    let watchdog_stop = Arc::clone(&stop);
    let (heartbeat, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut last = Instant::now();
        let mut stopping = None;
        loop {
            match rx.recv_timeout(watchdog.poll_interval) {
                Ok(()) => last = Instant::now(),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
            if watchdog_stop.load(Ordering::Relaxed) {
                stopping.get_or_insert_with(Instant::now);
            }
            if last.elapsed() > watchdog.stall_timeout
                || stopping.is_some_and(|t: Instant| t.elapsed() > watchdog.shutdown_timeout)
            {
                std::process::exit(124);
            }
        }
    });
    execute(
        &audio,
        output,
        &stop,
        &|| {
            let _ = heartbeat.try_send(());
        },
        None,
    )
    .map_err(String::from)
}

fn execute(
    audio: &Audio,
    output: Output,
    stop: &AtomicBool,
    heartbeat: &dyn Fn(),
    mut live: Option<(&mut Live<'_>, &mut Lifecycle<'_>)>,
) -> Result<(), CaptureError> {
    // Native calls can block. Check for cancellation between startup phases.
    let recovering = live.as_ref().is_some_and(|(_, state)| state.recovering());
    let daemon = live
        .as_ref()
        .is_some_and(|(_, state)| state.daemon_capture());
    let mut cancelled = || {
        stop.load(Ordering::Relaxed)
            || live
                .as_mut()
                .is_some_and(|(live, state)| state.pause_requested(live))
    };
    if cancelled() {
        return Ok(());
    }
    gst::init().map_err(|e| format!("GStreamer initialization failed: {e}"))?;
    if gst::version() < (1, 28, 0, 0) {
        return Err("Vox-d requires GStreamer 1.28 or newer".into());
    }
    if cancelled() {
        return Ok(());
    }
    if daemon {
        gst::log::set_active(false);
    }
    let devices = Inputs::open()?;
    if cancelled() {
        return Ok(());
    }
    let inputs = devices.microphones();
    if cancelled() {
        return Ok(());
    }
    let (options, processing) = match audio {
        Audio::Devices => return list(&inputs, output).map_err(|e| e.to_string().into()),
        Audio::Inspect(source) => (source, None),
        Audio::Capture(source, processing) => (source, Some(processing)),
    };
    let mic = select(&inputs, options.device.as_deref())?;
    let requested = options.overrides.caps();
    if mic
        .caps
        .as_ref()
        .is_some_and(|caps| !caps.can_intersect(&requested))
    {
        return Err(format!("pulse:{} does not advertise {requested}", mic.id).into());
    }
    let source = pipeline::element("pulsesrc")?;
    source.set_property("device", &mic.id);
    source.set_property("buffer-time", options.buffer_us);
    source.set_property("latency-time", options.latency_us);
    if cancelled() {
        return Ok(());
    }
    let mut stream = AudioPipeline::new(source.clone(), &requested)?;
    if daemon {
        stream.redact_errors();
    }
    if cancelled() {
        return Ok(());
    }
    let selected = || {
        format!(
            "Selected input: {} (pulse:{})\nRequested source: {requested}\nCanonical downstream: {}",
            mic.name,
            mic.id,
            pipeline::canonical()
        )
    };
    let Some(processing) = processing else {
        output.result(format_args!(
            "Microphone configuration\n  Input             {}\n  Requested format  {requested}\n",
            mic.name
        ))?;
        if output.enabled(Level::Verbose) {
            output.result(format_args!(
                "  Pulse ID          pulse:{}\n  Downstream format {}\n  Buffer / latency  {} / {} µs\n  Negotiated format available after capture starts\n",
                mic.id, pipeline::canonical(), options.buffer_us, options.latency_us
            ))?;
        }
        return Ok(());
    };
    if live.is_none() {
        output.try_diagnostic(
            Level::Normal,
            format_args!(
                "Microphone  {}\nAudio       {} Hz mono, signed 16-bit PCM, {} ms frames",
                mic.name,
                voxd::SAMPLE_RATE,
                CHUNK_SAMPLES * 1000 / voxd::SAMPLE_RATE as usize
            ),
        )?;
        output.try_diagnostic(
            Level::Verbose,
            format_args!(
                "Backend     GStreamer PulseAudio\nVAD         WebRTC {:?}",
                processing.sensitivity
            ),
        )?;
    } else {
        output.try_diagnostic(Level::Verbose, format_args!("Microphone  {}", mic.name))?;
    }
    if !recovering && output.enabled(Level::Debug) {
        output.try_diagnostic(Level::Debug, format_args!("{}", selected()))?;
    }
    capture(
        stream,
        &source,
        &devices.0.bus(),
        &mic.id,
        heartbeat,
        processing,
        Session { live, output, stop },
    )
}

struct Inputs(gst::DeviceProvider);
struct Microphone {
    id: String,
    name: String,
    default: bool,
    caps: Option<gst::Caps>,
}

impl Inputs {
    fn open() -> Result<Self, CaptureError> {
        let provider = gst::DeviceProviderFactory::by_name("pulsedeviceprovider")
            .ok_or("missing pulsedeviceprovider. Install gstreamer1-plugins-good")?;
        provider.start().map_err(|e| {
            CaptureError::Unavailable(format!(
                "cannot enumerate Pulse inputs: {e}. Check pipewire-pulse and the user session"
            ))
        })?;
        Ok(Self(provider))
    }

    fn microphones(&self) -> Vec<Microphone> {
        self.0
            .devices()
            .iter()
            .filter(|d| d.has_classes("Audio/Source"))
            .filter_map(|d| {
                let id = d.property::<String>("internal-name");
                let name = d.display_name().to_string();
                let properties = d.properties()?;
                let class = properties.get::<String>("device.class").unwrap_or_default();
                let node = properties.get::<String>("node.name").unwrap_or_default();
                if !microphone(&id, &name, &class) || is_monitor(&node) {
                    return None;
                }
                Some(Microphone {
                    id,
                    name,
                    default: properties.get::<bool>("is-default").unwrap_or(false),
                    caps: d.caps(),
                })
            })
            .collect()
    }
}

impl Drop for Inputs {
    fn drop(&mut self) {
        self.0.stop();
    }
}

fn microphone(id: &str, name: &str, class: &str) -> bool {
    !id.is_empty() && ![id, name, class].into_iter().any(is_monitor)
}

fn is_monitor(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    ["monitor", "loopback", "loop-back", "loop_back", "loop back"]
        .iter()
        .any(|tag| lower.contains(tag))
}

fn select<'a>(inputs: &'a [Microphone], id: Option<&str>) -> Result<&'a Microphone, CaptureError> {
    if let Some(id) = id
        && is_monitor(id)
    {
        return Err(format!("ineligible microphone: pulse:{id}").into());
    }
    let mut matches = inputs
        .iter()
        .filter(|m| id.map_or(m.default, |s| m.id == s));
    let key = id.unwrap_or("system default");
    let mic = matches.next().ok_or_else(|| {
        CaptureError::Unavailable(format!(
            "no eligible microphone for {key}. Run `voxd devices -v` and select --device pulse:<name>"
        ))
    })?;
    if matches.next().is_some() {
        return Err(format!("ambiguous input {key}. Select a unique Pulse ID").into());
    }
    Ok(mic)
}

fn list(inputs: &[Microphone], output: Output) -> io::Result<()> {
    write_devices(inputs, output, &mut output.stdout().lock())
}

fn write_devices(inputs: &[Microphone], output: Output, out: &mut impl Write) -> io::Result<()> {
    if inputs.is_empty() {
        return writeln!(out, "No eligible microphones found.");
    }
    if output.enabled(Level::Debug) {
        writeln!(out, "Backend  GStreamer PulseAudio (PipeWire compatible)")?;
    }
    for mic in inputs {
        writeln!(
            out,
            "{}{}",
            mic.name,
            if mic.default { " (default)" } else { "" }
        )?;
        if output.enabled(Level::Verbose) {
            writeln!(out, "  ID            pulse:{}", mic.id)?;
        }
        if output.enabled(Level::Debug) {
            write!(out, "  Capabilities  ")?;
            match &mic.caps {
                Some(caps) => writeln!(out, "{caps}")?,
                None => writeln!(out, "unavailable")?,
            }
        }
    }
    Ok(())
}

struct Session<'a, 'b, 'c> {
    live: Option<(&'a mut Live<'b>, &'a mut Lifecycle<'c>)>,
    output: Output,
    stop: &'a AtomicBool,
}

impl Session<'_, '_, '_> {
    fn stop_requested(&mut self) -> bool {
        match &mut self.live {
            Some((_, lifecycle)) => lifecycle.stop_requested(),
            None => self.stop.load(Ordering::Relaxed),
        }
    }

    fn complete(
        &mut self,
        completed: CompletedSegment,
        stats: &mut Option<SegmentStats>,
    ) -> Result<(), String> {
        if let Some(stats) = stats {
            stats.observe(&completed);
        }
        if let Some((live, _)) = &mut self.live {
            live.submit(completed)?;
        }
        Ok(())
    }
}

fn capture(
    mut stream: AudioPipeline,
    source: &gst::Element,
    devices: &gst::Bus,
    id: &str,
    heartbeat: &dyn Fn(),
    processing: &Processing,
    mut session: Session<'_, '_, '_>,
) -> Result<(), CaptureError> {
    let daemon = session
        .live
        .as_ref()
        .is_some_and(|(_, state)| state.daemon_capture());
    let counters = session
        .live
        .as_ref()
        .and_then(|(_, state)| state.capture_counters());
    let baseline = counters.as_ref().map(|c| c.snapshot()).unwrap_or_default();
    let publish = |stream: &AudioPipeline,
                   vad: &Option<VadStats>,
                   segments: &Option<SegmentStats>,
                   segmenter: &Segmenter| {
        if let Some(counters) = &counters {
            counters.publish(
                baseline,
                voxd::metrics::Capture {
                    chunks: stream.chunks(),
                    dropped_buffers: stream.sink().dropped(),
                    gap_chunks: stream.gaps(),
                    discontinuities: stream.discontinuities(),
                    speech_frames: vad.as_ref().map_or(0, |v| v.speech),
                    non_speech_frames: vad.as_ref().map_or(0, |v| v.non_speech),
                    segments: segments.as_ref().map_or(0, |s| s.emitted),
                    rejected_segments: segmenter.rejected(),
                    split_segments: segments.as_ref().map_or(0, |s| s.split),
                    interrupted_segments: segmenter.interrupted(),
                },
            );
        }
    };
    heartbeat();
    let start = Instant::now();
    let mut detector = Detector::new(processing.sensitivity);
    let mut segmenter = Segmenter::new(processing.segmentation);
    let output = session.output;
    let options = &processing.diagnostics;
    let enabled = output.enabled(if daemon {
        Level::Verbose
    } else {
        Level::Normal
    });
    let mut vad_stats =
        (counters.is_some() || enabled && options.vad_stats).then(VadStats::default);
    let mut previous_vad = VadStats::default();
    let mut published = start;
    let mut segment_stats =
        (counters.is_some() || enabled && options.segment_stats).then(SegmentStats::default);
    let mut levels = (enabled && options.audio_levels).then(AudioLevels::default);
    let stats_level = if options.vad_stats || options.segment_stats || options.audio_levels {
        Level::Normal
    } else {
        Level::Debug
    };
    let measure = session.live.is_none() && output.enabled(Level::Verbose);
    let mut status = None;
    let mut refreshed = None;
    let mut meter = AudioLevels::default();
    let mut total_levels = AudioLevels::default();
    let mut last = start;
    let mut report = start;
    let mut shutdown = None;
    let mut last_pts = None;
    let mut pausing = false;
    let result = (|| -> Result<CaptureEnd, CaptureError> {
        if session.stop_requested() {
            return Ok(CaptureEnd::Shutdown);
        }
        stream.start()?;
        loop {
            if let Some((live, _)) = &session.live {
                live.check()?;
            }
            if shutdown.is_none() && session.stop_requested() {
                shutdown = Some(Instant::now());
                stream.finish()?;
            }
            if shutdown.is_none()
                && let Some((live, lifecycle)) = &mut session.live
                && lifecycle.pause_requested(live)
            {
                pausing = true;
                return Ok(CaptureEnd::Shutdown);
            }
            if shutdown.is_some_and(|t| t.elapsed() > processing.eos_timeout) {
                return Err("EOS drain timed out".into());
            }
            for msg in devices.iter().take(64) {
                if let gst::MessageView::Error(_) = msg.view() {
                    return Err(pipeline::failure(&msg, daemon));
                }
                if let gst::MessageView::DeviceRemoved(m) = msg.view() {
                    let removed = m.device();
                    if removed.has_classes("Audio/Source")
                        && removed.property::<String>("internal-name") == id
                    {
                        return Err(CaptureError::Unavailable(format!(
                            "microphone disconnected: pulse:{id}"
                        )));
                    }
                }
            }
            match stream.poll()? {
                Delivery::Audio(chunk) => {
                    if daemon || chunk.sequence == 0 {
                        check_route(source, id, daemon)?;
                    }
                    let classified = detector.classify(chunk)?;
                    if let Some(stats) = &mut vad_stats {
                        if classified.speech {
                            stats.speech += 1;
                        } else {
                            stats.non_speech += 1;
                        }
                    }
                    let chunk = &classified.chunk;
                    last = Instant::now();
                    last_pts = chunk.pts;
                    if measure {
                        // Scan PCM once even when optional level statistics are enabled.
                        let mut frame = AudioLevels::default();
                        frame.observe(&chunk.samples);
                        meter.merge(&frame);
                        total_levels.merge(&frame);
                        if let Some(levels) = &mut levels {
                            levels.merge(&frame);
                        }
                    } else if let Some(levels) = &mut levels {
                        levels.observe(&chunk.samples);
                    }
                    if chunk.sequence == 0 {
                        let caps = stream.source_caps().ok_or("no negotiated source caps")?;
                        if !caps.is_fixed() {
                            return Err(format!("unfixed negotiated source caps: {caps}").into());
                        }
                        if output.enabled(Level::Debug) {
                            let buffer = source.property::<i64>("actual-buffer-time");
                            let period = source.property::<i64>("actual-latency-time");
                            output.try_diagnostic(
                                Level::Debug,
                                format_args!(
                                    "Negotiated source: {caps}\nVerified downstream: {}\n\
                                     startup_ms={} source_buffer_us={buffer} source_period_us={period}",
                                    pipeline::canonical(),
                                    start.elapsed().as_millis()
                                ),
                            )?;
                        }
                        if let Some((live, lifecycle)) = &mut session.live {
                            live.check()?;
                            lifecycle.ready();
                            if !daemon && !lifecycle.stop_requested() {
                                output.try_diagnostic(
                                    Level::Normal,
                                    format_args!("Listening... Press Ctrl+C to stop."),
                                )?;
                            }
                        } else {
                            status = Status::start(output)?;
                        }
                    }
                    if let Some(display) = &status
                        && refreshed.is_none_or(|time| last.duration_since(time) >= REFRESH)
                    {
                        let window = std::mem::take(&mut meter);
                        display.update(Reading {
                            elapsed: last.duration_since(start),
                            speech: classified.speech,
                            rms: window.reading().map(|(rms, _)| rms),
                            queued: stream.sink().current_level_buffers(),
                            dropped: stream.sink().dropped(),
                            gaps: stream.gaps(),
                            discontinuities: stream.discontinuities(),
                            chunks: stream.chunks(),
                            pts: last_pts,
                        });
                        refreshed = Some(last);
                    }
                    if let Some(completed) = segmenter.push(classified) {
                        session.complete(completed, &mut segment_stats)?;
                    }
                }
                Delivery::End if daemon && shutdown.is_none() => {
                    return Err(CaptureError::Unavailable(
                        "microphone source ended unexpectedly".into(),
                    ));
                }
                Delivery::End => {
                    return Ok(if shutdown.is_some() {
                        CaptureEnd::Shutdown
                    } else {
                        CaptureEnd::EndOfStream
                    });
                }
                Delivery::Pending if last.elapsed() > processing.audio_timeout => {
                    return Err(CaptureError::Unavailable(format!(
                        "no complete audio for {:?}",
                        processing.audio_timeout
                    )));
                }
                Delivery::Pending => (),
            }
            if counters.is_some() && published.elapsed() >= REFRESH {
                publish(&stream, &vad_stats, &segment_stats, &segmenter);
                published = Instant::now();
            }
            if report.elapsed() >= processing.diagnostics.interval {
                if !daemon {
                    check_route(source, id, false)?;
                }
                if status.is_none() && output.enabled(stats_level) {
                    let mut line = stats(
                        &stream,
                        "Capture",
                        last_pts,
                        levels.as_mut().map(std::mem::take),
                        options
                            .vad_stats
                            .then(|| vad_stats.as_ref().map(|vad| previous_vad.delta(vad)))
                            .flatten(),
                    );
                    if options.segment_stats
                        && let Some(stats) = &segment_stats
                    {
                        stats.append(&mut line, &segmenter);
                    }
                    output.try_diagnostic(stats_level, format_args!("{line}"))?;
                }
                heartbeat();
                report = Instant::now();
            }
        }
    })();
    if pausing {
        // Drop the segmenter, detector and pipeline with all buffered audio.
        // The runtime acknowledges only after execute also drops the provider.
        publish(&stream, &vad_stats, &segment_stats, &segmenter);
        return stream.stop().map_err(Into::into);
    }
    if daemon && let Err(CaptureError::Unavailable(error)) = &result {
        // Never turn a disconnected stream's partial speech into a request.
        publish(&stream, &vad_stats, &segment_stats, &segmenter);
        if let Err(cleanup) = stream.stop() {
            return Err(format!("{error}, {cleanup}").into());
        }
        return Err(CaptureError::Unavailable(error.clone()));
    }
    let result = result.map_err(String::from);
    let reason = result.as_ref().copied().unwrap_or(CaptureEnd::Failure);
    let flushed = segmenter
        .end_capture(reason)
        .map(|completed| session.complete(completed, &mut segment_stats))
        .transpose();

    publish(&stream, &vad_stats, &segment_stats, &segmenter);
    let summary_level = if daemon { Level::Verbose } else { stats_level };
    let totals = output.enabled(summary_level).then(|| {
        let mut totals = stats(
            &stream,
            "Final",
            last_pts,
            levels.as_mut().map(std::mem::take),
            if options.vad_stats {
                vad_stats.as_ref().map(|vad| previous_vad.delta(vad))
            } else {
                None
            },
        );
        if options.segment_stats
            && let Some(stats) = &segment_stats
        {
            stats.append(&mut totals, &segmenter);
        }
        totals
    });
    let elapsed = start.elapsed();
    let dropped = measure.then(|| stream.sink().dropped());
    let shutdown_started = shutdown.unwrap_or_else(Instant::now);
    let stopped = stream.stop();
    let shutdown_ms = shutdown_started.elapsed().as_millis();
    drop(status);
    if let Some(dropped) = dropped {
        output.diagnostic(
            Level::Verbose,
            format_args!(
                "Capture ended  {:.2} s elapsed, {:.2} s of audio, {} dropped buffers, {}",
                elapsed.as_secs_f64(),
                stream.chunks() as f64 * CHUNK_SAMPLES as f64 / voxd::SAMPLE_RATE as f64,
                dropped,
                crate::presentation::meter(total_levels.reading().map(|(rms, _)| rms))
            ),
        );
    }
    let reported = if let Some(totals) = totals
        && (result.is_ok() || enabled && options.segment_stats)
    {
        output.try_diagnostic(
            summary_level,
            format_args!("{totals}\nshutdown_ms={shutdown_ms}"),
        )
    } else {
        Ok(())
    };
    capture_outcome(result, flushed.map(drop), stopped, reported).map_err(Into::into)
}

fn capture_outcome(
    result: Result<CaptureEnd, String>,
    flushed: Result<(), String>,
    stopped: Result<(), String>,
    reported: Result<(), String>,
) -> Result<(), String> {
    let capture = match result {
        Ok(CaptureEnd::EndOfStream) => Err("microphone source ended unexpectedly".into()),
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    };
    let errors: Vec<_> = [capture, flushed, stopped, reported]
        .into_iter()
        .filter_map(Result::err)
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(", "))
    }
}

fn check_route(source: &gst::Element, id: &str, strict: bool) -> Result<(), CaptureError> {
    let current = source.property::<Option<String>>("current-device");
    if strict && current.as_deref().is_none_or(str::is_empty) {
        return Err(CaptureError::Unavailable(format!(
            "cannot verify route to pulse:{id}"
        )));
    }
    if current.as_deref().is_some_and(|s| !s.is_empty() && s != id) {
        return Err(CaptureError::Unavailable(format!(
            "microphone rerouted from pulse:{id} to {current:?}"
        )));
    }
    Ok(())
}

#[derive(Default)]
struct AudioLevels {
    samples: u64,
    sum_squares: f64,
    peak: u16,
}

impl AudioLevels {
    fn merge(&mut self, window: &Self) {
        self.samples += window.samples;
        self.sum_squares += window.sum_squares;
        self.peak = self.peak.max(window.peak);
    }

    fn observe(&mut self, samples: &[i16]) {
        self.samples += samples.len() as u64;
        for &sample in samples {
            let amplitude = f64::from(sample);
            self.sum_squares += amplitude * amplitude;
            self.peak = self.peak.max(sample.unsigned_abs());
        }
    }

    fn reading(&self) -> Option<(f64, f64)> {
        (self.samples != 0).then(|| {
            let rms = (self.sum_squares / self.samples as f64).sqrt();
            (rms / 32768.0, f64::from(self.peak) / 32768.0)
        })
    }
}

#[derive(Clone, Copy, Default)]
struct VadStats {
    speech: u64,
    non_speech: u64,
}

impl VadStats {
    fn delta(&mut self, current: &Self) -> Self {
        let previous = std::mem::replace(self, *current);
        Self {
            speech: current.speech - previous.speech,
            non_speech: current.non_speech - previous.non_speech,
        }
    }
}

#[derive(Default)]
struct SegmentStats {
    emitted: u64,
    split: u64,
    latest: Option<SegmentMetadata>,
}

struct SegmentMetadata {
    reason: Termination,
    start: Duration,
    end: Duration,
    duration: Duration,
    start_pts: Option<Duration>,
    frames: usize,
    speech_frames: usize,
    continuation: bool,
}

impl SegmentStats {
    fn observe(&mut self, completed: &CompletedSegment) {
        let CompletedSegment { segment, reason } = completed;
        let reason = *reason;
        self.emitted += 1;
        self.split += u64::from(reason == Termination::MaxDuration);
        self.latest = Some(SegmentMetadata {
            reason,
            start: segment.start(),
            end: segment.end(),
            duration: segment.duration(),
            start_pts: segment.frames()[0].chunk.pts,
            frames: segment.frames().len(),
            speech_frames: segment.speech_frames(),
            continuation: segment.is_continuation(),
        });
    }

    fn append(&self, line: &mut String, segmenter: &Segmenter) {
        use std::fmt::Write as _;
        let _ = write!(
            line,
            " segments_emitted={} segments_rejected={} segments_split={} segments_interrupted={} segment_active_ms={}",
            self.emitted,
            segmenter.rejected(),
            self.split,
            segmenter.interrupted(),
            segmenter.active_duration().as_millis(),
        );
        if let Some(last) = &self.latest {
            let _ = write!(
                line,
                " segment_last_reason={:?} segment_last_start_ms={} segment_last_end_ms={} \
                 segment_last_duration_ms={} segment_last_start_pts={:?} segment_last_frames={} \
                 segment_last_speech_frames={} segment_last_continuation={}",
                last.reason,
                last.start.as_millis(),
                last.end.as_millis(),
                last.duration.as_millis(),
                last.start_pts,
                last.frames,
                last.speech_frames,
                last.continuation,
            );
        }
    }
}

fn stats(
    stream: &AudioPipeline,
    label: &str,
    pts: Option<Duration>,
    levels: Option<AudioLevels>,
    vad_stats: Option<VadStats>,
) -> String {
    let sink = stream.sink();
    let chunks = stream.chunks();
    let mut report = format!(
        "{label}: sink_in={} received_buffers={} received_frames={} chunks={chunks} \
         audio_ms={} queued={} dropped_buffers={} gap_buffers={} discontinuities={} \
         last_pts={pts:?} upstream_loss=unknown",
        sink.get_in(),
        sink.out(),
        chunks * CHUNK_SAMPLES as u64,
        chunks * 20,
        sink.current_level_buffers(),
        sink.dropped(),
        stream.gaps(),
        stream.discontinuities()
    );
    if let Some(levels) = levels {
        use std::fmt::Write as _;
        if let Some((rms, peak)) = levels.reading() {
            let _ = write!(
                report,
                " level_samples={} rms={rms:.6} peak={peak:.6}",
                levels.samples
            );
        } else {
            report.push_str(" level_samples=0 rms=unavailable peak=unavailable");
        }
    }
    if let Some(vad) = vad_stats {
        use std::fmt::Write as _;
        let _ = write!(
            report,
            " vad_speech={} vad_non_speech={}",
            vad.speech, vad.non_speech
        );
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn daemon_bus_errors_keep_recovery_category_and_redact_details() {
        gst::init().unwrap();
        let msg = gst::message::Error::builder(gst::ResourceError::Read, "private samples")
            .debug("private transcript")
            .build();
        let err = pipeline::failure(&msg, true);
        assert!(matches!(err, CaptureError::Unavailable(_)));
        assert!(!String::from(err).contains("private"));
        assert!(String::from(pipeline::failure(&msg, false)).contains("private transcript"));
    }

    #[test]
    fn device_list_adds_ids_and_capabilities_at_each_level() {
        gst::init().unwrap();
        let mut inputs = [mic("usb", true), mic("laptop", false)];
        inputs[1].name = "Laptop microphone".into();
        inputs[0].caps = Some(gst::Caps::new_empty_simple("audio/x-raw"));
        for (flags, expected) in [
            (vec![], "USB Mic (default)\nLaptop microphone\n"),
            (vec!["-q"], "USB Mic (default)\nLaptop microphone\n"),
            (
                vec!["-v"],
                "USB Mic (default)\n  ID            pulse:usb\nLaptop microphone\n  ID            pulse:laptop\n",
            ),
            (
                vec!["-vv"],
                "Backend  GStreamer PulseAudio (PipeWire compatible)\nUSB Mic (default)\n  ID            pulse:usb\n  Capabilities  audio/x-raw\nLaptop microphone\n  ID            pulse:laptop\n  Capabilities  unavailable\n",
            ),
        ] {
            let (output, parsed) = Output::parse(flags.into_iter().map(OsString::from));
            assert!(parsed.unwrap().is_empty());
            let mut written = Vec::new();
            write_devices(&inputs, output, &mut written).unwrap();
            assert_eq!(written, expected.as_bytes());
        }
    }

    #[test]
    fn cleanup_errors_follow_the_original_capture_failure() {
        let error = capture_outcome(
            Err("lost device".into()),
            Err("flush failed".into()),
            Err("stop failed".into()),
            Err("report failed".into()),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "lost device, flush failed, stop failed, report failed"
        );
        assert_eq!(
            capture_outcome(
                Ok(CaptureEnd::Shutdown),
                Ok(()),
                Err("stop failed".into()),
                Ok(())
            ),
            Err("stop failed".into()),
        );
        assert_eq!(
            capture_outcome(
                Ok(CaptureEnd::EndOfStream),
                Err("flush failed".into()),
                Ok(()),
                Ok(())
            )
            .unwrap_err(),
            "microphone source ended unexpectedly, flush failed"
        );
    }

    #[test]
    fn levels_aggregate_samples_and_reset_between_reports() {
        let mut levels = AudioLevels::default();
        assert_eq!(levels.reading(), None);
        levels.observe(&[0, 0]);
        assert_eq!(levels.reading(), Some((0.0, 0.0)));
        levels.observe(&[i16::MIN, 0]);
        assert_eq!(std::mem::take(&mut levels).reading(), Some((0.5, 1.0)));
        assert_eq!(levels.reading(), None);
    }

    fn mic(id: &str, default: bool) -> Microphone {
        Microphone {
            id: id.into(),
            name: "USB Mic".into(),
            default,
            caps: None,
        }
    }

    #[test]
    fn exclude_monitors_and_loopbacks_even_for_explicit_ids() {
        assert!(microphone("alsa_input.usb", "USB Mic", "sound"));
        assert!(!microphone("speaker.monitor", "HDMI", ""));
        assert!(!microphone("virtual", "Monitor of Speakers", ""));
        assert!(!microphone("virtual", "Default", "monitor"));
        assert!(!microphone(
            "alsa_input.platform-snd_aloop.0.Loopback",
            "USB",
            ""
        ));
        assert!(!microphone("", "unknown", ""));
    }

    #[test]
    fn selection_requires_a_unique_id_or_an_explicit_default() {
        let inputs = [mic("a", false), mic("b", true)];
        assert_eq!(select(&inputs, None).unwrap().id, "b");
        assert_eq!(select(&inputs, Some("a")).unwrap().id, "a");
        assert!(select(&inputs[..1], None).is_err());
        assert!(select(&inputs, Some("missing")).is_err());
        assert!(select(&[mic("a", true), mic("a", true)], Some("a")).is_err());
        assert!(select(&[], None).is_err());
    }

    #[test]
    fn reacquisition_pins_explicit_id_and_resolves_new_default() {
        let initial = [mic("usb", true), mic("laptop", false)];
        let unplugged = [mic("laptop", true)];
        let reconnected = [mic("laptop", true), mic("usb", false)];
        assert_eq!(select(&initial, None).unwrap().id, "usb");
        assert!(matches!(
            select(&unplugged, Some("usb")),
            Err(CaptureError::Unavailable(_))
        ));
        assert_eq!(select(&unplugged, None).unwrap().id, "laptop");
        assert_eq!(select(&reconnected, Some("usb")).unwrap().id, "usb");
        assert_eq!(select(&reconnected, None).unwrap().id, "laptop");
        assert!(matches!(
            select(&[], Some("speaker.monitor")),
            Err(CaptureError::Fatal(_))
        ));
        assert!(matches!(
            select(&[mic("a", true), mic("b", true)], None),
            Err(CaptureError::Fatal(_))
        ));
    }

    #[test]
    fn bus_classification_uses_error_domain_instead_of_message_text() {
        gst::init().unwrap();
        for kind in [
            gst::ResourceError::Busy,
            gst::ResourceError::Read,
            gst::ResourceError::OpenRead,
        ] {
            let msg = gst::message::Error::new(kind, "same message");
            assert!(matches!(
                pipeline::failure(&msg, false),
                CaptureError::Unavailable(_)
            ));
        }
        for msg in [
            gst::message::Error::new(gst::ResourceError::NotAuthorized, "same message"),
            gst::message::Error::new(gst::ResourceError::Settings, "same message"),
            gst::message::Error::new(gst::CoreError::Negotiation, "same message"),
            gst::message::Error::new(gst::StreamError::Format, "same message"),
        ] {
            assert!(matches!(
                pipeline::failure(&msg, false),
                CaptureError::Fatal(_)
            ));
        }
    }

    #[test]
    fn source_overrides_are_constraints_without_invented_defaults() {
        gst::init().unwrap();
        let parse = |args: &[&str]| Source::parse(args.iter().map(OsString::from)).unwrap();
        let options = parse(&[
            "--device",
            "pulse:usb",
            "--sample-rate",
            "48000",
            "--channels",
            "2",
            "--sample-format",
            "f32",
        ]);
        assert_eq!(options.device.as_deref(), Some("usb"));
        let caps = options.overrides.caps();
        let s = caps.structure(0).unwrap();
        assert_eq!(s.get::<i32>("channels").unwrap(), 2);
        assert_eq!(s.get::<i32>("rate").unwrap(), 48000);
        assert_eq!(s.get::<String>("format").unwrap(), "F32LE");
        let partial = parse(&["--channels", "1"]).overrides.caps();
        assert!(!partial.structure(0).unwrap().has_field("rate"));
        assert!(
            Source::parse(
                ["--sample-rate", "4294967295"]
                    .map(OsString::from)
                    .into_iter()
            )
            .is_err()
        );
    }
}
