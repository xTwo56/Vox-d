//! Synchronous CPU recognition for one bounded, independent request at a time.
pub mod worker;

use crate::{SAMPLE_RATE, chunk::CHUNK_SAMPLES, pipeline, segmentation::Segment};
use gst::{ClockTime, MessageView, glib, prelude::*};
use gst_app::AppSink;
use std::{
    fs,
    io::Read,
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const MAX_SAMPLES: usize = SAMPLE_RATE as usize * 300;

#[derive(Debug)]
pub struct Transcript {
    pub text: String,
    /// Source language selected by Whisper, also when translating to English.
    /// None for exact digital silence, which bypasses inference.
    pub language: Option<&'static str>,
    /// Delivered sample timeline for a segment, zero-based for a WAV.
    pub start: Duration,
    pub end: Duration,
    pub start_pts: Option<Duration>,
    pub inference: Duration,
}

impl Transcript {
    /// A successful completion may have no printable transcript.
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }
}

// The original multilingual Tiny and Base vocabularies contain IDs 0..=98.
// Newer Whisper models also have a Cantonese token (ID 99).
const LANGUAGE_COUNT: usize = 99;

fn model_language(id: i32) -> Option<&'static str> {
    if (0..LANGUAGE_COUNT as i32).contains(&id) {
        whisper_rs::get_lang_str(id)
    } else {
        None
    }
}

/// Validated CPU decoding options. Defaults to automatic language selection,
/// native thread count and transcription in the source language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Config {
    language: Option<usize>,
    threads: Option<i32>,
    translate: bool,
}

impl Config {
    pub fn new(language: &str, threads: Option<i32>, translate: bool) -> Result<Self, String> {
        Self::with_overrides(Some(language), threads, Some(translate))
    }

    /// Absent overrides keep the corresponding decoding defaults.
    pub fn with_overrides(
        language: Option<&str>,
        threads: Option<i32>,
        translate: Option<bool>,
    ) -> Result<Self, String> {
        let mut config = Self::default().with_thread_count(threads)?;
        if let Some(language) = language.filter(|code| !code.eq_ignore_ascii_case("auto")) {
            let id = (0..LANGUAGE_COUNT)
                .find(|&id| {
                    model_language(id as i32)
                        .is_some_and(|code| code.eq_ignore_ascii_case(language))
                })
                .ok_or_else(|| {
                    format!("unsupported ASR language {language:?}, use auto or a Tiny/Base language code")
                })?;
            config.language = Some(id);
        }
        if let Some(translate) = translate {
            config.translate = translate;
        }
        Ok(config)
    }

    /// Set an explicit thread count or use the native default.
    pub fn with_thread_count(mut self, threads: Option<i32>) -> Result<Self, String> {
        // GGML_MAX_N_THREADS in the bundled ggml.h.
        if threads.is_some_and(|n| !(1..=512).contains(&n)) {
            return Err("ASR thread count must be between 1 and 512".into());
        }
        self.threads = threads;
        Ok(self)
    }

    /// The configured source language, or automatic detection.
    pub fn language(self) -> &'static str {
        self.language
            .and_then(|id| model_language(id as i32))
            .unwrap_or("auto")
    }

    /// The configured thread count, or the native default when omitted.
    pub fn thread_count(self) -> Option<i32> {
        self.threads
    }

    pub fn translates(self) -> bool {
        self.translate
    }

    fn params(self) -> FullParams<'static, 'static> {
        let template = || {
            let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
            // A null language detects and transcribes. In this whisper.cpp
            // version detect_language=true returns after detection alone.
            params.set_language(self.language.and_then(|id| model_language(id as i32)));
            params.set_detect_language(false);
            params
        };
        // whisper-rs 0.16 converts explicit language codes with CString::into_raw
        // and provides no release API. Intern each language once across loads.
        // These templates contain no audio, context or mutable inference state.
        static LANGUAGES: [OnceLock<FullParams<'static, 'static>>; LANGUAGE_COUNT] =
            [const { OnceLock::new() }; LANGUAGE_COUNT];
        let mut params = match self.language {
            Some(id) => LANGUAGES[id].get_or_init(template).clone(),
            None => template(),
        };
        if let Some(threads) = self.threads {
            params.set_n_threads(threads);
        }
        params.set_translate(self.translate);
        params.set_no_context(true);
        // Keep native no-speech and log-probability thresholds unchanged.
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params
    }
}

