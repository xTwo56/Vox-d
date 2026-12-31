//! Streaming segmentation over owned VAD decisions. All thresholds count
//! delivered frames. Only a duration cut can bypass onset confirmation.
use crate::{
    SAMPLE_RATE,
    chunk::{AudioChunk, CHUNK_SAMPLES},
    vad::ClassifiedChunk,
};
use std::{collections::VecDeque, time::Duration};

const FRAME: Duration =
    Duration::from_nanos(CHUNK_SAMPLES as u64 * 1_000_000_000 / SAMPLE_RATE as u64);
// Cap allocation requests from configuration independently of the split policy.
const STORAGE_BOUND: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pre_roll: usize,
    window: usize,
    required: usize,
    limit: usize,
    silence: usize,
    minimum: usize,
    padding: usize,
}

impl Config {
    pub const DEFAULT_PRE_ROLL_MS: u64 = 300;
    pub const DEFAULT_ONSET_WINDOW_MS: u64 = 100;
    pub const DEFAULT_ONSET_VOTES: usize = 3;
    pub const DEFAULT_LIMIT_MS: u64 = 30_000;
    pub const DEFAULT_ENDPOINT_SILENCE_MS: u64 = 600;
    pub const DEFAULT_MINIMUM_SPEECH_MS: u64 = 200;
    pub const DEFAULT_TRAILING_PADDING_MS: u64 = 200;

    /// All durations must be whole frames. The limit includes pre-roll and
    /// must fit both the confirmation window and minimum eligible speech.
    /// The storage ceiling is five minutes. Silence must fit one segment so
    /// a pause spanning a cut can always be restored before the next cut.
    pub fn new(
        pre_roll: Duration,
        window: Duration,
        required: usize,
        limit: Duration,
        endpoint_silence: Duration,
        minimum_speech: Duration,
        trailing_padding: Duration,
    ) -> Result<Self, &'static str> {
        if limit > STORAGE_BOUND {
            return Err("segment limit (max_ms) must be at most 300 s");
        }
        if pre_roll > limit || window > limit - pre_roll {
            return Err("pre-roll and window (pre_roll_ms + onset_window_ms) must fit max_ms");
        }
        if endpoint_silence.is_zero() || endpoint_silence > limit {
            return Err("endpoint silence (silence_ms) must be positive and fit max_ms");
        }
        if trailing_padding > endpoint_silence {
            return Err("trailing padding (padding_ms) must fit endpoint silence (silence_ms)");
        }
        if minimum_speech.is_zero() || minimum_speech > limit - pre_roll {
            return Err("minimum speech (min_speech_ms) must be positive and fit after pre-roll");
        }
        for (duration, error) in [
            (
                pre_roll,
                "durations must be multiples of 20 ms (pre_roll_ms)",
            ),
            (
                window,
                "durations must be multiples of 20 ms (onset_window_ms)",
            ),
            (limit, "durations must be multiples of 20 ms (max_ms)"),
            (
                endpoint_silence,
                "durations must be multiples of 20 ms (silence_ms)",
            ),
            (
                minimum_speech,
                "durations must be multiples of 20 ms (min_speech_ms)",
            ),
            (
                trailing_padding,
                "durations must be multiples of 20 ms (padding_ms)",
            ),
        ] {
            if !duration.as_nanos().is_multiple_of(FRAME.as_nanos()) {
                return Err(error);
            }
        }
        let frames = |duration: Duration| (duration.as_nanos() / FRAME.as_nanos()) as usize;
        let window = frames(window);
        if !(1..=window).contains(&required) {
            return Err("onset_votes must be between one and the onset_window_ms frame count");
        }
        Ok(Self {
            pre_roll: frames(pre_roll),
            window,
            required,
            limit: frames(limit),
            silence: frames(endpoint_silence),
            minimum: frames(minimum_speech),
            padding: frames(trailing_padding),
        })
    }
}

