#![cfg(target_os = "linux")]

use cpal::{FromSample, I24, SizedSample, U24};
use voxd::{CaptureConfig, PREFERRED, normalise::Normaliser};

fn convert<T: SizedSample>(rate: u32, channels: u16, data: &[T], sizes: &[usize]) -> Vec<i16>
where
    f32: FromSample<T>,
    i16: FromSample<T>,
{
    let mut n = Normaliser::new(CaptureConfig {
        sample_rate: rate,
        channels,
        sample_format: T::FORMAT,
    })
    .unwrap();
    let mut output = Vec::new();
    let mut rest = data;
    for &size in sizes.iter().cycle() {
        let (block, tail) = rest.split_at(size.min(rest.len()));
        n.process(block, &mut output).unwrap();
        rest = tail;
        if rest.is_empty() {
            break;
        }
    }
    n.flush(&mut output).unwrap();
    output
}

#[test]
fn passthrough() {
    let data: Vec<_> = (i16::MIN..=i16::MAX).collect();
    let mut out = vec![42];
    let mut n = Normaliser::new(PREFERRED).unwrap();
    n.process(&data, &mut out).unwrap();
    assert_eq!(out[0], 42);
    assert_eq!(&out[1..], data);
}

#[test]
fn pcm_scaling() {
    macro_rules! check {
        ($samples:expr, $expected:expr) => {
            assert_eq!(convert(16000, 1, &$samples, &[1]), $expected);
        };
    }
    check!([i8::MIN, 0, 127], [-32768, 0, 32512]);
    check!([0u8, 128, 255], [-32768, 0, 32512]);
    let full = [-32768, 0, 32767];
    check!([0u16, 32768, u16::MAX], full);
    check!(
        [
            I24::new(-(1 << 23)).unwrap(),
            I24::new(0).unwrap(),
            I24::new((1 << 23) - 1).unwrap()
        ],
        full
    );
    check!(
        [
            U24::new(0).unwrap(),
            U24::new(1 << 23).unwrap(),
            U24::new((1 << 24) - 1).unwrap()
        ],
        full
    );
    check!([i32::MIN, 0, i32::MAX], full);
    check!([0u32, 1 << 31, u32::MAX], full);
    check!([i64::MIN, 0, i64::MAX], full);
    check!([0u64, 1 << 63, u64::MAX], full);
    check!(
        [-2f32, -1., -0.5, 0., 0.5, 1., 2.],
        [-32768, -32768, -16384, 0, 16384, 32767, 32767]
    );
    check!([f64::NEG_INFINITY, f64::NAN, f64::INFINITY], full);
}

#[test]
fn interleaved_frames() {
    assert_eq!(
        convert(16000, 2, &[100i16, -100, 10, 20, -300, 300, 5], &[1, 2]),
        [0, 15, 0]
    );
    assert_eq!(
        convert(
            16000,
            3,
            &[0f32, 0.5, 1., -1., 0., 0.25, 1., 1.],
            &[2, 0, 1]
        ),
        [16384, -8192]
    );
}

fn sine(rate: u32, hz: f64) -> Vec<f32> {
    (0..rate)
        .map(|i| (0.5 * (std::f64::consts::TAU * hz * i as f64 / rate as f64).sin()) as f32)
        .collect()
}

#[test]
fn filter_response() {
    let reference = sine(16000, 1000.);
    for rate in [44100, 48000] {
        for hz in [1000., 11000.] {
            let output = convert(rate, 1, &sine(rate, hz), &[997]);
            assert_eq!(output.len(), 16000);
            // Exclude 20 ms at each zero-padded edge. 0.001 RMS (-60 dBFS)
            // allows FFT and quantisation error but rejects aliasing or a sample shift.
            let error: f64 = (320..15680)
                .map(|i| {
                    let expected = if hz == 1000. { reference[i] as f64 } else { 0. };
                    (output[i] as f64 / 32768. - expected).powi(2)
                })
                .sum();
            let rms = (error / 15360.).sqrt();
            eprintln!("{rate} Hz input, {hz} Hz tone: RMS error {rms:.8}");
            assert!(rms < 0.001);
        }
    }
}

#[test]
fn fragmentation_and_tail() {
    for rate in [8000, 22050, 44100, 48000, 96000] {
        let data: Vec<_> = sine(rate, 1000.)
            .into_iter()
            .flat_map(|s| [s, 0.25 * s])
            .take(13735)
            .collect();
        let whole = convert(rate, 2, &data, &[data.len()]);
        assert_eq!(
            whole.len(),
            (6867 * 16000 + rate as usize / 2) / rate as usize
        );
        assert_eq!(whole, convert(rate, 2, &data, &[1, 7, 0, 2034, 51, 4]));
    }
}

#[test]
fn flush_rounds_half_samples_up_across_block_boundaries() {
    // At 32 kHz, two input frames make one sample and a block holds 640 frames.
    for frames in [0, 1, 319, 320, 321, 639, 640, 641, 1279] {
        let input = vec![10000i16; frames];
        let output = convert(32000, 1, &input, &[73]);
        assert_eq!(output.len(), frames.div_ceil(2), "{frames} frames");
        if let Some(&last) = output.last() {
            assert!(last > 4000, "{frames} frames ended with {last}");
        }
    }
}

#[test]
fn long_silence() {
    let mut n = Normaliser::new(CaptureConfig {
        sample_rate: 44100,
        ..PREFERRED
    })
    .unwrap();
    let mut output = Vec::new();
    let mut total = 0;
    for _ in 0..1000 {
        n.process(&[0i16; 4093], &mut output).unwrap();
        total += output.len();
        assert!(output.iter().all(|&s| s == 0));
        output.clear();
    }
    n.flush(&mut output).unwrap();
    assert!(output.iter().all(|&s| s == 0));
    assert_eq!(
        total + output.len(),
        ((4093000u64 * 16000 + 22050) / 44100) as usize
    );
}

#[test]
fn reset_and_flush() {
    let mut n = Normaliser::new(CaptureConfig {
        sample_rate: 48000,
        channels: 2,
        ..PREFERRED
    })
    .unwrap();
    let mut out = Vec::new();
    n.process(&[10000i16; 2001], &mut out).unwrap();
    n.reset();
    out.clear();
    n.process(&[0i16; 11], &mut out).unwrap();
    assert!(out.is_empty());
    n.flush(&mut out).unwrap();
    n.flush(&mut out).unwrap();
    assert_eq!(out, [0, 0]);
    n.process(&[9000i16; 1920], &mut out).unwrap();
    assert_eq!(out.len(), 162);
    n.flush(&mut out).unwrap();
    assert_eq!(out.len(), 322);
    assert!(out[321] > 4000);
}

#[test]
fn invalid_inputs() {
    assert!(
        Normaliser::new(CaptureConfig {
            channels: 0,
            ..PREFERRED
        })
        .is_err()
    );
    assert!(
        Normaliser::new(CaptureConfig {
            sample_rate: 0,
            ..PREFERRED
        })
        .is_err()
    );
    assert!(
        Normaliser::new(CaptureConfig {
            sample_format: cpal::SampleFormat::DsdU8,
            ..PREFERRED
        })
        .is_err()
    );
    assert!(
        Normaliser::new(PREFERRED)
            .unwrap()
            .process(&[0u16], &mut vec![])
            .is_err()
    );
}
