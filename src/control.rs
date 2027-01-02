use crate::output::{Level, Output};
use std::{
    io::{self, Read},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};
use voxd::ipc::{
    self, framing,
    protocol::{Event, Method, Outcome, Request, Response, ResultValue, VERSION},
};

// A single request per CLI connection. Bound the whole response even when
// a peer trickles bytes just before successive socket timeouts.
struct ReplyReader<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl Read for ReplyReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(bytes)
    }
}

fn exchange(stream: &UnixStream, request: &Request, timeout: Duration) -> io::Result<Response> {
    let mut peer = ReplyReader {
        stream,
        deadline: Instant::now() + timeout,
    };
    peer.stream.set_write_timeout(Some(timeout))?;
    framing::write_message(&mut peer.stream, request)?;
    framing::read_message(&mut peer)
}

pub fn run(output: Output, name: &str) -> Result<(), String> {
    let request = Request {
        version: VERSION,
        id: 1,
        method: Method::from(name.to_owned()),
    };
    let stream = ipc::connect().map_err(|e| {
        format!("Daemon unavailable: {e}\nHint: Check that `voxd daemon` is running.")
    })?;
    output.diagnostic(Level::Verbose, format_args!("Connected to voxd.sock"));
    let response =
        exchange(&stream, &request, Duration::from_secs(12)).map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                format!("{name} timed out. Check `voxd status` before retrying.")
            }
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset => {
                format!("Daemon disconnected before confirming {name}. Check `voxd status` before retrying.")
            }
            _ => format!("Daemon request failed: {e}"),
        })?;
    if response.version != VERSION || response.id != Some(request.id) {
        return Err("Unexpected daemon response version or request ID".into());
    }
    output.diagnostic(
        Level::Debug,
        format_args!("IPC version={} id={} method={name}", VERSION, request.id),
    );
    let result = match response.outcome {
        Outcome::Error { error } => return Err(error.message),
        Outcome::Ok { result } => result,
    };
    match (request.method, result) {
        (Method::Subscribe, ResultValue::Subscribed) => subscribe(output, stream),
        (
            Method::Status,
            ResultValue::Status {
                state,
                uptime_secs,
                microphone_active,
            },
        ) => {
            let activity = if microphone_active {
                "active"
            } else {
                "inactive"
            };
            output.result(format_args!(
                "State       {state:?}\nUptime      {uptime_secs} s\nMicrophone  {activity}\n"
            ))
        }
        (Method::Stats, ResultValue::Stats(stats)) => print_stats(output, &stats),
        (Method::Pause, ResultValue::Paused) => output.result(format_args!("Paused\n")),
        (Method::Resume, ResultValue::Running) => output.result(format_args!("Running\n")),
        (Method::Stop, ResultValue::ShutdownRequested) => {
            output.result(format_args!("Shutdown requested\n"))
        }
        _ => Err("Unexpected daemon response for this command".into()),
    }
}

fn print_stats(output: Output, stats: &voxd::metrics::Snapshot) -> Result<(), String> {
    let c = &stats.capture;
    let r = &stats.recovery;
    let i = &stats.ipc;
    output.result(format_args!(
        "Uptime         {} s\nAudio          {} chunks, {} dropped buffers\nSpeech         {} frames, {} segments\n",
        stats.uptime_secs, c.chunks, c.dropped_buffers, c.speech_frames, c.segments,
    ))?;
    if let Some(a) = &stats.asr {
        output.result(format_args!(
            "Transcription  {} completed, {} failed\n",
            a.completed, a.failed
        ))?;
    } else {
        output.result(format_args!("Transcription  unavailable\n"))?;
    }
    output.result(format_args!(
        "Recovery       {} failures, {} recoveries\nIPC            {} requests\n",
        r.failures, r.recoveries, i.requests,
    ))?;
    if output.enabled(Level::Verbose) {
        output.result(format_args!(
            "\nCapture        {} gaps, {} discontinuities, {} non-speech frames\nSegmentation   {} rejected, {} splits, {} interrupted\nIPC            {} connections, {} limited, {} expired\n",
            c.gap_chunks, c.discontinuities, c.non_speech_frames, c.rejected_segments,
            c.split_segments, c.interrupted_segments, i.connections, i.limited, i.expired,
        ))?;
        if let Some(a) = &stats.asr {
            output.result(format_args!(
                "ASR queue      {} submitted, {} rejected, high watermark {}\nASR results    {} empty, {} discarded\n",
                a.submitted, a.rejected, a.queue_high_watermark, a.empty, a.discarded,
            ))?;
        }
    }
    if output.enabled(Level::Debug) {
        output.result(format_args!(
            "IPC errors     {} unauthorized, {} invalid\n",
            i.unauthorized, i.invalid
        ))?;
        for (label, timing) in [
            (
                "Queue wait",
                stats.asr.as_ref().and_then(|a| a.queue_wait.as_ref()),
            ),
            (
                "Inference",
                stats.asr.as_ref().and_then(|a| a.inference.as_ref()),
            ),
        ] {
            if let Some(t) = timing {
                output.result(format_args!(
                    "{label:14} {} samples, {} µs total, {} µs max\n",
                    t.samples, t.total_us, t.max_us
                ))?;
            } else {
                output.result(format_args!("{label:14} unavailable\n"))?;
            }
        }
    }
    Ok(())
}

fn subscribe(output: Output, stream: UnixStream) -> Result<(), String> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let interrupt = stream.try_clone().map_err(|e| e.to_string())?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = cancelled.clone();
    ctrlc::set_handler(move || {
        stop.store(true, Ordering::Relaxed);
        let _ = interrupt.shutdown(std::net::Shutdown::Both);
    })
    .map_err(|e| format!("Install subscription interrupt handler: {e}"))?;
    let mut reader = &stream;
    let sink = crate::presentation::Listen::new(output);
    output.diagnostic(
        Level::Verbose,
        format_args!("Subscribed to live transcripts"),
    );
    while !cancelled.load(Ordering::Relaxed) {
        // Waiting for a new event is unbounded. Once its first byte has
        // arrived, use one absolute deadline for the rest of the frame.
        stream.set_read_timeout(None).map_err(|e| e.to_string())?;
        let mut first = [0];
        if reader
            .read(&mut first)
            .map_err(|e| format!("Subscription disconnected: {e}"))?
            == 0
        {
            break;
        }
        let remaining = ReplyReader {
            stream: &stream,
            deadline: Instant::now() + ipc::READ_LIMIT,
        };
        let event = framing::read_message::<Event>(&mut first.as_slice().chain(remaining));
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let Event::Transcript {
            version,
            session_id,
            sequence_id,
            start,
            end,
            text,
            ..
        } = event.map_err(|e| format!("Invalid transcript event: {e}"))?;
        if version != VERSION || end < start {
            return Err("Invalid transcript event metadata".into());
        }
        output.diagnostic(
            Level::Debug,
            format_args!(
                "session={session_id} id={sequence_id} start_ms={} end_ms={}",
                start.as_millis(),
                end.as_millis()
            ),
        );
        if let Err(e) = sink.line(start, &text) {
            if e.kind() == io::ErrorKind::BrokenPipe {
                break;
            }
            return Err(format!("Transcript output: {e}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_reply_deadline_fails_before_reading() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut reader = ReplyReader {
            stream: &stream,
            deadline: Instant::now(),
        };
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
