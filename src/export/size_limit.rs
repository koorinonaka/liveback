//! What an export under a size limit asks its encoder for (t261222-a321): the
//! bytes the video may take, the picture size and frame rate they are worth,
//! and what to try next when a pass comes out too big.
//!
//! The limit is a ceiling, not a target (t261222-af49): the first pass is made
//! at a fixed quality, and only one that does not fit is steered to a bitrate.
//!
//! The numbers were measured in t261222-29ae. The encoders steer to an average
//! only roughly, so nothing here promises a size: the caller compares what came
//! out with the limit.

use crate::capture::CaptureSize;

/// The limits the review screen offers, in decimal megabytes.
pub const LIMITS_MB: [u32; 3] = [10, 25, 50];

/// One 192 kbps AAC track as measured (192,020 bps), rounded up.
const AUDIO_BPS: f64 = 194_000.0;
const AUDIO_FRAMES_PER_SECOND: f64 = 48_000.0 / 1024.0;
/// Above the MP4 container's own share, which is a fixed part and a few bytes
/// per sample (82,775 bytes measured for 180 s at 60fps, 158,000 by this).
const CONTAINER_BYTES: f64 = 4096.0;
const CONTAINER_BYTES_PER_SAMPLE: f64 = 8.0;

const FULL_AREA: f64 = 1920.0 * 1080.0;
/// 60fps is worth its bits from here up, per pixel of the output.
const BPS_PER_PIXEL_AT_60: f64 = 3.84;
/// Picture area against the least video bitrate it is used at, 30fps.
const RUNGS: [(f64, f64); 3] = [
    (FULL_AREA, 2_000_000.0),
    (1280.0 * 720.0, 900_000.0),
    (960.0 * 540.0, LEAST_BPS),
];
/// Below this the picture is not worth keeping (the user, 2026-12-22).
const LEAST_BPS: f64 = 500_000.0;
/// One step under the rungs, for passes that keep coming out too big.
const SMALLEST_AREA: f64 = 640.0 * 360.0;

/// What the encoder is asked for, of what the video may take.
const MARGIN: f64 = 0.95;
/// Taken off again on top of the measured overshoot when a pass was too big.
const RETRY: f64 = 0.97;
/// A shrunk picture that used less than this of its budget is tried unshrunk.
const ROOMY: f64 = 0.70;
/// Passes at a bitrate; the one or two at a quality come on top.
const PASSES: usize = 4;

/// The range the encoder's average is kept in. The top is what a recording's
/// own ceiling is (`nvenc::NvencSession`): a still window has a few frames in a
/// minute, and the correction for that has no limit of its own.
const ENCODER_BPS: std::ops::RangeInclusive<f64> = 10_000.0..=240_000_000.0;

pub fn limit_bytes(limit_mb: u32) -> u64 {
    u64::from(limit_mb) * 1_000_000
}

fn seconds(span_100ns: i64) -> f64 {
    span_100ns.max(1) as f64 / 10_000_000.0
}

/// Everything in the file but the video, per second of it.
fn overhead_per_second(frame_rate: f64) -> f64 {
    AUDIO_BPS / 8.0 + CONTAINER_BYTES_PER_SAMPLE * (frame_rate + AUDIO_FRAMES_PER_SECOND)
}

/// The bytes left for `seconds` of video at `frame_rate`.
fn video_budget(limit_bytes: u64, seconds: f64, frame_rate: f64) -> f64 {
    limit_bytes as f64 - CONTAINER_BYTES - overhead_per_second(frame_rate) * seconds
}

/// Whether a range this long can be exported under `limit_bytes` at all.
///
/// Decided at 30fps, the last resort, so it takes no look at the recording.
/// With one audio track: a limited export never writes a second.
pub fn fits(limit_bytes: u64, span_100ns: i64) -> bool {
    let seconds = seconds(span_100ns);
    video_budget(limit_bytes, seconds, 30.0) * 8.0 / seconds >= LEAST_BPS
}

