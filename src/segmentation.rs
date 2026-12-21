//! Stage 10A consumes owned VAD decisions independently of live capture.
//! Silence does not end an active segment. A forced cut transfers ownership
//! to the caller, without retaining audio for the next segment.
use crate::{
    SAMPLE_RATE,
    chunk::{AudioChunk, CHUNK_SAMPLES},
    vad::ClassifiedChunk,
};
use std::{collections::VecDeque, time::Duration};

const FRAME: Duration =
    Duration::from_nanos(CHUNK_SAMPLES as u64 * 1_000_000_000 / SAMPLE_RATE as u64);
const SAFETY_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pre_roll: usize,
    window: usize,
    required: usize,
    limit: usize,
}

impl Config {
    /// All durations must be whole frames. The limit includes pre-roll and
    /// must accommodate the entire confirmation window, up to 30 s total.
    pub fn new(
        pre_roll: Duration,
        window: Duration,
        required: usize,
        limit: Duration,
    ) -> Result<Self, &'static str> {
        if limit > SAFETY_LIMIT || pre_roll > limit || window > limit - pre_roll {
            return Err("pre-roll and window must fit the segment limit of at most 30 s");
        }
        let frames = |duration: Duration| {
            if duration.as_nanos() % FRAME.as_nanos() != 0 {
                return Err("durations must be multiples of 20 ms");
            }
            Ok((duration.as_nanos() / FRAME.as_nanos()) as usize)
        };
        let window = frames(window)?;
        if !(1..=window).contains(&required) {
            return Err("required positives must be between one and the window frame count");
        }
        Ok(Self {
            pre_roll: frames(pre_roll)?,
            window,
            required,
            limit: frames(limit)?,
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new(
            Duration::from_millis(300),
            Duration::from_millis(100),
            3,
            SAFETY_LIMIT,
        )
        .expect("valid default segmentation timings")
    }
}

#[derive(Debug)]
pub struct Segment {
    frames: Vec<ClassifiedChunk>,
    onset: usize,
}

impl Segment {
    /// Includes pre-roll. Each frame retains its original PTS, flags and PCM.
    pub fn frames(&self) -> &[ClassifiedChunk] {
        &self.frames
    }

    /// First positive in the confirming window, not the confirmation time.
    pub fn onset(&self) -> &AudioChunk {
        &self.frames[self.onset].chunk
    }

    pub fn start(&self) -> Duration {
        self.frames[0].chunk.timestamp()
    }

    pub fn duration(&self) -> Duration {
        FRAME * self.frames.len() as u32
    }

    /// Exclusive end on the delivered sample timeline.
    pub fn end(&self) -> Duration {
        self.start() + self.duration()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Candidate,
    Active,
}

pub struct Segmenter {
    config: Config,
    history: VecDeque<ClassifiedChunk>,
    active: Option<Segment>,
}

impl Default for Segmenter {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl Segmenter {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            history: VecDeque::with_capacity(config.pre_roll + config.window),
            active: None,
        }
    }

    pub fn active(&self) -> Option<&Segment> {
        self.active.as_ref()
    }

    pub fn state(&self) -> State {
        if self.active.is_some() {
            State::Active
        } else if self
            .history
            .iter()
            .rev()
            .take(self.config.window - 1)
            .any(|f| f.speech)
        {
            // Only votes that can still participate in the next window survive.
            State::Candidate
        } else {
            State::Idle
        }
    }

    /// Drop unconfirmed history and transfer any confirmed audio to the caller.
    #[must_use]
    pub fn reset(&mut self) -> Option<Segment> {
        self.history.clear();
        self.active.take()
    }

