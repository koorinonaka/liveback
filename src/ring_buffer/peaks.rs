//! How loud a recording's target was, for the timeline's waveform
//! (t261222-013d): one byte per 100 ms of track 0, taken while the PCM is
//! still in hand and kept in `<session_id>.peaks` beside the `.lvb`.
//!
//! Beside, not inside: an older build cuts a container off at the first record
//! kind it does not know. A lost or damaged `.peaks` only costs the waveform.
//!
//! The file is `LVPK`, a `u32` version, then blocks appended as the recording
//! runs, each a start time (`i64`, 100 ns, a multiple of the slot), a count
//! (`u32`) and that many levels. All little endian. Two blocks may name the
//! same slot (a segment boundary falls inside one); the louder level stands.

use std::{
    fs::{self, File},
    io::{self, Write},
    ops::Range,
    path::Path,
};

pub const PEAKS_EXTENSION: &str = "peaks";
/// How much time one level covers.
pub const PEAK_SLOT_100NS: i64 = 1_000_000;
const MAGIC: &[u8; 4] = b"LVPK";
const VERSION: u32 = 1;
/// What level 0 means; full scale is 255.
const FLOOR_DB: f32 = -60.0;

/// Levels of consecutive slots, the first one starting at `start_100ns`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeakBlock {
    start_100ns: i64,
    levels: Vec<u8>,
}

/// An absolute sample peak as a level. The cast saturates, which is what
/// clamps silence (`-inf` dB) to 0 and an overdriven sample to 255.
fn level(peak: f32) -> u8 {
    ((20.0 * peak.log10() - FLOOR_DB) / -FLOOR_DB * 255.0).round() as u8
}

/// Folds packet peaks into slots until the next segment boundary takes them.
#[derive(Default)]
pub(crate) struct PeakFold(Vec<PeakBlock>);

impl PeakFold {
    /// Marks every slot the packet touches: a packet carries one peak, so
    /// where inside it the peak was is not known.
    pub(crate) fn push(&mut self, start_100ns: i64, end_100ns: i64, peak: f32) {
        let level = level(peak);
        let last = (end_100ns - 1).max(start_100ns);
        for slot in start_100ns.div_euclid(PEAK_SLOT_100NS)..=last.div_euclid(PEAK_SLOT_100NS) {
            self.mark(slot * PEAK_SLOT_100NS, level);
        }
    }

    fn mark(&mut self, start_100ns: i64, level: u8) {
        if let Some(block) = self.0.last_mut() {
            let offset = (start_100ns - block.start_100ns) / PEAK_SLOT_100NS;
            if let Some(known) = usize::try_from(offset)
                .ok()
                .and_then(|offset| block.levels.get_mut(offset))
            {
                *known = (*known).max(level);
                return;
            }
            if offset == block.levels.len() as i64 {
                block.levels.push(level);
                return;
            }
        }
        self.0.push(PeakBlock {
            start_100ns,
            levels: vec![level],
        });
    }

    pub(crate) fn take(&mut self) -> Vec<PeakBlock> {
        std::mem::take(&mut self.0)
    }
}

/// The recording's end of the file, held by the thread that owns the `.lvb`.
#[derive(Default)]
pub(crate) struct PeakWriter {
    file: Option<File>,
    failed: bool,
}

impl PeakWriter {
    /// Appends `blocks` to the file beside `container`, which the first call
    /// creates. The first failure is also the last attempt: anything appended
    /// behind a torn block would be read as part of it.
    pub(crate) fn append(&mut self, container: &Path, blocks: &[PeakBlock]) {
        if self.failed {
            return;
        }
        if let Err(error) = self.try_append(container, blocks) {
            self.failed = true;
            tracing::warn!(
                event = "peaks_write_failed",
                %error,
                "the sound levels could not be written; the recording goes on without a waveform"
            );
        }
    }

