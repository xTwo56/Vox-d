//! GStreamer owns all streaming work and the only application audio queue.
use crate::{
    SAMPLE_RATE,
    chunk::{AudioChunk, CHUNK_SAMPLES},
};
use gst::{ClockTime, MessageView, prelude::*};
use gst_app::AppSink;
use std::time::Duration;

// Eight canonical buffers plus the requested 40 ms Pulse ring target 200 ms.
pub const BACKLOG: u32 = 8;
const PERIOD: ClockTime = ClockTime::from_mseconds(20);

/// Only explicitly identified input failures are eligible for daemon retry.
#[derive(Debug, PartialEq, Eq)]
pub enum CaptureError {
    Unavailable(String),
    Fatal(String),
}

impl From<String> for CaptureError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}

impl From<&str> for CaptureError {
    fn from(message: &str) -> Self {
        Self::Fatal(message.into())
    }
}

impl From<CaptureError> for String {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::Unavailable(message) | CaptureError::Fatal(message) => message,
        }
    }
}

pub fn canonical() -> gst::Caps {
    gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("rate", SAMPLE_RATE as i32)
        .field("channels", 1i32)
        .field("layout", "interleaved")
        .build()
}

pub fn element(name: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(name)
        .build()
        .map_err(|e| format!("cannot create {name}: {e}. Check gst-inspect-1.0 {name}"))
}

pub struct AudioPipeline {
    redact_errors: bool,
    pipeline: gst::Pipeline,
    bus: gst::Bus,
    source: gst::Element,
    sink: AppSink,
    expected: gst::Caps,
    next_pts: Option<ClockTime>,
    eos: bool,
    chunks: u64,
    discontinuities: u64,
    gaps: u64,
}

// This is a transient return value, boxing would allocate once per chunk.
#[expect(clippy::large_enum_variant)]
pub enum Delivery {
    Audio(AudioChunk),
    Pending,
    End,
}

impl AudioPipeline {
    /// The caller supplies an unparented source with a static raw audio pad.
    pub fn new(source: gst::Element, requested: &gst::Caps) -> Result<Self, String> {
        let input = element("capsfilter")?;
        input.set_property("caps", requested);
        let convert = element("audioconvert")?;
        convert.set_property_from_str("dithering", "none");
        let resample = element("audioresample")?;
        resample.set_property("quality", 6i32);
        let output = element("capsfilter")?;
        let expected = canonical();
        output.set_property("caps", &expected);
        let split = element("audiobuffersplit")?;
        split.set_property("output-buffer-duration", gst::Fraction::new(1, 50));
        split.set_property("strict-buffer-size", true);
        split.set_property("gapless", false);
        split.set_property("alignment-threshold", 62_500u64);
        split.set_property("discont-wait", 0u64);

        preserve_silent_pcm(&resample, &split)?;

        let sink = element("appsink")?
            .downcast::<AppSink>()
            .map_err(|_| "unexpected appsink type")?;
        sink.set_property("sync", false);
        sink.set_property("enable-last-sample", false);
        sink.set_max_buffers(BACKLOG);
        sink.set_leaky_type(gst_app::AppLeakyType::Downstream);
        sink.set_wait_on_eos(false);
        let pipeline = gst::Pipeline::new();
        let chain = [
            &source,
            &input,
            &convert,
            &resample,
            &output,
            &split,
            sink.upcast_ref(),
        ];
        pipeline.add_many(chain).map_err(|e| e.to_string())?;
        gst::Element::link_many(chain)
            .map_err(|e| format!("cannot link requested source {requested} to {expected}: {e}"))?;
        let bus = pipeline.bus().ok_or("missing pipeline bus")?;
        Ok(Self {
            redact_errors: false,
            pipeline,
            bus,
            source,
            sink,
            expected,
            next_pts: None,
            eos: false,
            chunks: 0,
            discontinuities: 0,
            gaps: 0,
        })
    }