impl std::fmt::Display for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "language={} threads=", self.language())?;
        match self.threads {
            Some(threads) => write!(f, "{threads}")?,
            None => f.write_str("native default")?,
        }
        write!(f, " translate={}", self.translate)
    }
}

/// Reuses one CPU model. Each request owns a fresh native state. Returned
/// errors discard that state and the recognizer can accept the next request.
pub struct Recognizer {
    context: WhisperContext,
    params: FullParams<'static, 'static>,
}

impl Recognizer {
    pub fn load(path: &Path) -> Result<Self, String> {
        Self::load_with_config(path, Config::default())
    }

    /// Accept official multilingual Tiny and Base GGML files. Verify the same
    /// bytes passed to the native loader against whisper.cpp/models/README.md.
    pub fn load_with_config(path: &Path, config: Config) -> Result<Self, String> {
        const MAX_BYTES: u64 = 150 * 1024 * 1024;
        let file = fs::File::open(path).map_err(|e| format!("open model {path:?}: {e}"))?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_BYTES {
            return Err(format!(
                "invalid model {path:?}: expected a local multilingual Tiny or Base GGML file"
            ));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read model {path:?}: {e}"))?;
        let mut checksum =
            glib::Checksum::new(glib::ChecksumType::Sha1).ok_or("checksum unavailable")?;
        checksum.update(&bytes);
        match checksum.string().as_deref() {
            Some(
                "bd577a113a864445d4c299885e0cb97d4ba92b5f"
                | "465707469ff3a37a2b9b8d8f89f2f99de7299dac",
            ) => (),
            _ => {
                return Err(format!(
                    "invalid model {path:?}: checksum mismatch, expected official ggml-tiny.bin or ggml-base.bin"
                ));
            }
        }
        let mut options = WhisperContextParameters::default();
        options.use_gpu(false);
        let context = WhisperContext::new_from_buffer_with_params(&bytes, options)
            .map_err(|e| format!("load model {path:?}: {e}"))?;
        // Tiny/Base language tokens form a contiguous block immediately
        // before the translation token. The runtime also knows newer codes.
        if !context.is_multilingual()
            || context.token_translate() - context.token_lang(0) != LANGUAGE_COUNT as i32
        {
            return Err("expected the multilingual Tiny/Base language vocabulary".into());
        }
        Ok(Self {
            context,
            params: config.params(),
        })
    }

    pub fn transcribe_segment(&self, segment: &Segment) -> Result<Transcript, String> {
        self.segment_with_cancel(segment, None)
    }

    fn segment_with_cancel(
        &self,
        segment: &Segment,
        cancel: Option<&AtomicBool>,
    ) -> Result<Transcript, String> {
        let frames = segment.frames();
        let mut samples = vec![0.0; frames.len() * CHUNK_SAMPLES];
        for (frame, output) in frames.iter().zip(samples.chunks_exact_mut(CHUNK_SAMPLES)) {
            whisper_rs::convert_integer_to_float_audio(&frame.chunk.samples, output)
                .map_err(|e| format!("convert speech PCM: {e}"))?;
        }
        self.recognize(
            &samples,
            segment.start(),
            frames.first().and_then(|f| f.chunk.pts),
            cancel,
        )
    }

    pub fn transcribe_file(&self, path: &Path) -> Result<Transcript, String> {
        self.recognize(&decode_wav(path)?, Duration::ZERO, None, None)
    }

    fn recognize(
        &self,
        samples: &[f32],
        start: Duration,
        start_pts: Option<Duration>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Transcript, String> {
        validate_length(samples.len())?;
        let mut transcript = Transcript {
            text: String::new(),
            language: None,
            start,
            end: start
                + Duration::from_nanos(samples.len() as u64 * 1_000_000_000 / SAMPLE_RATE as u64),
            start_pts,
            inference: Duration::ZERO,
        };
        // Tiny can decode even all-zero PCM as speech. Only bypass exact
        // digital silence. Every nonzero sample goes through native decoding.
        if samples.iter().all(|&sample| sample == 0.0) {
            return Ok(transcript);
        }
        let mut state = self
            .context
            .create_state()
            .map_err(|e| format!("create Whisper state: {e}"))?;
        // full consumes its parameters. Keep all mutable decoding state local
        // so both success and error paths release it before the next request.
        let mut params = self.params.clone();
        if let Some(flag) = cancel {
            // whisper-rs 0.16's closure setter leaks boxed callback data and
            // casts a boxed trait object to the closure type. Use the native
            // ABI directly with a borrowed flag instead.
            unsafe extern "C" fn abort(data: *mut std::ffi::c_void) -> bool {
                // SAFETY: the only registration below passes a live AtomicBool.
                unsafe { &*data.cast::<AtomicBool>() }.load(Ordering::Relaxed)
            }
            // SAFETY: these parameters belong solely to this synchronous CPU
            // call. The borrowed flag outlives full() and its local state.
            // The callback only reads the atomic and cannot unwind.
            unsafe {
                params.set_abort_callback_user_data(std::ptr::from_ref(flag).cast_mut().cast());
                params.set_abort_callback(Some(abort));
            }
        }
        let before = Instant::now();
        state
            .full(params, samples)
            .map_err(|e| format!("Whisper inference failed: {e}"))?;
        transcript.inference = before.elapsed();
        let id = state.full_lang_id_from_state();
        transcript.language =
            Some(model_language(id).ok_or_else(|| {
                format!("Whisper selected unsupported Tiny/Base language ID {id}")
            })?);
        transcript.text = transcript_text(state.as_iter().map(|part| part.to_bytes()))?;
        Ok(transcript)
    }
}

// A code point can span native segment boundaries. Decode once per request,
// retaining internal spacing and repeated words.
fn transcript_text<'a>(
    parts: impl Iterator<Item = Result<&'a [u8], whisper_rs::WhisperError>>,
) -> Result<String, String> {
    let mut bytes = Vec::new();
    for part in parts {
        bytes.extend_from_slice(part.map_err(|e| format!("read transcript: {e}"))?);
    }
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

fn validate_length(count: usize) -> Result<(), String> {
    if count == 0 {
        return Err("empty audio input".into());
    }
    if count < SAMPLE_RATE as usize / 10 {
        return Err("Whisper requires at least 100 ms of audio".into());
    }
    if count > MAX_SAMPLES {
        return Err("audio exceeds the five-minute request limit".into());
    }
    Ok(())
}

// Offline decoding needs lossless backpressure and the entire terminal buffer.
fn decode_wav(path: &Path) -> Result<Vec<f32>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("open audio {path:?}: {e}"))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("expected a nonempty local WAV file".into());
    }
    gst::init().map_err(|e| e.to_string())?;
    let pipeline = gst::Pipeline::new();
    let source = pipeline::element("filesrc")?;
    source.set_property("location", path.to_str().ok_or("audio path must be UTF-8")?);
    let parser = pipeline::element("wavparse")?;
    let convert = pipeline::element("audioconvert")?;
    convert.set_property_from_str("dithering", "none");
    let resample = pipeline::element("audioresample")?;
    resample.set_property("quality", 6i32);
    let sink = AppSink::builder()
        .caps(&pipeline::canonical())
        .max_buffers(2)
        .sync(false)
        .build();
    let chain = [&source, &parser, &convert, &resample, sink.upcast_ref()];
    pipeline.add_many(chain).map_err(|e| e.to_string())?;
    gst::Element::link_many(chain).map_err(|e| format!("link WAV decoder: {e}"))?;
    let result = read_audio(&pipeline, &sink);
    let stopped = pipeline.set_state(gst::State::Null);
    let samples = result.map_err(|e| format!("decode {path:?} as PCM WAV: {e}"))?;
    stopped.map_err(|e| format!("stop WAV decoder: {e}"))?;
    Ok(samples)
}

