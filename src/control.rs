use crate::output::{Level, Output};
use std::{
    io::{self, Read},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};
use voxd::ipc::{
    self, framing,
    protocol::{Method, Outcome, Request, Response, ResultValue, VERSION},
};

// A single request per CLI connection. Bound the whole response even when
// a peer trickles bytes just before successive socket timeouts.
struct ReplyReader {
    stream: UnixStream,
    deadline: Instant,
}

impl Read for ReplyReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(bytes)
    }
}

fn exchange(stream: UnixStream, request: &Request, timeout: Duration) -> io::Result<Response> {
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
        exchange(stream, &request, Duration::from_secs(12)).map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                format!("{name} timed out. Check `voxd status` before retrying.")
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
        (Method::Pause, ResultValue::Paused) => output.result(format_args!("Paused\n")),
        (Method::Resume, ResultValue::Running) => output.result(format_args!("Running\n")),
        (Method::Stop, ResultValue::ShutdownRequested) => {
            output.result(format_args!("Shutdown requested\n"))
        }
        _ => Err("Unexpected daemon response for this command".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_reply_deadline_fails_before_reading() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut reader = ReplyReader {
            stream,
            deadline: Instant::now(),
        };
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