/// The longest range [`fits`] takes, in whole seconds.
pub fn longest_seconds(limit_bytes: u64) -> i64 {
    let per_second = LEAST_BPS / 8.0 + overhead_per_second(30.0);
    ((limit_bytes as f64 - CONTAINER_BYTES) / per_second) as i64
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Plan {
    pub(super) size: CaptureSize,
    pub(super) frame_rate: u8,
    /// What the video may take, in bytes.
    pub(super) budget: u64,
    bitrate: f64,
}

/// The first pass for a range of `span_100ns` from a recording of `source`
/// size that really delivers `source_fps`. `None` when the range is too long.
pub(super) fn plan(
    limit_bytes: u64,
    span_100ns: i64,
    source: CaptureSize,
    source_fps: f64,
) -> Option<Plan> {
    if !fits(limit_bytes, span_100ns) {
        return None;
    }
    let seconds = seconds(span_100ns);
    let at = |frame_rate: u8| {
        let budget = video_budget(limit_bytes, seconds, f64::from(frame_rate));
        (budget as u64, budget * 8.0 / seconds)
    };
    let (budget, bitrate) = at(60);
    if source_fps > 30.0 && bitrate >= BPS_PER_PIXEL_AT_60 * area(source).min(FULL_AREA) {
        return Some(Plan {
            size: within(source, FULL_AREA),
            frame_rate: 60,
            budget,
            bitrate,
        });
    }
    let (budget, bitrate) = at(30);
    let (area, _) = RUNGS.into_iter().find(|(_, least)| bitrate >= *least)?;
    Some(Plan {
        size: within(source, area),
        frame_rate: 30,
        budget,
        bitrate,
    })
}

fn area(size: CaptureSize) -> f64 {
    f64::from(size.width) * f64::from(size.height)
}

/// `source` shrunk to at most `area`, its shape kept and both sides even.
fn within(source: CaptureSize, area_limit: f64) -> CaptureSize {
    let scale = (area_limit / area(source)).sqrt().min(1.0);
    let even = |side: i32| {
        let scaled = (f64::from(side) * scale / 2.0).round() as i32 * 2;
        scaled.min(side / 2 * 2).max(2)
    };
    CaptureSize {
        width: even(source.width),
        height: even(source.height),
    }
}

/// The average to hand an encoder told `frame_rate`, so that `frames` frames
/// over the range come out at `bitrate`. The encoders pay per frame and never
/// look at the time (t261222-29ae): half the declared frames is half the bytes.
pub(crate) fn encoder_average(bitrate: f64, frame_rate: u8, span_100ns: i64, frames: usize) -> u32 {
    let declared = f64::from(frame_rate) * seconds(span_100ns);
    (bitrate * declared / frames.max(1) as f64).clamp(*ENCODER_BPS.start(), *ENCODER_BPS.end())
        as u32
}

/// What a pass steers by.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Rate {
    Quality,
    /// Bits per second over the range, before [`encoder_average`].
    Bitrate(f64),
}

/// One finished pass worth keeping.
struct Kept<T> {
    size: CaptureSize,
    rate: Rate,
    bytes: u64,
    encoded: T,
}

/// Which pass to make next, from what the ones before it came out at.
pub(super) struct Passes<T> {
    source: CaptureSize,
    budget: u64,
    target: f64,
    size: CaptureSize,
    rate: Rate,
    /// Whether the encoder takes a quality at all ([`Self::no_quality`]).
    quality: bool,
    made: usize,
    steered: usize,
    missed: usize,
    settled: bool,
    kept: Option<Kept<T>>,
}

impl<T> Passes<T> {
    pub(super) fn new(plan: &Plan, source: CaptureSize) -> Self {
        Self {
            source,
            budget: plan.budget,
            target: plan.bitrate * MARGIN,
            size: plan.size,
            rate: Rate::Quality,
            quality: true,
            made: 0,
            steered: 0,
            missed: 0,
            settled: false,
            kept: None,
        }
    }

    /// The picture size and rate of the next pass, or `None` when the best
    /// one is already in hand ([`Self::take`]) or there are none left.
    pub(super) fn next(&self) -> Option<(CaptureSize, Rate)> {
        (!self.settled && self.steered < PASSES).then_some((self.size, self.rate))
    }

