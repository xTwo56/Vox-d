mod config;

use config::Options;
use gst::prelude::*;
use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use voxd::{
    asr::{
        self,
        worker::{Capacity, Live, Worker},
    },
    chunk::CHUNK_SAMPLES,
    pipeline::{self, AudioPipeline, Delivery},
    segmentation::{CaptureEnd, CompletedSegment, Config, Segmenter, Termination},
    vad::{Detector, Sensitivity},
};

static STOP: AtomicBool = AtomicBool::new(false);

// A state transition, a native server call or a full diagnostic pipe can
// block the CLI thread. Keep the last-resort deadline independent of it.
pub fn run(command: &OsStr, args: impl Iterator<Item = OsString>) -> ExitCode {
    super::report_result(Options::parse(args).and_then(|options| run_audio(command, options)))
}

pub fn listen(
    args: impl Iterator<Item = OsString>,
    path: std::path::PathBuf,
    config: asr::Config,
) -> Result<(), String> {
    let options = Options::parse(args)?;
    let drain = config::drain(|key| std::env::var_os(key))?;
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed)).map_err(|e| e.to_string())?;
    let worker = Worker::start(path, config, Capacity::default())
        .map_err(|e| format!("ASR startup failed: {e:?}"))?;
    if STOP.load(Ordering::Relaxed) {
        return worker
            .shutdown(drop)
            .map_err(|e| format!("ASR shutdown: {e:?}"));
    }
    writeln!(io::stderr(), "ASR ready").map_err(|e| e.to_string())?;
    // The standalone capture watchdog exits the process on a stall. Live
    // transcription must instead cancel cooperatively and join its threads.
    worker.listen_with(
        drain,
        |live| execute(OsStr::new("listen"), options, &|| {}, Some(live)),
        io::stdout(),
        |message| {
            let _ = writeln!(io::stderr(), "{message}");
        },
    )
}

// Scope the capture watchdog to audio I/O. Model loading and draining can
// legitimately take longer than the capture stall and shutdown deadlines.
fn run_audio(command: &OsStr, options: Options) -> Result<(), String> {
    let (heartbeat, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut last = Instant::now();
        let mut stopping = None;
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(()) => last = Instant::now(),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
            if STOP.load(Ordering::Relaxed) {
                stopping.get_or_insert_with(Instant::now);
            }
            if last.elapsed() > Duration::from_secs(8)
                || stopping.is_some_and(|t: Instant| t.elapsed() > Duration::from_secs(3))
            {
                std::process::exit(124);
            }
        }
    });
    execute(
        command,
        options,
        &|| {
            let _ = heartbeat.try_send(());
        },
        None,
    )
}

