//! Four-byte, big-endian length framing and JSON stream helpers.
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub const MAX_PAYLOAD: usize = 64 * 1024;

fn checked_length(length: usize) -> io::Result<usize> {
    if (1..=MAX_PAYLOAD).contains(&length) {
        Ok(length)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC payload length outside 1..=65536",
        ))
    }
}

fn length(header: [u8; 4]) -> io::Result<usize> {
    checked_length(u32::from_be_bytes(header) as usize)
}

/// Read one typed JSON message. Configure deadlines on the stream as needed.
pub fn read_message<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<T> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let mut payload = vec![0; length(header)?];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid IPC JSON message"))
}

/// Write one typed JSON message. After an I/O error, discard the stream.
pub fn write_message(writer: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    writer.write_all(&encode(message)?)
}

pub(super) fn encode(message: &impl Serialize) -> io::Result<Vec<u8>> {
    // Cap the serializer's output as it writes, including for public callers
    // with messages much larger than our fixed set of server replies.
    struct Frame(Vec<u8>);
    impl Write for Frame {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_PAYLOAD + 4 - self.0.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IPC payload exceeds 64 KiB",
                ));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut frame = Frame(vec![0; 4]);
    serde_json::to_writer(&mut frame, message).map_err(io::Error::other)?;
    let length = checked_length(frame.0.len() - 4)? as u32;
    frame.0[..4].copy_from_slice(&length.to_be_bytes());
    Ok(frame.0)
}

#[derive(Default)]
pub(super) struct Incoming {
    header: [u8; 4],
    received: usize,
    payload: Vec<u8>,
}

pub(super) enum Progress {
    Partial,
    Complete,
    Closed,
}

impl Incoming {
    // Perform one read per readiness event and never consume the next frame.
    pub(super) fn advance(&mut self, reader: &mut impl Read) -> io::Result<Progress> {
        if self.received < self.header.len() {
            let count = reader.read(&mut self.header[self.received..])?;
            if count == 0 {
                return if self.received == 0 {
                    Ok(Progress::Closed)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
            self.received += count;
            if self.received == self.header.len() {
                self.payload.resize(length(self.header)?, 0);
            }
            return Ok(Progress::Partial);
        }

        let offset = self.received - self.header.len();
        let count = reader.read(&mut self.payload[offset..])?;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.received += count;
        if offset + count == self.payload.len() {
            Ok(Progress::Complete)
        } else {
            Ok(Progress::Partial)
        }
    }

    pub(super) fn take(&mut self) -> Vec<u8> {
        self.received = 0;
        std::mem::take(&mut self.payload)
    }
}
