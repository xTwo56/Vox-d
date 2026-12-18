# Vox-d

Vox-d is a local-first voice processing project written in Rust, with Fedora Linux as its initial target.

## Prerequisites

Vox-d requires Rust 1.85 or newer and Cargo. On Linux, device discovery uses the ALSA backend in [CPAL 0.17.3](https://docs.rs/crate/cpal/0.17.3/source/README.md). Building requires a system linker and the ALSA development files, which CPAL's ALSA dependency locates through `pkg-config`.

```sh
sudo dnf install rust cargo gcc alsa-lib-devel pkgconf-pkg-config
```

## Build, run, and test

```sh
cargo build
cargo run
cargo test
```

`voxd` and `voxd --help` print the same short usage line. `voxd --version` prints the package name and version. Unexpected arguments produce an error on stderr and a nonzero exit status.

`voxd devices` prints the backend and each exposed input device's display name, device ID, default channel count, and default sample rate. Missing fields are shown as `unavailable`. It labels the default input when there is one matching device ID, or reports it separately. With ALSA, the default may appear as a logical `default` device. The command queries metadata only.

## Inspect a capture configuration

```sh
cargo run -- config
cargo run -- config --device '<id from voxd devices>'
cargo run -- config --sample-rate 48000 --channels 2 --sample-format f32
```

`voxd config` uses the system default input unless you pass a device ID from `voxd devices`. It prefers 16,000 Hz, mono, signed 16-bit PCM (`i16`) and falls back to the selected device's default configuration if the preferred combination is unsupported.

You can combine `--device`, `--sample-rate`, `--channels`, and `--sample-format`. Configuration overrides replace the corresponding fields of the automatic choice. The resulting combination must match a supported input configuration, including its sample-rate range. Run `voxd --help` for accepted format names. Available formats depend on the device.

The output reports the selected input, effective configuration, and whether the automatic choice fell back to the device default. It indicates that downstream conversion is required if the effective sample rate, channel count, or sample format differs from the preferred configuration. The command queries capabilities without creating a capture stream.

## Fedora device smoke check

Connect a microphone or enable a built-in one, then run `cargo run -- devices`. Check for `Audio backend: ALSA` and the microphone or its ALSA input entry. Check that the default is labeled or reported separately, and that missing metadata is shown as `unavailable`. With no inputs exposed by ALSA, `No input devices found.` is a successful result.

Run `cargo run -- config` to inspect the system default input, then repeat with `--device` and a reported ID to check explicit selection.

## Verify continuous microphone capture on Fedora

Run `cargo run -- devices` and identify your microphone. Start capture with
`cargo run -- capture` for the default input, or copy the microphone's device ID
into the command below. Capture accepts the same configuration overrides as
`voxd config`.

```sh
cargo run -- capture --device '<id from voxd devices>' --sample-rate 16000 --channels 1 --sample-format i16
```

Check the selected input and effective configuration at startup. Within a few
seconds, elapsed time and cumulative callback, sample, and frame counts should
advance. One frame contains one sample per channel. For stereo input, the final
sample count should be twice the frame count. The overflow count reflects input
overruns reported by CPAL. Press Ctrl+C and check for the final totals and return
to the shell.

Capture uses the backend's default buffer size and processes borrowed blocks in
their negotiated PCM format. It retains only counters. DSD capture is unsupported.

## Streaming audio normalisation

On Linux, construct `voxd::normalise::Normaliser::new(config)` with the negotiated
`voxd::CaptureConfig`. Call `process(&samples, &mut output)` with borrowed
interleaved slices matching the configured PCM type. Each call appends available
16 kHz mono i16 samples to the caller's `Vec<i16>`. Consume and clear that vector
to reuse its capacity. The normaliser owns one stream's state. It runs synchronously
outside the capture callback. Live pipeline integration is deferred to Stage 8.

Canonical input passes through exactly. Other input uses CPAL's sample conversions
to f32, centring unsigned PCM on its midpoint and scaling signed PCM by the
magnitude of its minimum. NaN becomes silence. Values outside [-1, 1], including
infinities, clip to the nearest endpoint. A running sum and channel count carry
partial frames across calls. Each complete frame yields the arithmetic mean of
its channels. After optional filtering, samples are multiplied by 32768, rounded
to nearest (ties away from zero) and saturated to the i16 range.

The supported range is 8000–192000 Hz to bound FFT memory. At 16000 Hz conversion
skips resampling. Otherwise rubato's single-channel `FftFixedInOut<f32>` applies
a Blackman-Harris² windowed sinc low-pass filter with FFT overlap-add. It rounds
the requested 20 ms input block up to an exact integer rate ratio. At 44100 and
48000 Hz, 882 and 960 input frames respectively produce 320 output frames.
The first block must fill before output starts. The normaliser skips rubato's
initial delay of half an output block (160 samples or 10 ms at these rates).
Unusual rates relatively prime to 16000 can require a full second per block.
The FFT workspace, overlap, one mono input block and one output block are reused
even when a call supplies many blocks.

Call `flush(&mut output)` at end of stream. It discards any incomplete channel
frame, zero-pads the filter input, drains delayed audio and resets the stream.
Only the final partial block needs rounding, so total output is the nearest
integer to `complete_frames * 16000 / input_rate` (ties up). Calling `reset()`
directly discards pending audio and filter history without emitting samples.

## Fixed-duration audio chunks

Feed normalised samples to `voxd::chunk::Chunker::process(&samples, emit)`.
The chunker borrows the input only for the call. It keeps one fixed array and
counters, with no heap allocation or output queue. The callback runs synchronously
and takes ownership of each `AudioChunk` as soon as it is complete. It can
consume the chunk immediately or move it downstream. Empty slices have no effect.

Each chunk owns `[i16; 320]`, exactly 20 ms of 16 kHz mono PCM. The first
chunk has `sequence` and `start_sample` equal to zero. Each subsequent chunk
advances by one sequence number and 320 samples. `timestamp()` returns a
`Duration` measured from the first normalised sample. It converts the integer
sample position directly, so timing is independent of callback arrival times
and does not accumulate rounding errors.

At end of stream, flush the normaliser and pass its remaining output through
the chunker before calling `finish()`. This discards any trailing 0–319 samples
without padding, returns the discarded count and resets both indices for the
next stream. Use `reset()` to abandon a stream and its partial chunk immediately.
