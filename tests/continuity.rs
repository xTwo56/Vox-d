#![cfg(target_os = "linux")]
use gst::{BufferFlags, ClockTime, prelude::*};
use gst_app::{AppLeakyType, AppSrc, AppSrcCallbacks};
use std::time::{Duration, Instant};
use voxd::pipeline::{AudioPipeline, Delivery};

#[derive(Clone, Copy, Debug)]
enum Signal {
    Silence,
    Tone,
    LeadingGap,
    TrailingGap,
    Bursts,
}

impl Signal {
    fn active(self, index: usize, count: usize) -> bool {
        match self {
            Self::Silence => false,
            Self::Tone => true,
            Self::LeadingGap => index >= count / 2,
            Self::TrailingGap => index < count / 2,
            // Alternate 50 ms intervals, crossing both chunk centres and edges.
            Self::Bursts => index / 5 % 2 == 1,
        }
    }
}

fn run(rate: usize, seconds: usize, signal: Signal, mark: bool) -> Vec<i16> {
    let ms = if matches!(signal, Signal::Bursts) {
        10
    } else {
        20
    };
    gst::init().unwrap();
    let frames = rate * ms / 1000;
    let count = seconds * 1000 / ms;
    let caps = gst::Caps::builder("audio/x-raw")
        .field("rate", rate as i32)
        .field("format", "F32LE")
        .field("channels", 2i32)
        .field("layout", "interleaved")
        .build();
    let mut index = 0;
    let tone: Vec<_> = (0..frames)
        .flat_map(|i| {
            let s = (0.5 * (std::f64::consts::TAU * 1000. * i as f64 / rate as f64).sin()) as f32;
            [s, s].into_iter().flat_map(f32::to_le_bytes)
        })
        .collect();
    let zero = vec![0; frames * 8];
    let source = AppSrc::builder()
        .format(gst::Format::Time)
        .caps(&caps)
        .callbacks(
            AppSrcCallbacks::builder()
                .need_data(move |src, _| {
                    if index == count {
                        src.end_of_stream().unwrap();
                        return;
                    }
                    let active = signal.active(index, count);
                    let mut buf = gst::Buffer::from_mut_slice(if active {
                        tone.clone()
                    } else {
                        zero.clone()
                    });
                    let b = buf.get_mut().unwrap();
                    b.set_pts(ClockTime::from_mseconds((index * ms) as u64));
                    b.set_duration(ClockTime::from_mseconds(ms as u64));
                    if !active && mark {
                        b.set_flags(BufferFlags::GAP);
                    }
                    index += 1;
                    src.push_buffer(buf).unwrap();
                })
                .build(),
        )
        .build();
    let mut stream = AudioPipeline::new(source.upcast(), &caps).unwrap();
    // Unpaced input must backpressure upstream. The separate paced
    // overload test exercises the production drop-oldest behaviour.
    stream.sink().set_leaky_type(AppLeakyType::None);

    stream.start().unwrap();
    let mut pcm = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "EOS timeout");
        match stream.poll().unwrap() {
            Delivery::Pending => continue,
            Delivery::End => break,
            Delivery::Audio(chunk) => {
                assert_eq!(
                    chunk.pts,
                    Some(Duration::from_millis(pcm.len() as u64 / 16))
                );
                assert_eq!(chunk.start_sample, pcm.len() as u64);
                assert!(!chunk.discontinuity);
                if chunk.gap {
                    assert!(mark);
                    assert_eq!(chunk.samples, [0; 320]);
                }
                pcm.extend(chunk.samples);
            }
        }
    }
    assert_eq!(stream.sink().dropped(), 0);
    assert_eq!(stream.chunks(), seconds as u64 * 50);
    assert_eq!(pcm.len(), seconds * 16000);
    if matches!(signal, Signal::Silence) {
        assert!(pcm.iter().all(|&x| x == 0));
        assert_eq!(stream.gaps(), if mark { stream.chunks() } else { 0 });
    }
    pcm
}

#[test]
fn continuous_silence_and_tone() {
    for rate in [16000, 44100, 48000] {
        for seconds in [1, 10, 60] {
            run(rate, seconds, Signal::Silence, false);
            run(rate, seconds, Signal::Silence, true);
            let tone = run(rate, seconds, Signal::Tone, false);
            assert!(
                tone.chunks_exact(320)
                    .all(|block| block.iter().any(|&x| x > 12000))
            );
        }
    }
}

#[test]
fn gap_transitions_preserve_tone_positions_and_filter_tails() {
    for rate in [16000, 44100, 48000] {
        for signal in [Signal::LeadingGap, Signal::TrailingGap, Signal::Bursts] {
            for seconds in [1, 10, 60] {
                let reference = run(rate, seconds, signal, false);
                let marked = run(rate, seconds, signal, true);
                // Same input bytes and timestamps. Every delivered sample,
                // including the filter's response at each edge, must agree.
                assert!(marked == reference, "{rate} Hz {seconds}s {signal:?}");
                for (i, window) in marked.chunks_exact(800).enumerate() {
                    // 1 kHz has its first positive peak four samples after
                    // onset. Allow one sample for the resampler phase.
                    let active = match signal {
                        Signal::LeadingGap => i >= seconds * 10,
                        Signal::TrailingGap => i < seconds * 10,
                        Signal::Bursts => i % 2 == 1,
                        _ => unreachable!(),
                    };
                    if active {
                        let peak = (0..8).max_by_key(|&j| window[j]).unwrap();
                        assert!(peak.abs_diff(4) <= 1 && window[peak] > 15000);
                    } else {
                        assert!(window[100..700].iter().all(|&x| x == 0));
                    }
                }
            }
        }
    }
}
