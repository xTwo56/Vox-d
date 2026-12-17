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
