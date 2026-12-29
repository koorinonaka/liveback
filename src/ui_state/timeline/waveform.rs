//! The recording's sound levels as the track draws them (t261222-a8f9): what
//! is known of the session on the stage, and one column per physical pixel of
//! whatever slice of it is in view.

use super::Viewport;
use crate::ring_buffer::{peaks::PEAK_SLOT_100NS, TimelineGap};

/// The tallest bar, in logical px.
const MAX_HEIGHT_PX: f32 = 10.0;
/// The level drawn at no height, -40 dB; full scale (255) is `MAX_HEIGHT_PX`.
const FLOOR_LEVEL: f32 = 85.0;
/// How much of the track dissolves while the ring overwrites its old end, the
/// same share the groove's fade covers.
const FADE_RATIO: f32 = 0.05;

/// The levels of the session on the stage, read piece by piece as it grows.
#[derive(Default)]
pub struct Waveform {
    session_id: String,
    slots: Vec<(i64, u8)>,
    /// Goes up whenever `slots` may differ, so a drawn image can tell that it
    /// is out of date.
    revision: u64,
}

impl Waveform {
    pub fn reset(&mut self, session_id: &str) {
        self.session_id = session_id.to_owned();
        self.slots.clear();
        self.revision += 1;
    }

    /// Where the next read starts: the newest slot again, because a segment
    /// boundary inside it leaves its louder half to the next block.
    pub fn read_from_100ns(&self) -> i64 {
        self.slots.last().map_or(i64::MIN, |(start, _)| *start)
    }

    /// Takes in what a read from `read_from_100ns` found. An answer about
    /// another session is dropped: the stage moved on while it was read.
    pub fn extend(&mut self, session_id: &str, read: Vec<(i64, u8)>) -> bool {
        let Some((first, _)) = read.first() else {
            return false;
        };
        if session_id != self.session_id {
            return false;
        }
        let kept = self.slots.partition_point(|(start, _)| start < first);
        self.slots.truncate(kept);
        self.slots.extend(read);
        self.revision += 1;
        true
    }

    /// `None` while there is nothing to draw.
    pub fn revision(&self) -> Option<u64> {
        (!self.slots.is_empty()).then_some(self.revision)
    }

    /// The loudest level under each of `width` pixels. Loudest, not average,
    /// or a short bang vanishes from a long recording.
    pub fn columns(&self, gaps: &[TimelineGap], viewport: &Viewport, width: usize) -> Vec<u8> {
        let mut columns = vec![0; width];
        let duration = viewport.duration_100ns.max(1);
        // Pixels times `duration`, so the edges are exact.
        let scaled = |time: i64| (time - viewport.start_100ns) * width as i64;
        let floor = |time| scaled(time).div_euclid(duration).clamp(0, width as i64) as usize;
        let ceil = |time| {
            let up = -(-scaled(time)).div_euclid(duration);
            up.clamp(0, width as i64) as usize
        };
        let first = self
            .slots
            .partition_point(|(start, _)| start + PEAK_SLOT_100NS <= viewport.start_100ns);
        for (start, level) in self.slots[first..]
            .iter()
            .take_while(|(start, _)| *start < viewport.end_100ns())
        {
            for column in &mut columns[floor(*start)..ceil(start + PEAK_SLOT_100NS)] {
                *column = (*column).max(*level);
            }
        }
        // A slot reaches up to 100 ms into a gap, which is many pixels of a
        // zoomed track.
        for gap in gaps {
            let (from, to) = (ceil(gap.start_100ns), floor(gap.end_100ns));
            if from < to {
                columns[from..to].fill(0);
            }
        }
        columns
    }
}

/// A level's bar in logical px. Anything recorded at all shows as 1px.
fn bar_height_px(level: u8) -> f32 {
    if level == 0 {
        return 0.0;
    }
    ((f32::from(level) - FLOOR_LEVEL) / (255.0 - FLOOR_LEVEL) * MAX_HEIGHT_PX)
        .round()
        .max(1.0)
}

