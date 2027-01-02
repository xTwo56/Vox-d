//! Only fixed counters cross from the socket loop into daemon diagnostics.
use crate::{Diagnostic, Reporter};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Counts {
    pub connections: AtomicU64,
    pub requests: AtomicU64,
    pub unauthorized: AtomicU64,
    pub limited: AtomicU64,
    pub invalid: AtomicU64,
    pub expired: AtomicU64,
}

impl Counts {
    pub fn snapshot(&self) -> crate::metrics::Ipc {
        crate::metrics::Ipc {
            connections: self.connections.load(Relaxed),
            requests: self.requests.load(Relaxed),
            unauthorized: self.unauthorized.load(Relaxed),
            limited: self.limited.load(Relaxed),
            invalid: self.invalid.load(Relaxed),
            expired: self.expired.load(Relaxed),
        }
    }

    pub fn record(&self, response: &super::protocol::Response) {
        use super::protocol::{ErrorCode, Outcome};
        if let Outcome::Error { error } = &response.outcome {
            let counter = match error.code {
                ErrorCode::InvalidRequest
                | ErrorCode::UnknownMethod
                | ErrorCode::UnsupportedVersion => &self.invalid,
                ErrorCode::Busy => &self.limited,
                _ => return,
            };
            counter.fetch_add(1, Relaxed);
        }
    }
}

pub(crate) struct Reports {
    pub(super) counts: Arc<Counts>,
    pub(super) next: Instant,
    pub(super) previous: crate::metrics::Ipc,
}

impl Reports {
    pub(crate) fn check(&mut self, now: Instant, report: &Reporter<'_>) {
        if now < self.next {
            return;
        }
        let counts = self.counts.snapshot();
        let unauthorized = counts.unauthorized - self.previous.unauthorized;
        let limited = counts.limited - self.previous.limited;
        let invalid = counts.invalid - self.previous.invalid;
        let expired = counts.expired - self.previous.expired;
        self.previous = counts;
        if unauthorized | limited | invalid | expired != 0 {
            self.next = now + Duration::from_secs(30);
            report(
                Diagnostic::Debug,
                format_args!(
                    "IPC unauthorized={unauthorized} limited={limited} invalid={invalid} expired={expired}"
                ),
            );
        } else {
            self.next = now + Duration::from_secs(1);
        }
    }
}
