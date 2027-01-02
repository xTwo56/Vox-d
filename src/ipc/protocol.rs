//! Version 1 wire messages.
use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    pub id: u64,
    pub method: Method,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", from = "String")]
pub enum Method {
    Ping,
    Status,
    Pause,
    Resume,
    Stop,
    Unknown,
}

impl From<String> for Method {
    fn from(method: String) -> Self {
        match method.as_str() {
            "ping" => Self::Ping,
            "status" => Self::Status,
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
    Status {
        state: crate::runtime::State,
        uptime_secs: u64,
        microphone_active: bool,
    },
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