impl std::fmt::Display for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |frames: usize| frames as u128 * FRAME.as_millis();
        if f.alternate() {
            return write!(
                f,
                "  Pre-roll          {} ms\n  Onset             {} votes in {} ms\n  Segment limit     {} ms\n  End silence       {} ms\n  Minimum speech    {} ms\n  Trailing padding  {} ms",
                ms(self.pre_roll),
                self.required,
                ms(self.window),
                ms(self.limit),
                ms(self.silence),
                ms(self.minimum),
                ms(self.padding)
            );
        }
        write!(
            f,
            "pre_roll_ms={} onset_window_ms={} onset_votes={} max_ms={} silence_ms={} min_speech_ms={} padding_ms={}",
            ms(self.pre_roll),
            ms(self.window),
            self.required,
            ms(self.limit),
            ms(self.silence),
            ms(self.minimum),
            ms(self.padding),
        )
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new(
            Duration::from_millis(Self::DEFAULT_PRE_ROLL_MS),
            Duration::from_millis(Self::DEFAULT_ONSET_WINDOW_MS),
            Self::DEFAULT_ONSET_VOTES,
            Duration::from_millis(Self::DEFAULT_LIMIT_MS),
            Duration::from_millis(Self::DEFAULT_ENDPOINT_SILENCE_MS),
            Duration::from_millis(Self::DEFAULT_MINIMUM_SPEECH_MS),
            Duration::from_millis(Self::DEFAULT_TRAILING_PADDING_MS),
        )
        .expect("valid default segmentation timings")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    Silence,
    MaxDuration,
    Discontinuity,
    Reset,
    EndOfStream,
    Shutdown,
    CaptureFailure,
}

/// The caller's reason for ending a capture session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureEnd {
    EndOfStream,
    Shutdown,
    Failure,
}

#[derive(Debug)]
pub struct CompletedSegment {
    pub segment: Segment,
    pub reason: Termination,
}

#[derive(Debug)]
pub struct Segment {
    speech_frames: usize,
    continuation: bool,
    frames: Vec<ClassifiedChunk>,
    onset: usize,
}

impl Segment {
    /// Includes pre-roll. Each frame retains its original PTS, flags and PCM.
    pub fn frames(&self) -> &[ClassifiedChunk] {
        &self.frames
    }

    /// Positive decisions from onset onward, excluding pre-roll.
    pub fn speech_frames(&self) -> usize {
        self.speech_frames
    }

    pub fn is_continuation(&self) -> bool {
        self.continuation
    }