fn execute(
    command: &OsStr,
    options: Options,
    heartbeat: &dyn Fn(),
    live: Option<&mut Live<'_>>,
) -> Result<(), String> {
    let (sensitivity, segmentation) = if command == "capture" || live.is_some() {
        let mode = std::env::var_os("VOXD_VAD_MODE");
        let sensitivity = match mode {
            None => Sensitivity::default(),
            Some(mode) => mode
                .to_str()
                .and_then(|mode| mode.parse::<u8>().ok())
                .and_then(|mode| Sensitivity::try_from(mode).ok())
                .ok_or("VOXD_VAD_MODE must be 0, 1, 2, or 3")?,
        };
        let segmentation = config::segmentation(|key| std::env::var_os(key))?;
        if live.is_none() {
            ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))
                .map_err(|e| e.to_string())?;
        }
        (sensitivity, segmentation)
    } else {
        (Sensitivity::default(), Config::default())
    };
    gst::init().map_err(|e| format!("GStreamer initialization failed: {e}"))?;
    if gst::version() < (1, 28, 0, 0) {
        return Err("Vox-d requires GStreamer 1.28 or newer".into());
    }
    let devices = Inputs::open()?;
    let inputs = devices.microphones();
    if command == "devices" {
        return list(&inputs).map_err(|e| e.to_string());
    }
    let mic = select(&inputs, options.device.as_deref())?;
    let requested = options.overrides.caps()?;
    if mic
        .caps
        .as_ref()
        .is_some_and(|caps| !caps.can_intersect(&requested))
    {
        return Err(format!("pulse:{} does not advertise {requested}", mic.id));
    }
    let source = pipeline::element("pulsesrc")?;
    source.set_property("device", &mic.id);
    source.set_property("buffer-time", 40_000i64);
    source.set_property("latency-time", 10_000i64);
    let stream = AudioPipeline::new(source.clone(), &requested)?;
    let diagnostics: &mut dyn Write = if live.is_some() {
        &mut io::stderr()
    } else {
        &mut io::stdout()
    };
    writeln!(
        diagnostics,
        "Selected input: {} (pulse:{})\nRequested source: {requested}\nCanonical downstream: {}",
        mic.name,
        mic.id,
        pipeline::canonical()
    )
    .map_err(|e| e.to_string())?;
    if command == "config" {
        return writeln!(
            io::stdout(),
            "Negotiated source: unavailable until capture starts"
        )
        .map_err(|e| e.to_string());
    }
    capture(
        stream,
        &source,
        &devices.0.bus(),
        &mic.id,
        heartbeat,
        (sensitivity, segmentation),
        Session { live, diagnostics },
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
    fn open() -> Result<Self, String> {
        let provider = gst::DeviceProviderFactory::by_name("pulsedeviceprovider")
            .ok_or("missing pulsedeviceprovider. Install gstreamer1-plugins-good")?;
        provider.start().map_err(|e| {
            format!("cannot enumerate Pulse inputs: {e}. Check pipewire-pulse and the user session")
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

fn select<'a>(inputs: &'a [Microphone], id: Option<&str>) -> Result<&'a Microphone, String> {
    let mut matches = inputs
        .iter()
        .filter(|m| id.map_or(m.default, |s| m.id == s));
    let key = id.unwrap_or("system default");
    let mic = matches.next().ok_or_else(|| {
        format!(
            "no eligible microphone for {key}. Run `voxd devices` and select --device pulse:<name>"
        )
    })?;
    if matches.next().is_some() {
        return Err(format!("ambiguous input {key}. Select a unique Pulse ID"));
    }
    Ok(mic)
}

fn list(inputs: &[Microphone]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Audio backend: GStreamer PulseAudio (PipeWire compatible)"
    )?;
    if inputs.is_empty() {
        writeln!(out, "No eligible microphones found.")?;
    }
    for m in inputs {
        writeln!(
            out,
            "- {} (ID: pulse:{}){} | advertised caps: {}",
            m.name,
            m.id,
            if m.default { " [default]" } else { "" },
            m.caps
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "unavailable".into())
        )?;
    }
    Ok(())
}

struct Session<'a, 'b> {
    live: Option<&'a mut Live<'b>>,
    diagnostics: &'a mut dyn Write,
}