    /// A continuity break returns the old segment and starts fresh with this
    /// frame. Reaching the safety limit returns the segment including this frame.
    #[must_use]
    pub fn push(&mut self, frame: ClassifiedChunk) -> Option<Segment> {
        let last = self
            .active
            .as_ref()
            .and_then(|s| s.frames.last())
            .or_else(|| self.history.back());
        let interrupted = if frame.chunk.discontinuity
            || last.is_some_and(|f| !consecutive(&f.chunk, &frame.chunk))
        {
            self.reset()
        } else {
            None
        };

        if let Some(segment) = &mut self.active {
            segment.frames.push(frame);
        } else {
            self.observe(frame);
        }

        if self
            .active
            .as_ref()
            .is_some_and(|s| s.frames.len() == self.config.limit)
        {
            return self.reset();
        }
        interrupted
    }

    fn observe(&mut self, frame: ClassifiedChunk) {
        let Config {
            pre_roll,
            window,
            required,
            limit,
        } = self.config;
        if self.history.len() == pre_roll + window {
            self.history.pop_front();
        }
        self.history.push_back(frame);
        let Some(start) = self.history.len().checked_sub(window) else {
            return;
        };
        // Evaluate every full window, including idle votes. Expired candidates
        // remain eligible for pre-roll but cannot contribute stale votes.
        let mut positives = self
            .history
            .range(start..)
            .enumerate()
            .filter(|(_, f)| f.speech);
        let Some((first, _)) = positives.next() else {
            return;
        };
        if positives.count() + 1 < required {
            return;
        }
        let onset = start + first;
        let keep_from = onset.saturating_sub(pre_roll);
        let mut frames = Vec::with_capacity(limit);
        frames.extend(self.history.drain(keep_from..));
        self.history.clear();
        self.active = Some(Segment {
            frames,
            onset: onset - keep_from,
        });
    }
}

fn consecutive(previous: &AudioChunk, next: &AudioChunk) -> bool {
    previous.sequence.checked_add(1) == Some(next.sequence)
        && previous.start_sample.checked_add(CHUNK_SAMPLES as u64) == Some(next.start_sample)
        && match (previous.pts, next.pts) {
            (Some(a), Some(b)) => a.checked_add(FRAME) == Some(b),
            (None, None) => true,
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(sequence: u64, speech: bool) -> ClassifiedChunk {
        ClassifiedChunk {
            chunk: AudioChunk {
                sequence,
                start_sample: sequence * CHUNK_SAMPLES as u64,
                samples: [sequence as i16; CHUNK_SAMPLES],
                pts: Some(Duration::from_millis(700 + sequence * 20)),
                discontinuity: false,
                gap: false,
            },
            speech,
        }
    }

    #[test]
    fn silence_and_rejected_candidates_keep_fixed_history() {
        let mut s = Segmenter::default();
        let capacity = s.history.capacity();
        for i in 0..10_000 {
            assert!(s.push(frame(i, false)).is_none());
            assert_eq!(s.state(), State::Idle);
        }
        for i in 10_000..10_005 {
            assert!(s.push(frame(i, i == 10_000)).is_none());
            assert_eq!(
                s.state(),
                if i < 10_004 {
                    State::Candidate
                } else {
                    State::Idle
                }
            );
        }
        assert_eq!(s.history.len(), 20);
        assert_eq!(s.history.capacity(), capacity);
        for i in 10_005..10_008 {
            assert!(s.push(frame(i, true)).is_none());
        }
        let segment = s.active().unwrap();
        assert_eq!(segment.frames().len(), 18);
        assert_eq!(segment.frames()[10], frame(10_000, true));
        assert_eq!(segment.onset().sequence, 10_005);
    }

    #[test]
    fn sliding_window_keeps_overlapping_votes_and_exact_pre_roll() {
        let mut s = Segmenter::default();
        // First hypothesis at 20 expires. The overlapping window 23..=27 wins.
        let input = |i| frame(i, matches!(i, 20 | 23 | 25 | 27));
        for i in 0..27 {
            assert!(s.push(input(i)).is_none());
            assert!(s.active().is_none());
        }
        assert!(s.push(input(27)).is_none());
        assert_eq!(s.state(), State::Active);
        for i in 28..40 {
            assert!(s.push(input(i)).is_none());
        }
        let segment = s.reset().unwrap();
        assert_eq!(segment.frames(), (8..40).map(input).collect::<Vec<_>>());
        assert_eq!(segment.start(), Duration::from_millis(160));
        assert_eq!(segment.onset().timestamp(), Duration::from_millis(460));
        assert_eq!(segment.onset().pts, Some(Duration::from_millis(1160)));
        assert_eq!(segment.duration(), Duration::from_millis(640));
        assert_eq!(segment.end(), Duration::from_millis(800));
        assert_eq!(s.state(), State::Idle);
    }

    #[test]
    fn startup_needs_a_full_window_and_preserves_gap_silence() {
        let mut s = Segmenter::default();
        for i in 0..5 {
            assert!(s.active().is_none());
            let mut f = frame(i, i < 3);
            f.chunk.pts = None;
            if !f.speech {
                f.chunk.gap = true;
                f.chunk.samples.fill(0);
            }
            assert!(s.push(f).is_none());
        }
        let segment = s.active().unwrap();
        assert_eq!(segment.frames().len(), 5);
        assert!(segment.frames()[3].chunk.gap);
        assert_eq!(segment.start(), Duration::ZERO);
    }

    #[test]
    fn breaks_clear_votes_and_pre_roll_but_keep_first_new_frame() {
        for kind in 0..5 {
            let mut s = Segmenter::default();
            for i in 0..5 {
                assert!(s.push(frame(i, i >= 3)).is_none());
            }
            assert_eq!(s.state(), State::Candidate);
            for i in 5..10 {
                let mut f = frame(i, true);
                match kind {
                    0 => f.chunk.discontinuity = i == 5,
                    1 => f.chunk.sequence += 1,
                    2 => f.chunk.start_sample += 1,
                    3 => f.chunk.pts = f.chunk.pts.map(|t| t + FRAME),
                    _ => f.chunk.pts = None,
                }
                assert!(s.active().is_none());
                assert!(s.push(f).is_none());
            }
            let active = s.active().unwrap();
            assert_eq!(active.frames().len(), 5);
            assert_eq!(active.frames()[0].chunk.discontinuity, kind == 0);
            let previous = s.push(frame(0, true)).unwrap();
            assert_eq!(previous.frames().len(), 5);
            assert_eq!(s.state(), State::Candidate);
            assert!(s.reset().is_none());
            assert_eq!(s.state(), State::Idle);
        }
    }

    #[test]
    fn limit_includes_pre_roll_and_never_replays_audio() {
        let mut s = Segmenter::default();
        for i in 0..3000 {
            let cut = s.push(frame(i, i % 1500 >= 15));
            if i % 1500 == 1499 {
                let segment = cut.unwrap();
                assert_eq!(segment.duration(), SAFETY_LIMIT);
                assert_eq!(segment.frames().len(), 1500);
                assert_eq!(segment.frames()[0].chunk.sequence, i - 1499);
                assert_eq!(segment.frames()[1499].chunk.sequence, i);
                assert_eq!(s.state(), State::Idle);
            } else {
                assert!(cut.is_none());
            }
        }
    }

    #[test]
    fn validates_timing_and_supports_zero_pre_roll_and_cut_on_confirmation() {
        let ms = Duration::from_millis;
        for (pre, window, votes, limit) in [
            (1, 100, 3, 500),
            (0, 99, 3, 500),
            (0, 100, 3, 501),
            (0, 0, 1, 500),
            (0, 100, 0, 500),
            (0, 100, 6, 500),
            (300, 100, 3, 380),
            (0, 100, 3, 30020),
        ] {
            assert!(Config::new(ms(pre), ms(window), votes, ms(limit)).is_err());
        }
        assert!(Config::new(Duration::MAX, ms(100), 3, ms(500)).is_err());
        let mut s = Segmenter::new(Config::new(ms(0), ms(60), 2, ms(60)).unwrap());
        assert!(s.push(frame(0, true)).is_none());
        assert!(s.push(frame(1, false)).is_none());
        assert_eq!(s.push(frame(2, true)).unwrap().frames().len(), 3);
        assert_eq!(s.state(), State::Idle);
    }
}
