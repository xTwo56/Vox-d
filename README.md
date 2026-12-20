# Vox-d

Vox-d is a local-first voice processing project. The `experiment/gstreamer`
branch evaluates a complete microphone-to-PCM pipeline on Fedora Linux with
PipeWire. The CLI validates and counts chunks, then releases them. It does
not record audio or run speech recognition. The CPAL and Rubato baseline is
on `main` at `bb620b2`.

## Fedora prerequisites

Use Rust 1.85 or newer and GStreamer **1.28 or newer** throughout. The official
Rust bindings use their 0.24 line with the `v1_28` feature for native appsink
leak policy, counters and occupancy. The lockfile selects 0.24.5. The 0.25
line requires Rust 1.92. The following commands target Fedora 44.

Build tools and native development files

```sh
sudo dnf install rust cargo gcc pkgconf-pkg-config glib2-devel gstreamer1-devel gstreamer1-plugins-base-devel
```

Runtime, plugins and desktop sound server

```sh
sudo dnf install gstreamer1 gstreamer1-plugins-base gstreamer1-plugins-good gstreamer1-plugins-bad-free pipewire pipewire-pulseaudio wireplumber
```

Run in a user session with the PulseAudio compatibility service active.
Check each factory individually. The splitter comes from bad-free, Pulse
from good, and the app, converter, resampler and test source from base.

```sh
pkg-config --modversion gstreamer-1.0 gstreamer-base-1.0 gstreamer-app-1.0
for element in pulsesrc audioconvert audioresample capsfilter audiobuffersplit appsink appsrc audiotestsrc; do
    gst-inspect-1.0 "$element" >/dev/null || break
done
gst-inspect-1.0 pulseaudio
cargo build --locked
cargo test --locked
```

