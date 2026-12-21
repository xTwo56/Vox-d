#![cfg(target_os = "linux")]
use gst::{ClockTime, prelude::*};
use gst_app::AppSrc;
use std::{
    thread,
    time::{Duration, Instant},
};
use voxd::{
    chunk::AudioChunk,
    pipeline::{AudioPipeline, BACKLOG, Delivery, canonical, element},
};

fn setup() {
    gst::init().unwrap();
}

fn pull(stream: &mut AudioPipeline) -> Result<Vec<AudioChunk>, String> {
    let start = Instant::now();
    let mut chunks = Vec::new();
    while start.elapsed() < Duration::from_secs(4) {
        match stream.poll()? {
            Delivery::Audio(chunk) => chunks.push(chunk),
            Delivery::Pending => (),
            Delivery::End => return Ok(chunks),
        }
    }
    Err("timed out waiting for EOS".into())
}

fn app(caps: &gst::Caps) -> (AppSrc, AudioPipeline) {
    let source = AppSrc::builder()
        .format(gst::Format::Time)
        .caps(caps)
        .build();
    let pipeline = AudioPipeline::new(source.clone().upcast(), caps).unwrap();
    pipeline.start().unwrap();
    (source, pipeline)
}

fn send(source: &AppSrc, bytes: Vec<u8>, rate: u64, start: u64, frames: u64, discont: bool) {
    let time = |frame| ClockTime::from_nseconds(frame * 1_000_000_000 / rate);
    let mut buf = gst::Buffer::from_mut_slice(bytes);
    let b = buf.get_mut().unwrap();
    b.set_pts(time(start));
    b.set_duration(time(start + frames) - time(start));
    if discont {
        b.set_flags(gst::BufferFlags::DISCONT);
    }
    source.push_buffer(buf).unwrap();
}

fn canonical_blocks(data: &[i16], sizes: &[usize]) -> Vec<AudioChunk> {
    let (source, mut stream) = app(&canonical());
    let mut start = 0;
    for &n in sizes.iter().cycle() {
        if start == data.len() {
            break;
        }
        let end = (start + n).min(data.len());
        send(
            &source,
            data[start..end]
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect(),
            16000,
            start as u64,
            (end - start) as u64,
            false,
        );
        start = end;
    }
    source.end_of_stream().unwrap();
    pull(&mut stream).unwrap()
}

#[test]
fn fragmentation_order_and_strict_eos() {
    setup();
    let data: Vec<i16> = (-1100..1100).collect();
    for len in [0, 1, 319, 320, 321, 640, 959, 2200] {
        let whole = canonical_blocks(&data[..len], &[2200]);
        assert_eq!(
            whole,
            canonical_blocks(&data[..len], &[1, 17, 319, 640, 200])
        );
        assert_eq!(whole.len(), len / 320);
        for (i, c) in whole.iter().enumerate() {
            assert_eq!(c.samples, data[i * 320..(i + 1) * 320]);
            assert_eq!(c.sequence, i as u64);
            assert_eq!(c.start_sample, i as u64 * 320);
            assert_eq!(c.timestamp(), Duration::from_millis(i as u64 * 20));
            assert_eq!(c.pts, Some(c.timestamp()));
            assert!(!c.discontinuity);
        }
    }
}

#[test]
fn discontinuity_discards_partial_block_without_filling_the_gap() {
    setup();
    let (source, mut stream) = app(&canonical());
    send(&source, vec![1; 960], 16000, 0, 480, false);
    send(&source, vec![2; 1280], 16000, 1600, 640, true);
    source.end_of_stream().unwrap();
    let chunks = pull(&mut stream).unwrap();
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].samples, [257; 320]);
    assert_eq!(chunks[1].samples, [514; 320]);
    assert_eq!(chunks[1].pts, Some(Duration::from_millis(100)));
    assert!(chunks[1].discontinuity);
    assert!(!chunks[2].discontinuity);
    assert_eq!(stream.discontinuities(), 1);
}

