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

## Fedora device smoke check

Connect a microphone or enable a built-in one, then run `cargo run -- devices`. Check for `Audio backend: ALSA` and the microphone or its ALSA input entry. Check that the default is labeled or reported separately, and that missing metadata is shown as `unavailable`. With no inputs exposed by ALSA, `No input devices found.` is a successful result.
