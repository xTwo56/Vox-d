<h1 align="center">Vox-d</h1>
<p align="center">Local voice input and transcription for the Linux desktop</p>

## Contents

- [Overview](#overview)
- [Features](#features)
- [Architecture](#architecture)
- [Technology Stack](#technology-stack)
- [Prerequisites](#prerequisites)
- [Installation](#installation)
- [Configuration](#configuration)
- [Usage](#usage)
- [Roadmap](#roadmap)

## Overview

Vox-d is a local-first, voice-driven desktop assistant project inspired by
Skydive. Vox-d currently provides the voice input and transcription
layer. Audio capture, speech detection and recognition run on the local CPU.
Desktop actions are planned.

## Features

- List and select microphones through the PulseAudio interface.
- Capture and validate microphone audio, with optional level, speech and
  segmentation diagnostics.
- Transcribe microphone speech continuously or transcribe a local WAV file
  using a multilingual Whisper Tiny or Base model. English translation is optional.
- Run continuous recognition as a single-instance foreground daemon. Daemon
  mode reports lifecycle and capture diagnostics on stderr and discards transcript text.

## Architecture

```mermaid
flowchart LR
    mic["Microphone via PipeWire Pulse"] --> gst["GStreamer: convert, resample, split"]
    gst --> sink["Appsink: 16 kHz mono S16LE, 20 ms chunks"]
    sink --> vad["WebRTC VAD"]
    vad --> segment["Speech segmentation"]
    segment --> queue["Bounded ASR request queue"]
    queue --> whisper["Whisper CPU worker"]
    whisper --> results["Bounded result queue"]
    results --> delivery["listen: stdout · daemon: discard"]
```

Capture stays responsive by dropping the oldest audio buffer when appsink
fills and rejecting new segments when the ASR request queue fills. Accepted
transcripts are delivered in order. On SIGINT or SIGTERM, continuous modes
finish capture, submit eligible speech and drain accepted work. Native calls
and blocked output can delay shutdown.

## Technology Stack

| Component | Technology |
| --- | --- |
| CLI and runtime | Rust, `ctrlc` for signals, `nix` for daemon locking |
| Audio | GStreamer and PipeWire's PulseAudio compatibility service |
| Speech detection | WebRTC VAD via `webrtc-vad` |
| Recognition | `whisper-rs` and bundled whisper.cpp |
| Configuration | Serde, TOML and XDG directories |

## Prerequisites

The commands below target Fedora Workstation 44 and require Rust 1.88 or newer
and GStreamer 1.28 or newer. Live capture needs a user audio session with
PipeWire Pulse running.

```sh
sudo dnf install git rust cargo gcc gcc-c++ cmake clang clang-devel \
  pkgconf-pkg-config glib2-devel gstreamer1-devel gstreamer1-plugins-base-devel \
  gstreamer1-plugins-base gstreamer1-plugins-good gstreamer1-plugins-bad-free \
  pipewire pipewire-pulseaudio wireplumber
pkg-config --modversion gstreamer-1.0 gstreamer-app-1.0
```

## Installation

```sh
git clone https://github.com/xTwo56/Vox-d.git
cd Vox-d
cargo install --locked --path .
export PATH="$HOME/.cargo/bin:$PATH"
voxd --version
```

For transcription, download the official multilingual Base model with
`curl`. Vox-d checks model checksums at load time. Microphone diagnostics
work without a model.

```sh
mkdir -p "$HOME/.local/share/voxd"
export VOXD_ASR_MODEL="$HOME/.local/share/voxd/ggml-base.bin"
curl --fail --location --output "$VOXD_ASR_MODEL" \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin
```

## Configuration

Vox-d reads `$XDG_CONFIG_HOME/voxd/config.toml` and uses
`~/.config/voxd/config.toml` when `XDG_CONFIG_HOME` is unset, empty or relative.
The default file is optional. Use `--config <path>` to select a different file.
Precedence runs from CLI flags through environment variables and TOML to
built-in defaults, field by field.

```sh
voxd config --print-default
voxd config --init
voxd config --resolved
```

`--init` creates a file and preserves any existing destination.
`--resolved` displays effective settings without opening a microphone or
loading a model. Set `model` under `[asr]`, export `VOXD_ASR_MODEL` as shown
above, or pass `--model` for recognition. Relative model paths resolve from
the working directory. The generated file covers VAD, segmentation, ASR,
draining and diagnostics, with capture constraints left unset.

## Usage

List microphones, check the default device and start live transcription.
Stop with Ctrl+C. Select a specific input by appending `--device` and a
full `pulse:` ID from `voxd devices`.

```sh
voxd devices
voxd config
voxd listen
```

Use `voxd capture` for capture diagnostics. To transcribe an existing WAV
file, run the following in Bash and enter its path at the prompt.

```bash
read -r -p 'WAV file path: ' wav_path
wav_path=$(realpath -e -- "$wav_path") && voxd transcribe "$wav_path"
```

Run recognition in the foreground with transcript text discarded.

```sh
voxd daemon
```

Daemon mode requires an existing, user-owned `XDG_RUNTIME_DIR` with mode
`0700`. It holds an exclusive lock at `$XDG_RUNTIME_DIR/voxd/daemon.lock`
through shutdown. A second daemon using the same directory exits immediately
with a contention diagnostic. Leave the lock file in place. The OS releases
the lock when the process exits.

### Daemon lifecycle

The daemon enters `Running` after the first verified audio chunk. Pause and
resume are internal Rust controls only. There is no CLI or IPC endpoint.
The capture thread serializes requests and acknowledges repeated requests
for the current state without reopening or closing the microphone again.

- **Pause** drops unfinished speech and queued audio, requests cancellation
  of active inference and suppresses late results. The daemon acknowledges
  `Paused` after releasing the microphone. The model, worker and lock stay
  live. A capture teardown failure fails the daemon.
- **Resume** returns to `Starting`, reopens the configured input and verifies
  negotiation with fresh audio continuity, VAD and segmentation state.
  A failed attempt reports the cause and leaves the daemon paused until
  another explicit request.
- **Shutdown** via SIGINT or SIGTERM works in either state. Running capture
  flushes eligible speech. Paused shutdown joins the worker without
  reopening the device. Native calls can delay cancellation and final joins.

## Roadmap

- **Implemented** — local audio capture, speech detection and transcription.
- **Implemented** — typed configuration, foreground daemon lifecycle and instance locking.
- **Planned** — local IPC and service integration.
- **Planned** — voice-driven desktop actions.