    /// The encoder takes no quality: every pass is steered to a bitrate.
    pub(super) fn no_quality(&mut self) {
        self.quality = false;
        self.rate = Rate::Bitrate(self.target);
    }

    /// Records the pass [`Self::next`] named, which came out at `bytes` -- or
    /// was stopped there, over the budget.
    pub(super) fn record(&mut self, bytes: u64, encoded: T) {
        self.made += 1;
        self.steered += usize::from(self.rate != Rate::Quality);
        if bytes > self.budget {
            // The unshrunk try missed at a quality and a bitrate, or at two
            // bitrates: the shrunk one in hand stays.
            if self.rate != Rate::Quality
                && self.kept.is_some()
                && (self.quality || self.missed == 1)
            {
                self.settled = true;
            } else {
                self.miss(bytes);
            }
            return;
        }
        let full = within(self.source, FULL_AREA);
        // A quiet picture: its small text is worth the bytes nobody used.
        self.settled =
            self.made > 1 || self.size == full || bytes as f64 >= ROOMY * self.budget as f64;
        self.kept = Some(Kept {
            size: self.size,
            rate: self.rate,
            bytes,
            encoded,
        });
        if !self.settled {
            self.size = full;
            if self.rate != Rate::Quality {
                self.rate = Rate::Bitrate(self.target);
            }
        }
    }

    fn miss(&mut self, bytes: u64) {
        let Rate::Bitrate(asked) = &mut self.rate else {
            // Neither a bitrate to correct nor a sign of the encoder's floor.
            self.rate = Rate::Bitrate(self.target);
            return;
        };
        self.missed += 1;
        *asked *= self.budget as f64 / bytes.max(1) as f64 * RETRY;
        if self.missed >= 2 {
            // The encoder is at its floor for this picture: less bitrate alone
            // does not make it smaller.
            let next = RUNGS
                .iter()
                .map(|(area, _)| *area)
                .chain([SMALLEST_AREA])
                .find(|step| *step < area(self.size) * 0.99)
                .unwrap_or(SMALLEST_AREA);
            self.size = within(self.source, next);
        }
    }

    pub(super) fn take(&mut self) -> Option<T> {
        let kept = self.kept.take()?;
        self.size = kept.size;
        self.rate = kept.rate;
        self.budget = kept.bytes;
        Some(kept.encoded)
    }

