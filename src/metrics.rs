//! Process-lifetime operational counters. Snapshots are approximate under
//! concurrent updates and contain no audio, transcript or per-request data.
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, OnceLock,
    atomic::{
        AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
};

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub uptime_secs: u64,
    pub capture: Capture,
    pub asr: Option<Asr>,
    pub recovery: Recovery,
    pub ipc: Ipc,
}

macro_rules! capture_counters {
    ($($field:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        pub struct Capture { $(pub $field: u64,)+ }

        #[derive(Default)]
        pub struct CaptureCounters { $($field: AtomicU64,)+ }

        impl CaptureCounters {
            pub fn snapshot(&self) -> Capture {
                Capture { $($field: self.$field.load(Relaxed),)+ }
            }

            /// Publish cumulative session values against the baseline captured
            /// before opening the session. Only the capture owner writes here.
            pub fn publish(&self, baseline: Capture, session: Capture) {
                $(self.$field.store(baseline.$field + session.$field, Relaxed);)+
            }
        }
    };
}

capture_counters!(
    chunks,
    dropped_buffers,
    gap_chunks,
    discontinuities,
    speech_frames,
    non_speech_frames,
    segments,
    rejected_segments,
    split_segments,
    interrupted_segments,
);

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timing {
    pub samples: u64,
    pub total_us: u64,
    pub max_us: u64,
}

#[derive(Default)]
pub(crate) struct Timings {
    samples: AtomicU64,
    total_us: AtomicU64,
    max_us: AtomicU64,
}

impl Timings {
    pub(crate) fn observe(&self, duration: std::time::Duration) {
        let us = duration.as_micros() as u64;
        self.total_us.fetch_add(us, Relaxed);
        self.max_us.fetch_max(us, Relaxed);
        self.samples.fetch_add(1, Release);
    }

    pub(crate) fn snapshot(&self) -> Option<Timing> {
        let samples = self.samples.load(Acquire);
        (samples != 0).then(|| Timing {
            samples,
            total_us: self.total_us.load(Relaxed),
            max_us: self.max_us.load(Relaxed),
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asr {
    pub submitted: u64,
    pub rejected: u64,
    pub completed: u64,
    pub empty: u64,
    pub failed: u64,
    pub discarded: u64,
    pub queue_high_watermark: u64,
    pub queue_wait: Option<Timing>,
    pub inference: Option<Timing>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recovery {
    pub failures: u64,
    pub recoveries: u64,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ipc {
    pub connections: u64,
    pub requests: u64,
    pub unauthorized: u64,
    pub limited: u64,
    pub invalid: u64,
    pub expired: u64,
}

#[derive(Default)]
pub(crate) struct Metrics {
    pub(crate) capture: Arc<CaptureCounters>,
    pub(crate) asr: OnceLock<Arc<crate::asr::worker::Progress>>,
    pub(crate) recovery_failures: AtomicU64,
    pub(crate) recoveries: AtomicU64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread, time::Duration};

    #[test]
    fn snapshots_keep_session_totals_and_distinguish_zero_from_unavailable() {
        let counters = CaptureCounters::default();
        counters.publish(
            Capture::default(),
            Capture {
                chunks: 3,
                speech_frames: 1,
                ..Capture::default()
            },
        );
        let baseline = counters.snapshot();
        counters.publish(
            baseline,
            Capture {
                chunks: 4,
                speech_frames: 2,
                ..Capture::default()
            },
        );
        counters.publish(
            baseline,
            Capture {
                chunks: 5,
                speech_frames: 2,
                ..Capture::default()
            },
        );
        assert_eq!(
            counters.snapshot(),
            Capture {
                chunks: 8,
                speech_frames: 3,
                ..Capture::default()
            }
        );
        assert_eq!(CaptureCounters::default().snapshot(), Capture::default());

        let times = Timings::default();
        assert_eq!(times.snapshot(), None);
        times.observe(Duration::ZERO);
        assert_eq!(
            times.snapshot(),
            Some(Timing {
                samples: 1,
                total_us: 0,
                max_us: 0
            })
        );
        times.observe(Duration::from_micros(42));
        times.observe(Duration::from_micros(8));
        assert_eq!(
            times.snapshot(),
            Some(Timing {
                samples: 3,
                total_us: 50,
                max_us: 42
            })
        );
    }

    #[test]
    fn snapshots_during_updates_have_monotonic_fields_and_exact_final_totals() {
        let times = Timings::default();
        let start = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..1000 {
                    times.observe(Duration::from_micros(7));
                }
            });
            start.wait();
            let mut previous = Timing::default();
            for _ in 0..1000 {
                if let Some(next) = times.snapshot() {
                    assert!(next.samples >= previous.samples);
                    assert!(next.total_us >= previous.total_us);
                    assert_eq!(next.max_us, 7);
                    previous = next;
                }
            }
        });
        assert_eq!(
            times.snapshot(),
            Some(Timing {
                samples: 1000,
                total_us: 7000,
                max_us: 7
            })
        );
    }
}
