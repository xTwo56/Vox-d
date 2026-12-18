mod config;

use config::Options;
use gst::prelude::*;
use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};
use voxd::{
    chunk::CHUNK_SAMPLES,
    pipeline::{self, AudioPipeline, Delivery},
};

static STOP: AtomicBool = AtomicBool::new(false);

// A state transition, a native server call or a full diagnostic pipe can
// block the CLI thread. Keep the last-resort deadline independent of it.
pub fn run(command: &OsStr, args: impl Iterator<Item = OsString>) -> ExitCode {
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
    super::report_result(execute(command, args, &heartbeat))
}

fn execute(
    command: &OsStr,
    args: impl Iterator<Item = OsString>,
    heartbeat: &SyncSender<()>,
) -> Result<(), String> {
    let options = Options::parse(args)?;
    if command == "capture" {
        ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed)).map_err(|e| e.to_string())?;
    }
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
    writeln!(
        io::stdout(),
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
    capture(stream, &source, &devices.0.bus(), &mic.id, heartbeat)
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

fn capture(
    mut stream: AudioPipeline,
    source: &gst::Element,
    devices: &gst::Bus,
    id: &str,
    heartbeat: &SyncSender<()>,
) -> Result<(), String> {
    let _ = heartbeat.try_send(());
    let start = Instant::now();
    stream.start()?;
    let mut last = start;
    let mut report = start;
    let mut shutdown = None;
    let mut last_pts = None;
    loop {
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
                last = Instant::now();
                last_pts = chunk.pts;
                if chunk.sequence == 0 {
                    let caps = stream.source_caps().ok_or("no negotiated source caps")?;
                    check_route(source, id)?;
                    let buffer = source.property::<i64>("actual-buffer-time");
                    let period = source.property::<i64>("actual-latency-time");
                    writeln!(
                        io::stdout(),
                        "Negotiated source: {caps}\nVerified downstream: {}\n\
                         startup_ms={} source_buffer_us={buffer} source_period_us={period}",
                        pipeline::canonical(),
                        start.elapsed().as_millis()
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            Delivery::End if shutdown.is_some() => break,
            Delivery::End => return Err("microphone source ended unexpectedly".into()),
            Delivery::Pending if last.elapsed() > Duration::from_secs(5) => {
                return Err("no complete audio for five seconds".into());
            }
            Delivery::Pending => (),
        }
        if report.elapsed() >= Duration::from_secs(1) {
            check_route(source, id)?;
            writeln!(io::stdout(), "{}", stats(&stream, "Capture", last_pts))
                .map_err(|e| e.to_string())?;
            let _ = heartbeat.try_send(());
            report = Instant::now();
        }
    }
    let totals = stats(&stream, "Final", last_pts);
    stream.stop()?;
    writeln!(
        io::stdout(),
        "{totals}\nshutdown_ms={}",
        shutdown.unwrap_or_else(Instant::now).elapsed().as_millis()
    )
    .map_err(|e| e.to_string())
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

fn stats(stream: &AudioPipeline, label: &str, pts: Option<Duration>) -> String {
    let sink = stream.sink();
    let chunks = stream.chunks();
    format!(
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
    )
}

#[cfg(test)]
mod tests {
    use super::*;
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