impl Session<'_, '_> {
    fn complete(
        &mut self,
        completed: CompletedSegment,
        stats: &mut Option<SegmentStats>,
    ) -> Result<(), String> {
        if let Some(stats) = stats {
            stats.observe(&completed);
        }
        if let Some(live) = &mut self.live {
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
    (sensitivity, segmentation): (Sensitivity, Config),
    mut session: Session<'_, '_>,
) -> Result<(), String> {
    heartbeat();
    let start = Instant::now();
    let mut detector = Detector::new(sensitivity);
    let mut vad_stats = (std::env::var_os("VOXD_VAD_STATS").as_deref() == Some(OsStr::new("1")))
        .then(VadStats::default);
    let mut segmenter = Segmenter::new(segmentation);
    let mut segment_stats = (std::env::var_os("VOXD_SEGMENT_STATS").as_deref()
        == Some(OsStr::new("1")))
    .then(SegmentStats::default);
    let mut last = start;
    let mut report = start;
    let mut shutdown = None;
    let mut last_pts = None;
    let mut levels = (std::env::var_os("VOXD_AUDIO_LEVELS").as_deref() == Some(OsStr::new("1")))
        .then(AudioLevels::default);
    let result = (|| -> Result<CaptureEnd, String> {
        stream.start()?;
        loop {
            if let Some(live) = &session.live {
                live.check()?;
            }
            if STOP.load(Ordering::Relaxed) && shutdown.is_none() {
                shutdown = Some(Instant::now());
                stream.finish()?;
            }
            if shutdown.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
                return Err("EOS drain timed out".into());
            }
            for msg in devices.iter().take(64) {
                if let gst::MessageView::DeviceRemoved(m) = msg.view() {
                    let removed = m.device();
                    if removed.has_classes("Audio/Source")
                        && removed.property::<String>("internal-name") == id
                    {
                        return Err(format!("microphone disconnected: pulse:{id}"));
                    }
                }
            }
            match stream.poll()? {
                Delivery::Audio(chunk) => {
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
                    if let Some(levels) = &mut levels {
                        levels.observe(&chunk.samples);
                    }
                    if chunk.sequence == 0 {
                        let caps = stream.source_caps().ok_or("no negotiated source caps")?;
                        check_route(source, id)?;
                        let buffer = source.property::<i64>("actual-buffer-time");
                        let period = source.property::<i64>("actual-latency-time");
                        writeln!(
                            session.diagnostics,
                            "Negotiated source: {caps}\nVerified downstream: {}\n\
                         startup_ms={} source_buffer_us={buffer} source_period_us={period}",
                            pipeline::canonical(),
                            start.elapsed().as_millis()
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    if let Some(completed) = segmenter.push(classified) {
                        session.complete(completed, &mut segment_stats)?;
                    }
                }
                Delivery::End => {
                    return Ok(if shutdown.is_some() {
                        CaptureEnd::Shutdown
                    } else {
                        CaptureEnd::EndOfStream
                    });
                }
                Delivery::Pending if last.elapsed() > Duration::from_secs(5) => {
                    return Err("no complete audio for five seconds".into());
                }
                Delivery::Pending => (),
            }
            if report.elapsed() >= Duration::from_secs(1) {
                check_route(source, id)?;
                let mut line = stats(
                    &stream,
                    "Capture",
                    last_pts,
                    levels.as_mut().map(std::mem::take),
                    vad_stats.as_mut().map(std::mem::take),
                );
                if let Some(stats) = &segment_stats {
                    stats.append(&mut line, &segmenter);
                }
                writeln!(session.diagnostics, "{line}").map_err(|e| e.to_string())?;
                heartbeat();
                report = Instant::now();
            }
        }
    })();
    let reason = result.as_ref().copied().unwrap_or(CaptureEnd::Failure);
    let flushed = segmenter
        .end_capture(reason)
        .map(|completed| session.complete(completed, &mut segment_stats))
        .transpose();

    let mut totals = stats(
        &stream,
        "Final",
        last_pts,
        levels.as_mut().map(std::mem::take),
        vad_stats,
    );
    if let Some(stats) = &segment_stats {
        stats.append(&mut totals, &segmenter);
    }
    let shutdown_started = shutdown.unwrap_or_else(Instant::now);
    let stopped = stream.stop();
    let reported = if result.is_ok() || segment_stats.is_some() {
        writeln!(
            session.diagnostics,
            "{totals}\nshutdown_ms={}",
            shutdown_started.elapsed().as_millis()
        )
        .map_err(|e| e.to_string())
    } else {
        Ok(())
    };
    let end = result?;
    flushed?;
    if end == CaptureEnd::EndOfStream {
        return Err("microphone source ended unexpectedly".into());
    }
    stopped.and(reported)
}

fn check_route(source: &gst::Element, id: &str) -> Result<(), String> {
    let current = source.property::<Option<String>>("current-device");
    if current.as_deref().is_some_and(|s| !s.is_empty() && s != id) {
        return Err(format!(
            "microphone rerouted from pulse:{id} to {current:?}"
        ));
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

#[derive(Default)]
struct VadStats {
    speech: u64,
    non_speech: u64,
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
    fn source_overrides_are_constraints_without_invented_defaults() {
        gst::init().unwrap();
        let parse = |args: &[&str]| Options::parse(args.iter().map(OsString::from)).unwrap();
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
        let caps = options.overrides.caps().unwrap();
        let s = caps.structure(0).unwrap();
        assert_eq!(s.get::<i32>("channels").unwrap(), 2);
        assert_eq!(s.get::<i32>("rate").unwrap(), 48000);
        assert_eq!(s.get::<String>("format").unwrap(), "F32LE");
        let partial = parse(&["--channels", "1"]).overrides.caps().unwrap();
        assert!(!partial.structure(0).unwrap().has_field("rate"));
        assert!(
            parse(&["--sample-rate", "4294967295"])
                .overrides
                .caps()
                .is_err()
        );
    }
}