    fn try_append(&mut self, container: &Path, blocks: &[PeakBlock]) -> io::Result<()> {
        let mut bytes = Vec::new();
        let file = match &mut self.file {
            Some(file) => file,
            None => {
                bytes.extend_from_slice(MAGIC);
                bytes.extend_from_slice(&VERSION.to_le_bytes());
                self.file
                    .insert(File::create(container.with_extension(PEAKS_EXTENSION))?)
            }
        };
        for block in blocks {
            bytes.extend_from_slice(&block.start_100ns.to_le_bytes());
            bytes.extend_from_slice(&(block.levels.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&block.levels);
        }
        file.write_all(&bytes)
    }
}

/// The slots of a session that overlap `range`, oldest first, as
/// `(start_100ns, level)`. A slot nothing was recorded for is absent. `None`
/// when the session has no levels to show: no file, another version, damage.
/// Works on a session still being recorded.
pub fn read_peaks(root: &Path, session_id: &str, range: Range<i64>) -> Option<Vec<(i64, u8)>> {
    let container = super::sessions::container_path(root, session_id).ok()??;
    let blocks = decode(&fs::read(container.with_extension(PEAKS_EXTENSION)).ok()?)?;
    let mut slots: Vec<(i64, u8)> = blocks
        .iter()
        .flat_map(|block| {
            (block.start_100ns..)
                .step_by(PEAK_SLOT_100NS as usize)
                .zip(block.levels.iter().copied())
        })
        .filter(|(start, _)| *start < range.end && start + PEAK_SLOT_100NS > range.start)
        .collect();
    // Loudest first within a slot, which is the one `dedup` keeps.
    slots.sort_unstable_by_key(|(start, level)| (*start, std::cmp::Reverse(*level)));
    slots.dedup_by_key(|(start, _)| *start);
    Some(slots)
}

/// Every whole block; a last one cut short is dropped.
fn decode(bytes: &[u8]) -> Option<Vec<PeakBlock>> {
    let mut rest = bytes
        .strip_prefix(MAGIC)?
        .strip_prefix(&VERSION.to_le_bytes())?;
    let mut blocks = Vec::new();
    while let Some((head, tail)) = rest.split_first_chunk::<12>() {
        let start_100ns = i64::from_le_bytes(head[..8].try_into().ok()?);
        let count = u32::from_le_bytes(head[8..].try_into().ok()?);
        // Not a time this format can hold: damage, not a short tail. The
        // spare slot is the one past the end that a reader steps to.
        if start_100ns % PEAK_SLOT_100NS != 0
            || start_100ns
                .checked_add((i64::from(count) + 1) * PEAK_SLOT_100NS)
                .is_none()
        {
            return None;
        }
        let Some((levels, next)) = tail.split_at_checked(count as usize) else {
            break;
        };
        blocks.push(PeakBlock {
            start_100ns,
            levels: levels.to_vec(),
        });
        rest = next;
    }
    Some(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TmpDir;

    const MS: i64 = 10_000;

    fn block(start_ms: i64, levels: &[u8]) -> PeakBlock {
        PeakBlock {
            start_100ns: start_ms * MS,
            levels: levels.to_vec(),
        }
    }

    /// A session with `bytes` as its `.peaks`; the container only has to exist.
    fn session(name: &str, bytes: &[u8]) -> TmpDir {
        let root = TmpDir::new(&format!("livia-peaks-{name}"));
        fs::create_dir_all(&*root).expect("root");
        fs::write(root.join("s.lvb"), b"").expect("container");
        fs::write(root.join("s.peaks"), bytes).expect("levels");
        root
    }

    fn all(root: &Path) -> Option<Vec<(i64, u8)>> {
        read_peaks(root, "s", i64::MIN..i64::MAX)
    }

    #[test]
    fn packets_fold_into_the_slots_they_touch() {
        // (packets as (start ms, end ms, peak), blocks)
        type Case = (&'static str, &'static [(i64, i64, f32)], Vec<PeakBlock>);
        let cases: Vec<Case> = vec![
            (
                "the loudest packet of a slot stands",
                &[(0, 10, 0.1), (10, 20, 1.0), (20, 30, 0.01)],
                vec![block(0, &[255])],
            ),
            (
                "a packet across an edge marks both sides, one ending on it does not",
                &[(95, 105, 0.1), (105, 200, 0.01)],
                vec![block(0, &[170, 170])],
            ),
            (
                "silence is level 0, not an absent slot",
                &[(0, 300, 0.0), (300, 310, 0.001), (400, 410, 0.01)],
                vec![block(0, &[0, 0, 0, 0, 85])],
            ),
            (
                "a hole in time starts a block on its own slot",
                &[(110, 120, 1.0), (550, 560, 0.1)],
                vec![block(100, &[255]), block(500, &[170])],
            ),
            (
                "past full scale stays at the top; time before zero rounds down",
                &[(-10, -5, 4.0)],
                vec![block(-100, &[255])],
            ),
        ];
        for (name, packets, expected) in cases {
            let mut fold = PeakFold::default();
            for (start, end, peak) in packets {
                fold.push(start * MS, end * MS, *peak);
            }
            assert_eq!(fold.take(), expected, "{name}");
            assert!(fold.take().is_empty(), "{name}: taken once");
        }
    }

    /// The bytes themselves, so a change of format cannot pass by changing
    /// the writer and the reader together.
    #[test]
    fn the_file_is_a_header_and_appended_blocks() {
        let root = session("format", b"");
        let mut writer = PeakWriter::default();
        writer.append(&root.join("s.lvb"), &[block(100, &[7, 9])]);
        writer.append(&root.join("s.lvb"), &[block(200, &[200])]);
        assert_eq!(
            fs::read(root.join("s.peaks")).expect("written"),
            [
                &b"LVPK\x01\0\0\0"[..],
                &[0x40, 0x42, 0x0F, 0, 0, 0, 0, 0, 2, 0, 0, 0, 7, 9],
                &[0x80, 0x84, 0x1E, 0, 0, 0, 0, 0, 1, 0, 0, 0, 200],
            ]
            .concat()
        );
        // The second block repeats the first one's last slot: the louder stands.
        assert_eq!(all(&root), Some(vec![(100 * MS, 7), (200 * MS, 200)]));
        // A slot belongs to a range it only overlaps.
        assert_eq!(
            read_peaks(&root, "s", 0..100 * MS + 1),
            Some(vec![(100 * MS, 7)])
        );
        assert_eq!(
            read_peaks(&root, "s", 200 * MS..900 * MS),
            Some(vec![(200 * MS, 200)])
        );
    }

    #[test]
    fn a_short_tail_is_dropped_and_damage_is_no_levels() {
        let whole = [
            &b"LVPK\x01\0\0\0"[..],
            &[0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 50],
        ]
        .concat();
        let with = |tail: &[u8]| [&whole[..], tail].concat();
        let first = Some(vec![(0, 50)]);
        let cases = [
            ("whole", whole.clone(), first.clone()),
            (
                "cut in the levels",
                with(&[0x40, 0x42, 0x0F, 0, 0, 0, 0, 0, 2, 0, 0, 0, 7]),
                first.clone(),
            ),
            ("cut in the head", with(&[0x40, 0x42]), first),
            ("header only", whole[..8].to_vec(), Some(Vec::new())),
            ("empty", Vec::new(), None),
            ("another version", b"LVPK\x02\0\0\0".to_vec(), None),
            (
                "a start off the slot grid",
                with(&[1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 7]),
                None,
            ),
            // 9_223_372_036_854_000_000: on the grid, but the end overflows.
            (
                "a start at the end of time",
                with(
                    &[
                        &9_223_372_036_854_000_000i64.to_le_bytes()[..],
                        &[1, 0, 0, 0, 7],
                    ]
                    .concat(),
                ),
                None,
            ),
        ];
        for (name, bytes, expected) in cases {
            assert_eq!(all(&session("damage", &bytes)), expected, "{name}");
        }
        let gone = session("gone", &whole);
        fs::remove_file(gone.join("s.peaks")).expect("remove");
        assert_eq!(all(&gone), None, "no file");
    }
}