fn paced(count: i32) -> AudioPipeline {
    setup();
    let src = element("audiotestsrc").unwrap();
    src.set_property("num-buffers", count);
    src.set_property("samplesperbuffer", 320i32);
    src.set_property("is-live", true);
    let stream = AudioPipeline::new(src, &canonical()).unwrap();
    stream.start().unwrap();
    stream
}

#[test]
fn one_second_produces_fifty_paced_chunks() {
    let mut stream = paced(50);
    let chunks = pull(&mut stream).unwrap();
    assert_eq!(chunks.len(), 50);
    assert_eq!(stream.sink().dropped(), 0);
    assert_eq!(chunks[49].timestamp(), Duration::from_millis(980));
    for pair in chunks.windows(2) {
        assert_eq!(
            pair[1].pts.unwrap() - pair[0].pts.unwrap(),
            Duration::from_millis(20)
        );
        assert!(!pair[1].discontinuity);
    }
    stream.stop().unwrap();
}

#[test]
fn slow_consumer_loses_oldest_and_drains_after_eos() {
    let mut stream = paced(24);
    let deadline = Instant::now() + Duration::from_secs(2);
    let first = loop {
        assert!(Instant::now() < deadline);
        if let Delivery::Audio(c) = stream.poll().unwrap() {
            break c;
        }
    };
    let start = Instant::now();
    while stream.sink().get_in() < 24 && start.elapsed() < Duration::from_secs(3) {
        assert!(stream.sink().current_level_buffers() <= BACKLOG as u64);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(stream.sink().current_level_buffers(), 8);
    assert_eq!(stream.sink().dropped(), 15);
    let rest = pull(&mut stream).unwrap();
    assert_eq!(rest.len(), 8);
    assert!(rest[0].discontinuity);
    assert_eq!(
        rest[0].pts.unwrap() - first.pts.unwrap(),
        Duration::from_millis(320)
    );
    assert_eq!(stream.sink().current_level_buffers(), 0);
}

fn stereo(rate: u64, hz: f64, left: f32, right: f32, block: usize) -> Vec<i16> {
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("channels", 2i32)
        .field("rate", rate as i32)
        .build();
    let (src, mut stream) = app(&caps);
    // 160 ms fits in the delivery queue even if scheduling delays the puller.
    let frames = rate * 160 / 1000;
    for start in (0..frames).step_by(block) {
        let end = (start + block as u64).min(frames);
        let bytes = (start..end)
            .flat_map(|i| {
                let value = if hz == 0. {
                    1.
                } else {
                    (i as f64 * std::f64::consts::TAU * hz / rate as f64).sin() as f32
                };
                [value * left, value * right]
                    .into_iter()
                    .flat_map(f32::to_le_bytes)
            })
            .collect();
        send(&src, bytes, rate, start, end - start, false);
    }
    src.end_of_stream().unwrap();
    let chunks = pull(&mut stream).unwrap();
    assert_eq!(chunks.len(), 8, "rate={rate}, block={block}");
    assert_eq!(stream.discontinuities(), 0);
    chunks.into_iter().flat_map(|c| c.samples).collect()
}

#[test]
fn silence_and_stereo_mix() {
    setup();
    for rate in [44100, 48000] {
        assert_eq!(stereo(rate, 0., 0., 0., 97), vec![0; 2560]);
        assert_eq!(stereo(rate, 1000., 0.5, -0.5, 333), vec![0; 2560]);
        let mixed = stereo(rate, 0., 0.5, 0., 512);
        assert!(mixed[320..2240].iter().all(|&s| (s - 8192).abs() < 8));
    }
}

#[test]
fn passband_alias_rejection_and_fractional_rate_fragmentation() {
    setup();
    for rate in [44100, 48000] {
        for hz in [1000., 11000.] {
            let signal = stereo(rate, hz, 0.5, 0.5, 127);
            let whole = stereo(rate, hz, 0.5, 0.5, 9000);
            assert!(signal.iter().zip(whole).all(|(&a, b)| a.abs_diff(b) <= 1));
            // Fit only phase over 120 whole cycles. Allow less than 0.1
            // output sample of phase delay, keeping the original amplitude
            // and a -60 dBFS residual/alias limit. Skip the filter edges.
            let angle = |i: usize| i as f64 * std::f64::consts::TAU * hz / 16000.;
            let phase = if hz < 8000. {
                let (sin, cos) = (320..2240).fold((0., 0.), |(s, c), i| {
                    let value = f64::from(signal[i]);
                    (s + value * angle(i).sin(), c + value * angle(i).cos())
                });
                cos.atan2(sin)
            } else {
                0.
            };
            assert!(phase.abs() < angle(1) * 0.1);
            let error: f64 = (320..2240)
                .map(|i| {
                    let expected = if hz < 8000. {
                        0.5 * (angle(i) + phase).sin()
                    } else {
                        0.
                    };
                    (signal[i] as f64 / 32768. - expected).powi(2)
                })
                .sum();
            let rms = (error / 1920.).sqrt();
            eprintln!("rate={rate} tone={hz} RMS={rms}");
            assert!(rms < 0.001);
        }
    }
}

#[test]
fn missing_element_and_failed_negotiation() {
    setup();
    assert!(
        element("voxd-no-such-plugin")
            .unwrap_err()
            .contains("voxd-no-such-plugin")
    );
    let src = AppSrc::builder()
        .caps(&gst::Caps::builder("video/x-raw").build())
        .format(gst::Format::Time)
        .build();
    let mut stream = AudioPipeline::new(src.clone().upcast(), &canonical()).unwrap();
    stream.start().unwrap();
    send(&src, vec![1; 640], 16000, 0, 320, false);
    src.end_of_stream().unwrap();
    let err = pull(&mut stream).unwrap_err();
    assert!(err.contains("not-negotiated"), "{err}");
    stream.stop().unwrap();
}

#[test]
fn requested_shutdown_drains_and_returns_to_null() {
    let mut stream = paced(500);
    let start = Instant::now();
    while stream.chunks() == 0 && start.elapsed() < Duration::from_secs(2) {
        stream.poll().unwrap();
    }
    assert!(stream.chunks() > 0);
    stream.finish().unwrap();
    pull(&mut stream).unwrap();
    stream.stop().unwrap();
    assert_eq!(stream.sink().current_state(), gst::State::Null);
}

#[test]
fn paced_stereo_tone_resamples_to_one_second() {
    check_paced_stereo("sine");
}

#[test]
fn marked_silence_keeps_gap_metadata_and_never_pads() {
    check_paced_stereo("silence");
}

fn check_paced_stereo(wave: &str) {
    setup();
    for rate in [44_100, 48_000] {
        let src = element("audiotestsrc").unwrap();
        src.set_property("num-buffers", 50i32);
        src.set_property("samplesperbuffer", rate / 50);
        src.set_property("is-live", true);
        src.set_property_from_str("wave", wave);
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("channels", 2i32)
            .field("rate", rate)
            .field("layout", "interleaved")
            .build();
        let mut stream = AudioPipeline::new(src, &caps).unwrap();
        stream.start().unwrap();
        let chunks = pull(&mut stream).unwrap();
        if wave == "silence" {
            assert_eq!(chunks.len(), 50, "{rate} Hz");
            assert_eq!(stream.gaps(), 50);
            assert_eq!(stream.discontinuities(), 0);
            assert!(chunks.iter().all(|c| c.samples == [0; 320]));
        } else {
            assert_eq!(chunks.len(), 50, "{rate} Hz");
            assert!(
                chunks
                    .iter()
                    .all(|c| c.samples != [0; 320] && !c.discontinuity && !c.gap)
            );
        }
        assert_eq!(stream.sink().dropped(), 0);
    }
}

#[test]
fn canonical_pcm_preserves_every_i16_value() {
    setup();
    let data: Vec<_> = (i16::MIN..=i16::MAX).collect();
    // The last range overlaps to end on a complete chunk, without padding.
    for slice in data
        .chunks_exact(320 * 8)
        .chain(std::iter::once(&data[data.len() - 320 * 8..]))
    {
        let output = canonical_blocks(slice, &[101, 409, 1024]);
        assert!(
            output
                .iter()
                .flat_map(|c| c.samples)
                .eq(slice.iter().copied())
        );
    }
}

#[test]
fn pts_jump_without_flag_is_visible_to_the_consumer() {
    setup();
    let (src, mut stream) = app(&canonical());
    send(&src, vec![1; 640], 16000, 0, 320, false);
    send(&src, vec![2; 640], 16000, 640, 320, false);
    src.end_of_stream().unwrap();
    let chunks = pull(&mut stream).unwrap();
    assert_eq!(chunks.len(), 2);
    assert!(chunks[1].discontinuity);
    assert_eq!(chunks[1].timestamp(), Duration::from_millis(20));
    assert_eq!(chunks[1].pts, Some(Duration::from_millis(40)));
}

#[test]
fn gstreamer_delivers_every_speech_fixture_chunk_to_vad() {
    use voxd::vad::{Detector, Sensitivity};

    setup();
    let (source, mut stream) = app(&canonical());
    // This fixture is unpaced. Exercise VAD with all audio present, leaving
    // the distinct production overflow behaviour to the paced overload test.
    stream.sink().set_leaky_type(gst_app::AppLeakyType::None);
    let pcm = include_bytes!("fixtures/jfk-speech.s16le");
    send(&source, pcm.to_vec(), 16000, 0, pcm.len() as u64 / 2, false);
    source.end_of_stream().unwrap();

    let chunks = pull(&mut stream).unwrap();
    assert_eq!(chunks.len(), 150);
    assert_eq!(stream.sink().dropped(), 0);
    let mut detector = Detector::new(Sensitivity::default());
    let mut speech = 0;
    for chunk in chunks {
        speech += usize::from(detector.classify(chunk).unwrap().speech);
    }
    assert!(speech > 0);
}

#[test]
fn recorded_speech_drains_through_vad_and_finalises_at_eos() {
    use voxd::{
        segmentation::{CaptureEnd, Segmenter, Termination},
        vad::{Detector, Sensitivity},
    };

    setup();
    let (source, mut stream) = app(&canonical());
    stream.sink().set_leaky_type(gst_app::AppLeakyType::None);
    let fixture = include_bytes!("fixtures/jfk-speech.s16le");
    send(
        &source,
        fixture.to_vec(),
        16_000,
        0,
        (fixture.len() / 2) as u64,
        false,
    );
    source.end_of_stream().unwrap();

    let mut detector = Detector::new(Sensitivity::default());
    let mut segmenter = Segmenter::default();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut emitted = 0;
    let mut last_end = Duration::ZERO;
    let mut consume = |done: voxd::segmentation::CompletedSegment| {
        assert!(done.segment.start() >= last_end);
        last_end = done.segment.end();
        for frame in done.segment.frames() {
            let offset = frame.chunk.start_sample as usize * 2;
            let bytes = frame
                .chunk
                .samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes());
            assert!(bytes.eq(fixture[offset..offset + 640].iter().copied()));
        }
        emitted += 1;
    };
    loop {
        assert!(Instant::now() < deadline, "timed out waiting for EOS");
        match stream.poll().unwrap() {
            Delivery::Audio(chunk) => {
                if let Some(done) = segmenter.push(detector.classify(chunk).unwrap()) {
                    consume(done);
                }
            }
            Delivery::Pending => (),
            Delivery::End => break,
        }
    }
    let tail = segmenter.end_capture(CaptureEnd::EndOfStream).unwrap();
    assert_eq!(tail.reason, Termination::EndOfStream);
    consume(tail);
    assert!(emitted > 0);
    assert!(segmenter.end_capture(CaptureEnd::EndOfStream).is_none());
    assert_eq!(stream.chunks() as usize, fixture.len() / 640);
    assert_eq!(stream.sink().dropped(), 0);
    stream.stop().unwrap();
}