    /// Daemon bus diagnostics expose error categories only.
    pub fn redact_errors(&mut self) {
        self.redact_errors = true;
    }

    pub fn start(&self) -> Result<(), CaptureError> {
        self.pipeline
            .set_state(gst::State::Playing)
            .map(|_| ())
            .map_err(|e| {
                self.bus
                    .pop_filtered(&[gst::MessageType::Error])
                    .map(|m| failure(&m, self.redact_errors))
                    .unwrap_or_else(|| format!("cannot start pipeline: {e}").into())
            })
    }

    pub fn source_caps(&self) -> Option<gst::Caps> {
        self.source.static_pad("src")?.current_caps()
    }

    pub fn chunks(&self) -> u64 {
        self.chunks
    }

    pub fn discontinuities(&self) -> u64 {
        self.discontinuities
    }

    pub fn gaps(&self) -> u64 {
        self.gaps
    }

    pub fn sink(&self) -> &AppSink {
        &self.sink
    }

    pub fn finish(&self) -> Result<(), String> {
        if self.pipeline.send_event(gst::event::Eos::new()) {
            Ok(())
        } else {
            Err("source refused EOS".into())
        }
    }

    pub fn stop(&self) -> Result<(), String> {
        self.pipeline
            .set_state(gst::State::Null)
            .map(|_| ())
            .map_err(|e| format!("cannot stop pipeline: {e}"))
    }

    /// A finite pull bounds control latency even when no more samples arrive.
    pub fn poll(&mut self) -> Result<Delivery, CaptureError> {
        for message in self.bus.iter().take(64) {
            match message.view() {
                MessageView::Error(_) => return Err(failure(&message, self.redact_errors)),
                MessageView::Eos(_) => self.eos = true,
                MessageView::Latency(_) => self
                    .pipeline
                    .recalculate_latency()
                    .map_err(|e| e.to_string())?,
                MessageView::ClockLost(_) => {
                    return Err(CaptureError::Unavailable("audio clock lost".into()));
                }
                _ => (),
            }
        }
        let Some(sample) = self.sink.try_pull_sample(PERIOD) else {
            return Ok(if self.eos {
                Delivery::End
            } else {
                Delivery::Pending
            });
        };
        if !sample
            .caps()
            .is_some_and(|c| c.is_fixed() && c.is_subset(&self.expected))
        {
            return Err(format!("unexpected downstream caps: {:?}", sample.caps()).into());
        }
        let buffer = sample.buffer().ok_or("sample has no audio buffer")?;
        if buffer.size() != CHUNK_SAMPLES * 2 || buffer.duration() != Some(PERIOD) {
            return Err(format!(
                "invalid audio chunk: {} bytes, duration {:?}",
                buffer.size(),
                buffer.duration()
            )
            .into());
        }
        let flags = buffer.flags();
        if flags.contains(gst::BufferFlags::CORRUPTED) {
            return Err(format!("invalid audio buffer flags {flags:?}").into());
        }
        let pts = buffer.pts();
        let discontinuity = if self.chunks == 0 {
            self.sink.dropped() > 0
        } else {
            flags.contains(gst::BufferFlags::DISCONT) || self.next_pts != pts
        };
        self.next_pts = pts.and_then(|p| p.checked_add(PERIOD));
        let map = buffer.map_readable().map_err(|e| e.to_string())?;
        let mut samples = [0; CHUNK_SAMPLES];
        for (out, pair) in samples.iter_mut().zip(map.chunks_exact(2)) {
            *out = i16::from_le_bytes([pair[0], pair[1]]);
        }
        let gap = flags.contains(gst::BufferFlags::GAP);
        if gap && samples.iter().any(|&s| s != 0) {
            return Err("non-silent payload flagged GAP".into());
        }
        self.gaps += u64::from(gap);
        let chunk = AudioChunk {
            gap,
            samples,
            sequence: self.chunks,
            start_sample: self.chunks * CHUNK_SAMPLES as u64,
            pts: pts.map(|t| Duration::from_nanos(t.nseconds())),
            discontinuity,
        };
        self.chunks += 1;
        self.discontinuities += u64::from(discontinuity);
        Ok(Delivery::Audio(chunk))
    }
}