/// The columns as white bars standing on the bottom row, `(width, height,
/// RGBA)` in physical pixels; the view tints it. `fade_start` lets the left end
/// come in from nothing.
pub fn waveform_rgba(columns: &[u8], scale: f32, fade_start: bool) -> (u32, u32, Vec<u8>) {
    let (width, height) = (columns.len(), (MAX_HEIGHT_PX * scale).round() as usize);
    let mut rgba = vec![0; width * height * 4];
    let fade_px = width as f32 * FADE_RATIO;
    for (x, level) in columns.iter().enumerate() {
        let bar = ((bar_height_px(*level) * scale).round() as usize).min(height);
        let alpha = if fade_start {
            (x as f32 / fade_px * 255.0).round() as u8
        } else {
            255
        };
        for y in height - bar..height {
            let at = (y * width + x) * 4;
            rgba[at..at + 4].copy_from_slice(&[255, 255, 255, alpha]);
        }
    }
    (width as u32, height as u32, rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOT: i64 = PEAK_SLOT_100NS;

    fn waveform(slots: &[(i64, u8)]) -> Waveform {
        let mut waveform = Waveform::default();
        waveform.reset("a");
        waveform.extend("a", slots.to_vec());
        waveform
    }

    fn view(start: i64, slots: i64) -> Viewport {
        Viewport {
            start_100ns: start,
            duration_100ns: slots * SLOT,
        }
    }

    #[test]
    fn each_pixel_takes_the_loudest_slot_under_it() {
        let levels = [10, 0, 200, 20, 30, 40];
        let slots: Vec<_> = (0..).map(|i| i * SLOT).zip(levels).collect();
        let whole = waveform(&slots);
        for (name, viewport, width, expected) in [
            ("one each", view(0, 6), 6, vec![10, 0, 200, 20, 30, 40]),
            ("a short peak survives", view(0, 6), 2, vec![200, 40]),
            ("an uneven split", view(0, 6), 4, vec![10, 200, 30, 40]),
            (
                "wider than the slots",
                view(SLOT, 2),
                4,
                vec![0, 0, 200, 200],
            ),
            (
                "a view starting inside a slot",
                view(SLOT / 2, 2),
                2,
                vec![10, 200],
            ),
            (
                "past both ends",
                view(-SLOT, 8),
                8,
                vec![0, 10, 0, 200, 20, 30, 40, 0],
            ),
            ("beside the recording", view(9 * SLOT, 2), 2, vec![0, 0]),
            ("no track yet", view(0, 6), 0, vec![]),
        ] {
            assert_eq!(whole.columns(&[], &viewport, width), expected, "{name}");
        }
    }

    #[test]
    fn nothing_is_drawn_where_nothing_was_recorded() {
        // No slot for the middle, and the first one reaching into the gap.
        let holed = waveform(&[(0, 90), (3 * SLOT, 80)]);
        let gap = TimelineGap {
            start_100ns: SLOT / 2,
            end_100ns: 3 * SLOT,
            reason: String::new(),
        };
        assert_eq!(
            holed.columns(&[gap], &view(0, 4), 8),
            [90, 0, 0, 0, 0, 0, 80, 80]
        );
    }

    #[test]
    fn a_later_read_extends_without_doubling_and_a_strangers_is_dropped() {
        let mut live = waveform(&[(0, 10), (SLOT, 20)]);
        assert_eq!(live.read_from_100ns(), SLOT);
        // The slot the segment boundary cut comes back louder.
        assert!(live.extend("a", vec![(SLOT, 90), (2 * SLOT, 30)]));
        assert_eq!(live.slots, [(0, 10), (SLOT, 90), (2 * SLOT, 30)]);

        let before = live.revision();
        assert!(!live.extend("b", vec![(0, 255)]));
        assert_eq!(live.revision(), before);

        live.reset("b");
        assert_eq!(live.revision(), None);
        assert!(!live.extend("a", vec![(0, 255)]));
    }

    #[test]
    fn a_bar_is_as_tall_as_its_level() {
        for (level, rows) in [(0, 0), (1, 1), (85, 1), (86, 1), (170, 5), (255, 10)] {
            for scale in [1, 2] {
                let (width, height, rgba) = waveform_rgba(&[level], scale as f32, false);
                assert_eq!((width, height), (1, 10 * scale));
                let alphas: Vec<u8> = rgba.chunks(4).map(|pixel| pixel[3]).collect();
                let bar = (rows * scale) as usize;
                let (above, below) = alphas.split_at(alphas.len() - bar);
                assert!(above.iter().all(|a| *a == 0), "level {level} at {scale}x");
                assert!(below.iter().all(|a| *a == 255), "level {level} at {scale}x");
            }
        }
    }

    #[test]
    fn the_overwritten_end_comes_in_from_nothing() {
        let (_, _, rgba) = waveform_rgba(&[255; 100], 1.0, true);
        let alphas: Vec<u8> = rgba[..400].chunks(4).map(|pixel| pixel[3]).collect();
        assert_eq!(alphas[..6], [0, 51, 102, 153, 204, 255]);
        assert!(alphas[5..].iter().all(|a| *a == 255));
    }
}