    /// First positive in the confirming window or continuation.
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
    // After a cut, history holds only the unreturned part of the pause.
    continuing: bool,
    silent_frames: usize,
    last: Option<Position>,
    rejected: u64,
    interrupted: u64,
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
            continuing: false,
            silent_frames: 0,
            last: None,
            rejected: 0,
            interrupted: 0,
        }
    }

    /// Between a duration cut and the next positive, state remains Active
    /// but there is no new segment to borrow yet.
    pub fn active(&self) -> Option<&Segment> {
        self.active.as_ref()
    }

    /// Duration buffered for the current segment or a possible continuation.
    pub fn active_duration(&self) -> Duration {
        self.active().map_or_else(
            || {
                if self.continuing {
                    FRAME * self.history.len() as u32
                } else {
                    Duration::ZERO
                }
            },
            Segment::duration,
        )
    }

    /// Confirmed activations below the minimum and pending candidates
    /// discarded at a continuity or lifecycle boundary.
    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    /// Confirmed segments closed by a discontinuity, reset or capture failure,
    /// including segments rejected by the minimum speech filter.
    pub fn interrupted(&self) -> u64 {
        self.interrupted
    }

    pub fn state(&self) -> State {
        if self.active.is_some() || self.continuing {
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

    /// Discard pending votes and return only eligible audio.
    #[must_use]
    pub fn reset(&mut self) -> Option<CompletedSegment> {
        self.finish(Termination::Reset)
    }

    /// Consume pending audio at most once and clear all continuity history.
    /// A subsequent push starts a new independent stream.
    #[must_use]
    pub fn end_capture(&mut self, reason: CaptureEnd) -> Option<CompletedSegment> {
        self.finish(match reason {
            CaptureEnd::EndOfStream => Termination::EndOfStream,
            CaptureEnd::Shutdown => Termination::Shutdown,
            CaptureEnd::Failure => Termination::CaptureFailure,
        })
    }

    /// A break closes the previous stream before processing the new frame.
    /// Within a stream, endpoint silence takes precedence over a duration cut.
    /// The owned result is delivered synchronously. There is no output queue.
    #[must_use]
    pub fn push(&mut self, frame: ClassifiedChunk) -> Option<CompletedSegment> {
        let interrupted = if frame.chunk.discontinuity
            || self.last.is_some_and(|last| !last.precedes(&frame.chunk))
        {
            self.finish(Termination::Discontinuity)
        } else {
            None
        };
        self.last = Some(Position::from(&frame.chunk));

        if let Some(segment) = &mut self.active {
            segment.speech_frames += usize::from(frame.speech);
            self.silent_frames = if frame.speech {
                0
            } else {
                self.silent_frames + 1
            };
            segment.frames.push(frame);
        } else if self.continuing {
            if frame.speech {
                let onset = self.history.len();
                self.history.push_back(frame);
                self.activate(onset, 0, 1);
            } else {
                self.silent_frames += 1;
                self.history.push_back(frame);
            }
        } else {
            self.observe(frame);
        }

        if self.silent_frames >= self.config.silence {
            return self.finish(Termination::Silence);
        }
        if self
            .active
            .as_ref()
            .is_some_and(|s| s.frames.len() == self.config.limit)
        {
            return self.finish(Termination::MaxDuration);
        }
        interrupted
    }

    fn finish(&mut self, reason: Termination) -> Option<CompletedSegment> {
        if self.state() == State::Candidate {
            self.rejected += 1;
        }
        if self.active.is_some()
            && matches!(
                reason,
                Termination::Discontinuity | Termination::Reset | Termination::CaptureFailure
            )
        {
            self.interrupted += 1;
        }
        self.continuing = false;
        let result = self.active.take().and_then(|mut segment| {
            let eligible = segment.continuation || segment.speech_frames >= self.config.minimum;
            self.rejected += u64::from(!eligible);
            self.continuing = reason == Termination::MaxDuration && eligible;

            // Only unreturned silence may become pre-roll. A duration cut
            // must also keep the entire excess for a possible short pause.
            let padding = if eligible { self.config.padding } else { 0 };
            let excess = self.silent_frames.saturating_sub(padding);
            let keep = match reason {
                Termination::MaxDuration if eligible => excess,
                Termination::Silence => excess.min(self.config.pre_roll),
                _ => 0,
            };
            let len = segment.frames.len();
            self.history.extend(segment.frames.drain(len - keep..));
            segment.frames.truncate(len - excess);
            eligible.then_some(CompletedSegment { segment, reason })
        });
        if !self.continuing {
            self.silent_frames = 0;
            if reason == Termination::Silence {
                let skip = self.history.len().saturating_sub(self.config.pre_roll);
                self.history.drain(..skip);
            } else {
                self.history.clear();
                self.last = None;
            }
        }
        result
    }

    fn observe(&mut self, frame: ClassifiedChunk) {
        let Config {
            pre_roll,
            window,
            required,
            ..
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
        let speech_frames = positives.count() + 1;
        if speech_frames < required {
            return;
        }
        let onset = start + first;
        let keep_from = onset.saturating_sub(pre_roll);
        self.activate(onset, keep_from, speech_frames);
    }

    fn activate(&mut self, onset: usize, keep_from: usize, speech_frames: usize) {
        let mut frames = Vec::with_capacity(self.config.limit);
        frames.extend(self.history.drain(keep_from..));
        self.history.clear();
        self.silent_frames = frames.iter().rev().take_while(|f| !f.speech).count();
        self.active = Some(Segment {
            speech_frames,
            continuation: std::mem::take(&mut self.continuing),
            frames,
            onset: onset - keep_from,
        });
    }
}

// Retain continuity metadata across ownership transfer at a duration cut.
#[derive(Clone, Copy)]
struct Position {
    sequence: u64,
    start_sample: u64,
    pts: Option<Duration>,
}

impl From<&AudioChunk> for Position {
    fn from(chunk: &AudioChunk) -> Self {
        Self {
            sequence: chunk.sequence,
            start_sample: chunk.start_sample,
            pts: chunk.pts,
        }
    }
}

impl Position {
    fn precedes(self, next: &AudioChunk) -> bool {
        self.sequence.checked_add(1) == Some(next.sequence)
            && self.start_sample.checked_add(CHUNK_SAMPLES as u64) == Some(next.start_sample)
            && match (self.pts, next.pts) {
                (Some(a), Some(b)) => a.checked_add(FRAME) == Some(b),
                (None, None) => true,
                _ => false,
            }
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
        let segment = s.active().unwrap();
        assert_eq!(segment.frames(), (8..40).map(input).collect::<Vec<_>>());
        assert_eq!(segment.start(), Duration::from_millis(160));
        assert_eq!(segment.onset().timestamp(), Duration::from_millis(460));
        assert_eq!(segment.onset().pts, Some(Duration::from_millis(1160)));
        assert_eq!(segment.duration(), Duration::from_millis(640));
        assert_eq!(segment.end(), Duration::from_millis(800));
        assert!(s.reset().is_none());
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
            for i in 5..15 {
                let mut f = frame(i, true);
                match kind {
                    0 => f.chunk.discontinuity = i == 5,
                    1 => f.chunk.sequence += 1,
                    2 => f.chunk.start_sample += 1,
                    3 => f.chunk.pts = f.chunk.pts.map(|t| t + FRAME),
                    _ => f.chunk.pts = None,
                }
                assert_eq!(s.active().is_some(), i >= 10);
                assert!(s.push(f).is_none());
            }
            let active = s.active().unwrap();
            assert_eq!(active.frames().len(), 10);
            assert_eq!(active.frames()[0].chunk.discontinuity, kind == 0);
            let previous = s.push(frame(0, true)).unwrap();
            assert_eq!(previous.reason, Termination::Discontinuity);
            assert_eq!(previous.segment.frames().len(), 10);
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
                let completed = cut.unwrap();
                assert_eq!(completed.reason, Termination::MaxDuration);
                let segment = completed.segment;
                assert_eq!(segment.is_continuation(), i >= 1500);
                assert_eq!(segment.duration(), Duration::from_secs(30));
                assert_eq!(segment.frames().len(), 1500);
                assert_eq!(segment.frames()[0].chunk.sequence, i - 1499);
                assert_eq!(segment.frames()[1499].chunk.sequence, i);
                assert_eq!(s.state(), State::Active);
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
            (0, 100, 3, 300020),
        ] {
            assert!(
                Config::new(ms(pre), ms(window), votes, ms(limit), ms(60), ms(40), ms(0)).is_err()
            );
        }
        assert!(Config::new(Duration::MAX, ms(100), 3, ms(500), ms(60), ms(40), ms(0)).is_err());
        let mut s =
            Segmenter::new(Config::new(ms(0), ms(60), 2, ms(60), ms(60), ms(40), ms(0)).unwrap());
        assert!(s.push(frame(0, true)).is_none());
        assert!(s.push(frame(1, false)).is_none());
        assert_eq!(s.push(frame(2, true)).unwrap().segment.frames().len(), 3);
        assert_eq!(s.state(), State::Active);
    }

    #[test]
    fn rejects_invalid_endpoint_settings() {
        let ms = Duration::from_millis;
        for (silence, minimum, padding) in [
            (0, 200, 0),
            (620, 200, 20),
            (301, 200, 20),
            (300, 0, 20),
            (300, 320, 20),
            (300, 201, 20),
            (300, 200, 320),
            (300, 200, 1),
        ] {
            assert!(
                Config::new(
                    ms(300),
                    ms(100),
                    3,
                    ms(600),
                    ms(silence),
                    ms(minimum),
                    ms(padding)
                )
                .is_err()
            );
        }
        assert!(Config::new(ms(300), ms(100), 3, ms(60_000), ms(600), ms(200), ms(200)).is_ok());
    }

    #[test]
    fn short_pause_is_preserved_and_only_terminal_silence_is_trimmed() {
        let mut s = Segmenter::default();
        // Five positives, 580 ms pause, five positives, then 600 ms silence.
        let input = |i| frame(i, (15..20).contains(&i) || (49..54).contains(&i));
        for i in 0..83 {
            assert!(s.push(input(i)).is_none());
        }
        let done = s.push(input(83)).unwrap();
        assert_eq!(done.reason, Termination::Silence);
        let segment = done.segment;
        assert_eq!(segment.speech_frames(), 10);
        assert_eq!(segment.frames(), (0..64).map(input).collect::<Vec<_>>());
        assert_eq!(segment.end(), Duration::from_millis(1280));
        assert_eq!(
            segment.frames().last().unwrap().chunk.pts,
            Some(Duration::from_millis(1960))
        );
        assert_eq!(s.state(), State::Idle);
        for i in 84..87 {
            assert!(s.push(frame(i, true)).is_none());
        }
        assert_eq!(s.active().unwrap().frames()[0].chunk.sequence, 69);
    }

    #[test]
    fn pre_roll_vote_and_padding_do_not_qualify_nine_positive_frames() {
        let mut s = Segmenter::default();
        for i in 0..59 {
            assert!(s.push(frame(i, i == 10 || (20..29).contains(&i))).is_none());
            if i == 28 {
                let segment = s.active().unwrap();
                assert_eq!(segment.speech_frames(), 9);
                assert!(segment.frames()[5].speech);
            }
        }
        assert_eq!(s.state(), State::Idle);
        for i in 59..62 {
            assert!(s.push(frame(i, true)).is_none());
        }
        assert_eq!(s.active().unwrap().frames()[0].chunk.sequence, 44);
    }

    fn short_config() -> Config {
        let ms = Duration::from_millis;
        Config::new(ms(0), ms(100), 3, ms(400), ms(120), ms(200), ms(40)).unwrap()
    }

    #[test]
    fn silence_wins_tie_with_duration_and_prevents_continuation() {
        let mut s = Segmenter::new(short_config());
        for i in 0..19 {
            assert!(s.push(frame(i, i < 14)).is_none());
        }
        let done = s.push(frame(19, false)).unwrap();
        assert_eq!(done.reason, Termination::Silence);
        assert_eq!(done.segment.frames().len(), 16);
        assert_eq!(s.state(), State::Idle);
        assert!(s.push(frame(20, true)).is_none());
        assert_eq!(s.state(), State::Candidate);
    }

    #[test]
    fn pause_across_cut_is_restored_on_resume_or_trimmed_at_endpoint() {
        for resume in [true, false] {
            let mut s = Segmenter::new(short_config());
            for i in 0..19 {
                assert!(s.push(frame(i, i < 16)).is_none());
            }
            let first = s.push(frame(19, false)).unwrap();
            assert_eq!(first.reason, Termination::MaxDuration);
            assert_eq!(first.segment.frames().len(), 18);
            assert!(s.push(frame(20, false)).is_none());
            assert!(s.push(frame(21, resume)).is_none());
            if resume {
                for i in 22..27 {
                    assert!(s.push(frame(i, false)).is_none());
                }
                let tail = s.push(frame(27, false)).unwrap();
                assert_eq!(tail.reason, Termination::Silence);
                assert_eq!(tail.segment.start(), first.segment.end());
                assert_eq!(tail.segment.speech_frames(), 1);
                assert!(tail.segment.is_continuation());
                assert_eq!(
                    tail.segment.frames(),
                    (18..24).map(|i| frame(i, i == 21)).collect::<Vec<_>>()
                );
            }
            assert_eq!(s.state(), State::Idle);
            assert!(s.reset().is_none());
        }
    }

    #[test]
    fn uninterrupted_splits_retain_every_frame_including_one_frame_tail() {
        let mut s = Segmenter::new(short_config());
        let mut next = 0;
        for i in 0..2001 {
            if let Some(done) = s.push(frame(i, true)) {
                assert_eq!(done.reason, Termination::MaxDuration);
                assert_eq!(done.segment.frames().len(), 20);
                assert_eq!(done.segment.start(), FRAME * next as u32);
                for f in done.segment.frames() {
                    assert_eq!(*f, frame(next, true));
                    next += 1;
                }
            }
            assert!(s.history.len() <= 5);
            assert!(s.active().is_none_or(|a| a.frames().len() < 20));
        }
        assert_eq!(next, 2000);
        let tail = s.reset().unwrap();
        assert_eq!(tail.reason, Termination::Reset);
        assert_eq!(tail.segment.frames(), &[frame(2000, true)]);
        assert_eq!(s.state(), State::Idle);
    }

    #[test]
    fn discontinuity_after_cut_requires_new_confirmation() {
        let mut s = Segmenter::new(short_config());
        for i in 0..20 {
            assert_eq!(s.push(frame(i, true)).is_some(), i == 19);
        }
        assert!(s.push(frame(21, true)).is_none());
        assert_eq!(s.state(), State::Candidate);
        assert!(s.reset().is_none());
    }
}