pub fn failure(message: &gst::MessageRef, redact: bool) -> CaptureError {
    use gst::ResourceError;
    if let MessageView::Error(err) = message.view() {
        let detail = if redact {
            let error = err.error();
            format!("audio backend error ({})", error.domain().as_str())
        } else {
            format!(
                "{}: {} ({})",
                err.src()
                    .map(|s| s.path_string().to_string())
                    .unwrap_or_default(),
                err.error(),
                err.debug().as_deref().unwrap_or("no details")
            )
        };
        match err.error().kind::<ResourceError>() {
            Some(
                ResourceError::NotFound
                | ResourceError::Busy
                | ResourceError::OpenRead
                | ResourceError::OpenReadWrite
                | ResourceError::Read
                | ResourceError::Failed
                | ResourceError::Sync,
            ) => CaptureError::Unavailable(detail),
            _ => CaptureError::Fatal(detail),
        }
    } else {
        "pipeline failure".into()
    }
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// GStreamer 1.28.9's audioresample GAP shortcut advances the filter without
// forwarding its output, then timestamps fewer samples than the payload.
// Carry the silent interval past the filter and splitter on this streaming
// path. No sample storage or side channel to the appsink consumer is needed.
fn preserve_silent_pcm(resample: &gst::Element, split: &gst::Element) -> Result<(), String> {
    use gst::{BufferFlags, PadProbeReturn, PadProbeType};
    use std::sync::{Arc, Mutex};

    let interval = Arc::new(Mutex::new(None::<(ClockTime, ClockTime)>));
    let input = interval.clone();
    resample
        .static_pad("sink")
        .ok_or("missing resampler sink")?
        .add_probe(PadProbeType::BUFFER, move |_, info| {
            let Some(buffer) = info.buffer_mut() else {
                return PadProbeReturn::Ok;
            };
            if buffer.flags().contains(BufferFlags::DISCONT) {
                *input.lock().unwrap() = None;
            }
            if !buffer.flags().contains(BufferFlags::GAP)
                || buffer.flags().contains(BufferFlags::CORRUPTED)
            {
                return PadProbeReturn::Ok;
            }
            if let Some((start, end)) = span(buffer).filter(|_| silent(buffer)) {
                let mut range = input.lock().unwrap();
                let first = match *range {
                    Some((first, last)) if last == start => first,
                    _ => start,
                };
                *range = Some((first, end));
                buffer.make_mut().unset_flags(BufferFlags::GAP);
            }
            PadProbeReturn::Ok
        })
        .ok_or("cannot monitor GAP input")?;

    split
        .static_pad("src")
        .ok_or("missing splitter source")?
        .add_probe(PadProbeType::BUFFER, move |_, info| {
            let Some(buffer) = info.buffer_mut() else {
                return PadProbeReturn::Ok;
            };
            let range = *interval.lock().unwrap();
            if let (Some((first, last)), Some((start, end))) = (range, span(buffer)) {
                // A filter tail can cross a silence boundary. Never mark ringing
                // or a mixed chunk as neutral audio.
                if first <= start && end <= last && silent(buffer) {
                    buffer.make_mut().set_flags(BufferFlags::GAP);
                }
            }
            PadProbeReturn::Ok
        })
        .ok_or("cannot restore GAP metadata")?;
    Ok(())
}

fn span(buffer: &gst::BufferRef) -> Option<(ClockTime, ClockTime)> {
    let pts = buffer.pts()?;
    let end = pts.checked_add(buffer.duration()?)?;
    (end > pts).then_some((pts, end))
}

fn silent(buffer: &gst::BufferRef) -> bool {
    buffer.size() > 0
        && buffer
            .map_readable()
            .is_ok_and(|map| map.iter().all(|&byte| byte == 0))
}
