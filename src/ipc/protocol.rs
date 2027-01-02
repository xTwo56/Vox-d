//! Version 1 wire messages.
use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u32,
    pub id: u64,
    pub method: Method,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", from = "String")]
pub enum Method {
    Ping,
    Subscribe,
    Status,
    Stats,
    Pause,
    Resume,
    Stop,
    Unknown,
}

impl From<String> for Method {
    fn from(method: String) -> Self {
        match method.as_str() {
            "ping" => Self::Ping,
            "subscribe" => Self::Subscribe,
            "status" => Self::Status,
            "stats" => Self::Stats,
            "pause" => Self::Pause,
            "resume" => Self::Resume,
            "stop" => Self::Stop,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub version: u32,
    pub id: Option<u64>,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Ok { result: ResultValue },
    Error { error: ProtocolError },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultValue {
    Pong,
    Subscribed,
    Status {
        state: crate::runtime::State,
        uptime_secs: u64,
        microphone_active: bool,
    },
    Stats(Box<crate::metrics::Snapshot>),
    Paused,
    Running,
    ShutdownRequested,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    UnsupportedVersion,
    UnknownMethod,
    InvalidState,
    Busy,
    TransitionFailed,
    Timeout,
}

/// Completed recognition on a dedicated subscription stream.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Transcript {
        version: u32,
        session_id: u64,
        sequence_id: u64,
        start: std::time::Duration,
        end: std::time::Duration,
        start_pts: Option<std::time::Duration>,
        inference: std::time::Duration,
        language: Option<String>,
        text: String,
    },
}