    /// The file written from what [`Self::take`] gave was `excess` bytes over
    /// the limit, whatever the budget said: that pass was a miss.
    pub(super) fn file_was_over(&mut self, excess: u64) {
        let bytes = self.budget;
        self.budget = bytes.saturating_sub(excess);
        self.settled = false;
        self.miss(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = 10_000_000;
    const FULL_HD: CaptureSize = CaptureSize {
        width: 1920,
        height: 1080,
    };

    fn planned(
        limit_mb: u32,
        seconds: i64,
        source: (i32, i32),
        fps: f64,
    ) -> Option<(i32, i32, u8)> {
        let source = CaptureSize {
            width: source.0,
            height: source.1,
        };
        plan(limit_bytes(limit_mb), seconds * SECOND, source, fps)
            .map(|plan| (plan.size.width, plan.size.height, plan.frame_rate))
    }

    #[test]
    fn the_picture_follows_the_limit_and_the_length() {
        let hd = (1920, 1080);
        for (limit_mb, seconds, source, fps, expected) in [
            // t261222-29ae's table, 1080p60.
            (10, 15, hd, 60.0, Some((1920, 1080, 30))),
            (10, 60, hd, 60.0, Some((1280, 720, 30))),
            (10, 110, hd, 60.0, Some((960, 540, 30))),
            (25, 15, hd, 60.0, Some((1920, 1080, 60))),
            (25, 60, hd, 60.0, Some((1920, 1080, 30))),
            (25, 180, hd, 60.0, Some((1280, 720, 30))),
            (50, 15, hd, 60.0, Some((1920, 1080, 60))),
            (50, 60, hd, 60.0, Some((1920, 1080, 30))),
            (50, 180, hd, 60.0, Some((1920, 1080, 30))),
            // The longest range each limit takes, and one second more.
            (10, 114, hd, 60.0, Some((960, 540, 30))),
            (10, 115, hd, 60.0, None),
            (25, 286, hd, 60.0, Some((960, 540, 30))),
            (25, 287, hd, 60.0, None),
            (50, 572, hd, 60.0, Some((960, 540, 30))),
            (50, 573, hd, 60.0, None),
            // A recording that delivers 30 a second gains nothing from 60.
            (50, 15, hd, 30.0, Some((1920, 1080, 30))),
            // Never enlarged; the shape is kept and both sides are even.
            (10, 15, (640, 360), 60.0, Some((640, 360, 60))),
            (10, 60, (3440, 1440), 60.0, Some((1484, 622, 30))),
            (50, 60, (1281, 721), 60.0, Some((1280, 720, 60))),
            (10, 110, (1080, 1921), 60.0, Some((540, 960, 30))),
        ] {
            assert_eq!(
                planned(limit_mb, seconds, source, fps),
                expected,
                "{limit_mb} MB, {seconds} s, {source:?} at {fps}"
            );
        }
        for (limit_mb, longest) in [(10, 114), (25, 286), (50, 572)] {
            assert_eq!(longest_seconds(limit_bytes(limit_mb)), longest);
        }
    }

    #[test]
    fn the_encoder_average_makes_up_for_missing_frames() {
        let ask = |frames| encoder_average(1_000_000.0, 30, 60 * SECOND, frames);
        assert_eq!(ask(1800), 1_000_000);
        assert_eq!(ask(450), 4_000_000);
        assert_eq!(ask(3600), 500_000);
        // A still window: a handful of frames in a minute, or none.
        assert_eq!(ask(3), 240_000_000);
        assert_eq!(ask(0), 240_000_000);
    }

    /// Runs the passes over an encoder that makes `quality(height)` bytes at
    /// the fixed quality (`None`: it takes none) and `bytes(height, bitrate)`
    /// at a bitrate. Gives back what it was asked for, as `Q720` or `B720`, and
    /// the one kept.
    fn run(
        seconds: i64,
        quality: Option<&dyn Fn(i32) -> f64>,
        bytes: &dyn Fn(i32, f64) -> f64,
    ) -> (Vec<String>, Option<String>) {
        let plan = plan(10_000_000, seconds * SECOND, FULL_HD, 60.0).unwrap();
        let mut passes = Passes::new(&plan, FULL_HD);
        let mut asked = Vec::new();
        while let Some((size, rate)) = passes.next() {
            let (mode, bytes) = match (rate, quality) {
                (Rate::Quality, None) => {
                    passes.no_quality();
                    continue;
                }
                (Rate::Quality, Some(quality)) => ("Q", quality(size.height)),
                (Rate::Bitrate(bitrate), _) => ("B", bytes(size.height, bitrate)),
            };
            asked.push(format!("{mode}{}", size.height));
            passes.record(bytes as u64, asked.last().unwrap().clone());
        }
        (asked, passes.take())
    }

    #[test]
    fn a_range_that_fits_at_the_quality_is_not_steered() {
        // Unshrunk, a sixth of the budget is as good as all of it.
        let steered = |_: i32, _: f64| unreachable!("steered to a bitrate");
        for bytes in [1.5e6, 9e6] {
            let (asked, kept) = run(15, Some(&|_| bytes), &steered);
            assert_eq!((asked, kept), (vec!["Q1080".into()], Some("Q1080".into())));
        }
        // Shrunk, but close to the budget (8.5 MB): there is no room for more.
        let (asked, kept) = run(60, Some(&|_| 8e6), &steered);
        assert_eq!((asked, kept), (vec!["Q720".into()], Some("Q720".into())));
    }

    #[test]
    fn a_pass_that_misses_is_retried_smaller() {
        let span = 60.0;
        let on_target = |_: i32, bitrate: f64| bitrate * span / 8.0;
        let over = |_: i32| 1e9;
        // The bitrate starts at the plan's own, whatever the quality came to.
        let plan = plan(10_000_000, 60 * SECOND, FULL_HD, 60.0).unwrap();
        let mut passes = Passes::new(&plan, FULL_HD);
        passes.record(1_000_000_000, ());
        assert_eq!(
            passes.next(),
            Some((plan.size, Rate::Bitrate(plan.bitrate * MARGIN)))
        );
        assert_eq!(run(60, Some(&over), &on_target).0, ["Q720", "B720"]);
        // A tenth over: less bitrate is enough.
        let (asked, kept) = run(60, Some(&over), &|h, b| on_target(h, b) * 1.1);
        assert_eq!(asked, ["Q720", "B720", "B720"]);
        assert_eq!(kept.as_deref(), Some("B720"));
        // A floor the bitrate does not move: only a smaller picture helps.
        let floor = |h: i32, _: f64| f64::from(h).powi(2) * 20.0;
        let (asked, kept) = run(60, Some(&over), &floor);
        assert_eq!(asked, ["Q720", "B720", "B720", "B540"]);
        assert_eq!(kept.as_deref(), Some("B540"));
        assert!(floor(540, 0.0) <= plan.budget as f64);
        // Nothing fits: four passes at a bitrate, and no file.
        let (asked, kept) = run(60, Some(&over), &|_, _| 1e9);
        assert_eq!(asked, ["Q720", "B720", "B720", "B540", "B360"]);
        assert_eq!(kept, None);
        // An encoder that takes no quality gets the same four.
        let (asked, kept) = run(60, None, &|_, _| 1e9);
        assert_eq!(asked, ["B720", "B720", "B540", "B360"]);
        assert_eq!(kept, None);
    }

    #[test]
    fn a_quiet_picture_is_tried_unshrunk() {
        let quiet = |_: i32| 1e6;
        let full_is_over = |h: i32| if h == 1080 { 1e9 } else { 1e6 };
        // Fits unshrunk.
        let (asked, kept) = run(60, Some(&quiet), &|_, _| 1e9);
        assert_eq!(asked, ["Q720", "Q1080"]);
        assert_eq!(kept.as_deref(), Some("Q1080"));
        // Does at a bitrate.
        let (asked, kept) = run(60, Some(&full_is_over), &|_, b| b * 60.0 / 8.0);
        assert_eq!(asked, ["Q720", "Q1080", "B1080"]);
        assert_eq!(kept.as_deref(), Some("B1080"));
        // Does not at either: the shrunk one stays.
        let (asked, kept) = run(60, Some(&full_is_over), &|_, _| 1e9);
        assert_eq!(asked, ["Q720", "Q1080", "B1080"]);
        assert_eq!(kept.as_deref(), Some("Q720"));
        // Without a quality, at two bitrates.
        let (asked, kept) = run(60, None, &|h, _| full_is_over(h));
        assert_eq!(asked, ["B720", "B1080", "B1080"]);
        assert_eq!(kept.as_deref(), Some("B720"));
        // Close to the budget is not quiet.
        let (asked, _) = run(60, None, &|_, b| b * 60.0 / 8.0 * 0.9);
        assert_eq!(asked, ["B720"]);
    }

    #[test]
    fn a_file_over_the_limit_is_a_miss() {
        let plan = plan(10_000_000, 60 * SECOND, FULL_HD, 60.0).unwrap();
        let first = Rate::Bitrate(plan.bitrate * MARGIN);
        let mut passes = Passes::new(&plan, FULL_HD);
        let fits_then_file_is_over = |passes: &mut Passes<()>| {
            passes.record(plan.budget - 1, ());
            assert_eq!(passes.next(), None);
            passes.take().unwrap();
            passes.file_was_over(100_000);
        };
        // A quality has nothing to turn down: a bitrate takes over.
        fits_then_file_is_over(&mut passes);
        assert_eq!(passes.next(), Some((plan.size, first)));
        // What fitted the budget before does not now.
        passes.record(plan.budget - 1, ());
        assert!(passes.take().is_none());

        let mut passes = Passes::new(&plan, FULL_HD);
        passes.no_quality();
        fits_then_file_is_over(&mut passes);
        let (Some((_, Rate::Bitrate(asked))), Rate::Bitrate(first)) = (passes.next(), first) else {
            panic!("not steered to a bitrate");
        };
        assert!(asked < first, "{asked} is not under {first}");
    }
}