The bindings are MIT OR Apache-2.0. Account separately for LGPL GStreamer
libraries and plugins, their notices, and redistribution of any bundled
third-party libraries. Prefer distribution packages and check the deployed
plugin set against [GStreamer licensing guidance](https://gstreamer.freedesktop.org/documentation/frequently-asked-questions/licensing.html).
There is no requirement for a codec pack or the full collection of plugins.

## CLI and device model

```sh
cargo run --locked -- devices
cargo run --locked -- config
cargo run --locked -- config --device 'pulse:<name from devices>'
cargo run --locked -- capture --device 'pulse:<name from devices>' --sample-rate 48000 --channels 2 --sample-format f32
```

The [Pulse provider](https://gstreamer.freedesktop.org/documentation/pulseaudio/index.html)
supplies source names, descriptions, default status, advertised caps and
removal messages. A single provider avoids duplicate entries from a
multi-provider DeviceMonitor. The exact Pulse source name is prefixed with
`pulse:`. ALSA IDs from the baseline are incompatible. Names may change
when profiles change. Selection requires a unique eligible default or an
exact explicit ID. No arbitrary fallback is used. The same filter excludes
monitor and loopback labels in IDs, descriptions, node names and device
classes for both selection modes. Metadata cannot reveal all custom virtual
routes. Check the session graph when source provenance matters.

[pulsesrc](https://gstreamer.freedesktop.org/documentation/pulseaudio/pulsesrc.html)
works with the existing PipeWire Pulse service and provides an explicit
device property, reported source buffer times and a current-device check.
Direct pipewiresrc (optional Fedora `pipewire-gstreamer`) uses target-object
and requires a separate policy for default nodes, identifiers and routing.
autoaudiosrc can choose another backend. alsasrc can address hardware
outside desktop policy. Neither is an automatic fallback in this experiment.

Options constrain the **source pad**. Supported spellings are `i16`, `i24`
(packed), `i32`, `u8` and `f32`, using little endian for multibyte formats.
The parser rejects incompatible formats. Omitted fields remain negotiable.
The server may itself convert hardware audio. The CLI cannot infer the
physical microphone format from the source pad.

`config` checks advertised caps and constructs and links the pipeline
without starting recording. Only `capture` can confirm negotiation. It
reports the requested source, actual negotiated source and verified
canonical output. Negotiation can still fail on startup.

## Streaming contract

```text
pulsesrc → requested capsfilter → audioconvert → audioresample
         → S16LE / 16000 Hz / mono / interleaved capsfilter
         → audiobuffersplit → bounded appsink → Rust consumer
```

- [audioconvert](https://gstreamer.freedesktop.org/documentation/audioconvert/index.html)
  uses native channel-position mixing. Ordinary stereo is averaged. Other
  layouts can have different weights. Dithering is disabled to preserve
  exact digital silence. Conversion to mono S16 can precede resampling.
- [audioresample](https://gstreamer.freedesktop.org/documentation/audioresample/index.html)
  uses the Kaiser default at quality 6 of 10. This trades filter cost and
  delay for stopband rejection. No second application resampler runs.
- [audiobuffersplit](https://gstreamer.freedesktop.org/documentation/audiobuffersplit/index.html)
  uses 1/50 second, strict buffer size, gapless disabled, a one-sample
  timestamp alignment threshold and zero discontinuity wait. Short tails at
  EOS and discontinuities are discarded. The splitter does not report their
  exact count. No application padding is added.
- [appsink](https://gstreamer.freedesktop.org/documentation/app/appsink.html)
  has eight slots, downstream leaking, no clock wait, no retained last sample
  and no EOS wait for a stalled consumer. It drops the oldest queued audio
  when full, keeping recent speech at the cost of lost words. There is no
  additional [queue](https://gstreamer.freedesktop.org/documentation/coreelements/queue.html),
  which would create another streaming thread and buffering boundary.
- The eight slots hold 160 ms or 5,120 PCM bytes. The Pulse source requests
  40 ms and a 10 ms period, targeting about 200 ms combined. Actual source
  settings are printed in microseconds. This budget excludes server and
  device buffering, resampler history, a partial splitter block, in-flight
  data, allocation overhead and the chunk currently owned by Rust.
  It is neither a latency measurement nor a hard end-to-end deadline.

The CLI thread pulls samples with a 20 ms timeout. Each mapped sample is
checked for fixed canonical caps, 640 bytes and 20 ms duration. Rust decodes
the borrowed bytes directly into one owned `AudioChunk` containing 320 i16
samples. The map is released before delivery. No audio channel, second
chunk assembler or application DSP worker is needed. Expensive consumer
work can cause appsink drops. Native conversion itself still has to keep up.

Sequence and sample position start at zero and count delivered audio only.
`timestamp()` uses integer sample positions. `pts` preserves optional
pipeline presentation time, including observable gaps. It is not a hardware
wall clock. A discontinuity marks a PTS jump, a subsequent DISCONT flag or
loss before the first pull. The usual first DISCONT establishes the origin.
The aggregate drop count remains useful when PTS is missing. Missing timing
and upstream loss can prevent exact gap localisation. Start a new recognition
segment at a discontinuity.

### GAP buffers and continuity

GStreamer 1.28.9's [audioresample GAP path](https://github.com/GStreamer/gstreamer/blob/1.28.9/subprojects/gst-plugins-base/gst/audioresample/gstaudioresample.c#L761-L867)
can produce a duration shorter than the PCM payload. At 48 kHz the first
20 ms GAP input produced 272 samples (17 ms) labelled 11 ms. The next PTS
triggered the strict splitter to discard those 272 samples. EOS left 48
more. Repeated transitions also affected the following tones.

Vox-d checks timed GAP buffers after conversion to mono S16LE. For a
readable, nonempty, all-zero payload without a corruption flag, it saves the
interval and temporarily clears GAP so the native resampler processes the
actual PCM and filter history. The splitter output probe marks complete,
entirely silent chunks inside that interval as GAP. Filter tails and mixed
chunks keep their audio. Only the latest contiguous interval is retained,
so closely spaced intervals shorter than the processing delay may lose
metadata. DISCONT resets the interval. Untimed buffers follow native handling.
Ordinary zeros do not establish a GAP interval. A GAP event has no PCM
payload and passes through untouched. Missing audio and queue drops still
use the discontinuity and loss policy above.

The unpaced continuity tests use bounded backpressure to exclude test
consumer starvation. They compare marked and unmarked PCM sample for
sample across 1, 10 and 60 seconds. The separate paced overload test uses
the production drop policy.

## Control, metrics and failure policy

The CLI checks the pipeline bus and provider bus between pulls, recalculates
latency when requested and fails on a pipeline error, clock loss, microphone
removal, observed reroute, unexpected EOS or five seconds without complete
audio. Route checks run at the first chunk and approximately once per second
when the backend reports a current device. No automatic restart is attempted.

Ctrl+C requests EOS. The consumer drains remaining complete samples until
the bus reports EOS and appsink is empty. The CLI allows one second to
drain and requests NULL on exit, including ordinary errors. An independent
watchdog uses a single-slot progress signal without audio. If a blocked
native call, consumer or output pipe prevents progress for eight seconds,
or shutdown stalls for three seconds after interruption, the process exits
with status 124. The watchdog checks at 100 ms intervals. This last resort
can lose pending output and bypass Rust destructors. It is specific to the
CLI. Users of the library own their own deadlines.

Periodic and final counters are sink arrivals, pulled buffers, delivered
frames and chunks, processed milliseconds, current queue occupancy, drops,
GAP buffers, discontinuities and last PTS. They are sampled separately.
Upstream loss is unknown. Runtime errors terminate the session and are
reported on stderr. Startup measures PLAYING request to first validated
chunk and route check. Shutdown measures EOS request through NULL. Neither
includes device discovery or an external recognizer.

## Verification

`tests/pipeline.rs` uses finite appsrc fixtures and paced audiotestsrc streams
without a microphone. It covers PCM ordering, sizes, timestamps, loss,
signal fidelity, negotiation failure, EOS and teardown. The phase test
allows less than 0.1 output sample of fixed offset at 1 kHz and requires
RMS residual and 11 kHz alias below 0.001 full scale away from signal edges.
The overload test stalls consumption while 24 paced buffers arrive and
checks exactly which eight remain after the first pull.

For a separate physical smoke check, confirm the intended microphone in
`voxd devices`, run capture with and without overrides, check the verified
caps and counters, then press Ctrl+C. Repeat with a removable microphone
and unplug it. Check that capture exits with an error instead of silently
changing devices. A virtual fixture cannot establish these hardware results.