fn read_audio(pipeline: &gst::Pipeline, sink: &AppSink) -> Result<Vec<f32>, String> {
    let bus = pipeline.bus().ok_or("missing WAV pipeline bus")?;
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| e.to_string())?;
    let mut samples = Vec::new();
    let mut progress = Instant::now();
    loop {
        if let Some(sample) = sink.try_pull_sample(ClockTime::from_mseconds(100)) {
            let buffer = sample.buffer().ok_or("missing PCM buffer")?;
            if buffer.flags().contains(gst::BufferFlags::CORRUPTED) {
                return Err("corrupt PCM buffer".into());
            }
            let data = buffer.map_readable().map_err(|e| e.to_string())?;
            if data.len() % 2 != 0 {
                return Err("misaligned PCM".into());
            }
            if data.len() / 2 > MAX_SAMPLES - samples.len() {
                return Err("audio exceeds the five-minute request limit".into());
            }
            samples.extend(
                data.chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0),
            );
            progress = Instant::now();
        } else {
            for msg in bus.iter() {
                match msg.view() {
                    MessageView::Error(e) => return Err(e.error().to_string()),
                    MessageView::Eos(_) => {
                        validate_length(samples.len())?;
                        return Ok(samples);
                    }
                    _ => (),
                }
            }
            if progress.elapsed() > Duration::from_secs(10) {
                return Err("WAV decoder stalled".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_language_defaults_and_vocabulary_match_tiny_and_base() {
        let auto = Config::new("AuTo", None, false).unwrap();
        assert_eq!(auto, Config::default());
        assert!(auto.language.is_none());
        assert!(!auto.translate);
        for id in 0..LANGUAGE_COUNT {
            let code = model_language(id as i32).unwrap();
            let config = Config::new(&code.to_uppercase(), None, false).unwrap();
            assert_eq!(config.language, Some(id));
            assert!(!config.translate);
        }
        assert_eq!(model_language(-1), None);
        assert_eq!(model_language(99), None);
        assert!(Config::new("yue", None, true).is_err());
    }

    #[test]
    fn text_is_assembled_independently_per_request_across_utf8_boundaries() {
        let decode = |input: &str| transcript_text(input.as_bytes().chunks(1).map(Ok)).unwrap();
        let phrase = "हाँ हाँ  yes yes! नमस्ते 🌍";
        assert_eq!(decode(&format!("  {phrase}\n")), phrase);
        assert_eq!(decode(""), "");
        assert_eq!(decode("\t\u{2003} \n"), "");
        assert_eq!(decode("दूसरा"), "दूसरा");
        assert_eq!(decode(phrase), phrase);
    }

    #[test]
    fn validates_model_languages_and_native_thread_range() {
        assert_eq!(Config::new("auto", None, false).unwrap(), Config::default());
        for code in ["en", "hi", "FR", "haw"] {
            let config = Config::new(code, Some(1), true).unwrap();
            assert!(config.language.is_some());
            assert!(config.translate);
            assert_eq!(config.threads, Some(1));
            let _ = config.params();
        }
        for code in ["", "en-US", "yue", "xx", "en\0"] {
            assert!(Config::new(code, None, false).is_err());
        }
        for threads in [-1, 0, 513, i32::MAX] {
            assert!(Config::new("auto", Some(threads), false).is_err());
        }
        assert!(Config::new("auto", Some(512), false).is_ok());
    }

    #[test]
    fn rejects_empty_short_and_oversized_requests() {
        for count in [0, 1599, MAX_SAMPLES + 1] {
            assert!(validate_length(count).is_err());
        }
        for count in [1600, MAX_SAMPLES] {
            assert!(validate_length(count).is_ok());
        }
    }

    #[test]
    fn rejects_missing_and_invalid_models_and_unsupported_audio() {
        assert!(Recognizer::load(Path::new("Cargo.toml")).is_err());
        assert!(Recognizer::load(Path::new("missing-model.bin")).is_err());
        assert!(decode_wav(Path::new("Cargo.toml")).is_err());
    }

    #[test]
    fn wav_preserves_partial_pcm_tail_and_resamples_stereo() {
        for (rate, channels, frames) in
            [(16000u32, 1u16, 48001u32), (48000, 2, 48000), (16000, 1, 0)]
        {
            let path =
                std::env::temp_dir().join(format!("voxd-wav-{}-{frames}.wav", std::process::id()));
            let bytes = frames * u32::from(channels) * 2;
            let mut wav = b"RIFF".to_vec();
            wav.extend((36 + bytes).to_le_bytes());
            wav.extend(b"WAVEfmt ");
            wav.extend(16u32.to_le_bytes());
            wav.extend(1u16.to_le_bytes());
            wav.extend(channels.to_le_bytes());
            wav.extend(rate.to_le_bytes());
            wav.extend((rate * u32::from(channels) * 2).to_le_bytes());
            wav.extend((channels * 2).to_le_bytes());
            wav.extend(16u16.to_le_bytes());
            wav.extend(b"data");
            wav.extend(bytes.to_le_bytes());
            for _ in 0..bytes / 2 {
                wav.extend((-16384i16).to_le_bytes());
            }
            let mut file = fs::File::create_new(&path).unwrap();
            std::io::Write::write_all(&mut file, &wav).unwrap();
            drop(file);
            let decoded = decode_wav(&path);
            fs::remove_file(path).unwrap();
            if frames == 0 {
                assert!(decoded.is_err());
            } else {
                let pcm = decoded.unwrap();
                assert_eq!(pcm.len(), if channels == 1 { 48001 } else { 16000 });
                assert!((pcm[500] + 0.5).abs() < 0.001);
                if channels == 1 {
                    assert_eq!(pcm.last(), Some(&-0.5));
                }
            }
        }
    }
}
