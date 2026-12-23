use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use windows::Win32::System::SystemInformation::GetLocalTime;

use super::failure::{self, Failure};
use crate::ring_buffer;

use super::{ExportFailure, ExportPart, ExportRequest, CAPACITY_MARGIN_BYTES};

pub(super) fn validate_request(request: &ExportRequest) -> Result<(), ExportFailure> {
    if request.session_id.trim().is_empty() {
        return Err(ExportFailure::new(failure::no_session_id()));
    }
    if request.start_100ns < 0 || request.end_100ns <= request.start_100ns {
        return Err(ExportFailure::new(Failure::RangeInvalid));
    }
    if request.game_name.trim().is_empty() {
        return Err(ExportFailure::new(Failure::NoGameName));
    }
    // Checked on `output_file`, which is the field that actually reaches the
    // filesystem (task1210). It used to check `output_directory`, and when
    // task1050 moved every real caller onto `output_file` the guard kept
    // passing while looking at a field nobody filled -- so deleting that field
    // without moving the check would have removed the guard in silence.
    if request.output_file.as_ref().is_some_and(|path| {
        path.components()
            .any(|component| component == Component::ParentDir)
    }) {
        return Err(ExportFailure::new(Failure::OutputRelativeTraversal));
    }
    Ok(())
}

pub(super) struct SelectedRange {
    start_100ns: i64,
    end_100ns: i64,
    segments: Vec<ring_buffer::SegmentRecord>,
    gaps: Vec<(i64, i64)>,
}

pub(super) fn select_range(
    manifest: &ring_buffer::SessionManifest,
    start_100ns: i64,
    end_100ns: i64,
) -> SelectedRange {
    let segments = manifest
        .segments
        .iter()
        .filter(|segment| segment.end_100ns > start_100ns && segment.start_100ns < end_100ns)
        .cloned()
        .collect::<Vec<_>>();
    let gaps = manifest
        .gaps
        .iter()
        .filter(|gap| gap.end_100ns > start_100ns && gap.start_100ns < end_100ns)
        .map(|gap| (gap.start_100ns, gap.end_100ns))
        .collect::<Vec<_>>();
    SelectedRange {
        start_100ns,
        end_100ns,
        segments,
        gaps,
    }
}

/// Gap queries shared by export planning and MCP's session spans.
pub(crate) struct GapIndex(Vec<(i64, i64)>);

impl GapIndex {
    pub(crate) fn new(mut gaps: Vec<(i64, i64)>) -> Self {
        gaps.sort_unstable_by_key(|&(start, _)| start);
        // Each suffix stores its earliest end, so one lookup answers whether any
        // gap starts after the previous segment and ends before the next one.
        // Overlapping segments can make previous.end_100ns move backwards.
        let mut minimum_end = i64::MAX;
        for (_, end) in gaps.iter_mut().rev() {
            minimum_end = minimum_end.min(*end);
            *end = minimum_end;
        }
        Self(gaps)
    }

    pub(crate) fn between(&self, previous_end: i64, next_start: i64) -> bool {
        let index = self.0.partition_point(|&(start, _)| start < previous_end);
        self.0.get(index).is_some_and(|&(_, end)| end <= next_start)
    }
}

pub(super) fn plan_parts(range: SelectedRange) -> Result<Vec<ExportPart>, ExportFailure> {
    let SelectedRange {
        start_100ns,
        end_100ns,
        segments: mut selected,
        gaps,
    } = range;
    if selected.is_empty() {
        return Err(ExportFailure::new(failure::range_has_no_segment()));
    }
    selected.sort_by_key(|segment| segment.start_100ns);
    let gaps = GapIndex::new(gaps);

    let mut groups: Vec<Vec<ring_buffer::SegmentRecord>> = Vec::new();
    for segment in selected {
        let split = groups
            .last()
            .and_then(|group| group.last())
            .is_some_and(|previous| gaps.between(previous.end_100ns, segment.start_100ns));
        if split || groups.is_empty() {
            groups.push(Vec::new());
        }
        groups.last_mut().unwrap().push(segment);
    }
    Ok(groups
        .into_iter()
        .map(|segments| ExportPart {
            start_100ns: start_100ns.max(segments.first().unwrap().start_100ns),
            end_100ns: end_100ns.min(segments.last().unwrap().end_100ns),
            segments,
        })
        .collect())
}

/// Splits every part again where the picture size changes between two
/// segments: a recording switches resolution when its window is resized, and
/// one MP4 holds one size (`probe_source_types` refuses a mix). A segment whose
/// size cannot be read never splits -- the probe still has the last word.
pub(super) fn split_at_size_changes(
    parts: Vec<ExportPart>,
    size_of: impl Fn(&ring_buffer::SegmentRecord) -> Option<(u32, u32)>,
) -> Vec<ExportPart> {
    let mut out = Vec::new();
    for part in parts {
        let mut groups: Vec<Vec<ring_buffer::SegmentRecord>> = Vec::new();
        let mut last_size = None;
        for segment in part.segments {
            let size = size_of(&segment);
            if groups.is_empty() || size.is_some() && last_size.is_some() && size != last_size {
                groups.push(Vec::new());
            }
            last_size = size.or(last_size);
            groups.last_mut().unwrap().push(segment);
        }
        out.extend(groups.into_iter().map(|segments| ExportPart {
            start_100ns: part.start_100ns.max(segments.first().unwrap().start_100ns),
            end_100ns: part.end_100ns.min(segments.last().unwrap().end_100ns),
            segments,
        }));
    }
    out
}

fn default_output_directory() -> Result<PathBuf, ExportFailure> {
    default_output_directory_from(
        crate::capture::buffer_root_override(),
        std::env::var_os("USERPROFILE").as_deref(),
    )
}

/// The rule, as a pure function so the override can be passed in rather than
/// read from `buffer_root_override()`'s process-wide `OnceLock` (same shape as
/// `clips::resolve_clip_directory`, task3910).
///
/// With `LIVEBACK_BUFFER_ROOT` set, the default lands in `<root>\Exports`
/// instead of the user's `Videos\Liveback`: an isolated agent run would
/// otherwise write its stills -- the review screen's `s` -- straight into the
/// user's own folder, which is what happened on task t260913-3842. `Exports`
/// rather than `Screenshots` because the automatic export route takes the same
/// default when no file was named.
///
/// A path the user picked themselves (`requested = Some`) is untouched; that
/// is `resolve_output_directory`'s job, not this one.
pub(super) fn default_output_directory_from(
    override_root: Option<&Path>,
    user_profile: Option<&OsStr>,
) -> Result<PathBuf, ExportFailure> {
    if let Some(root) = override_root {
        return Ok(root.join("Exports"));
    }
    user_profile
        .map(PathBuf::from)
        .map(|path| path.join("Videos").join("Liveback"))
        .ok_or_else(|| ExportFailure::new(Failure::VideosFolderUnresolved))
}

// Policy change (2026-07-24, user decision on task 024): output_directory is no
// longer confined to Videos\Liveback. This is a personal, single-user local
// tool, and the only source of a custom path is a native folder-picker dialog
// the user drives themselves, so the risk of an attacker-controlled path is
// negligible. What's still enforced: the path must be absolute (no relative
// traversal), and it must resolve to a plausible directory (either it already
// exists and is a directory, or its immediate parent exists) rather than an
// arbitrary nonsense path.
pub(super) fn resolve_output_directory(requested: Option<&Path>) -> Result<PathBuf, ExportFailure> {
    let Some(path) = requested else {
        return default_output_directory();
    };
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(ExportFailure::new(Failure::OutputMustBeAbsolute));
    }
    if path.is_file() {
        return Err(ExportFailure::new(Failure::OutputIsAFile));
    }
    if !path.exists() {
        let parent_exists = path.parent().is_some_and(Path::exists);
        if !parent_exists {
            return Err(ExportFailure::new(Failure::OutputParentMissing));
        }
    }
    Ok(path.to_path_buf())
}

pub(super) fn ensure_capacity(
    parts: &[ExportPart],
    output: &Path,
    free_bytes: &impl Fn(&Path) -> std::io::Result<u64>,
) -> Result<(), ExportFailure> {
    let selected_duration: i64 = parts
        .iter()
        .map(|part| part.end_100ns - part.start_100ns)
        .sum();
    let source_duration: i64 = parts
        .iter()
        .flat_map(|part| &part.segments)
        .map(|segment| segment.end_100ns - segment.start_100ns)
        .sum();
    let source_bytes: u64 = parts
        .iter()
        .flat_map(|part| &part.segments)
        .map(|segment| segment.bytes)
        .sum();
    let proportional = if source_duration > 0 {
        (u128::from(source_bytes) * selected_duration.max(0) as u128 / source_duration as u128)
            as u64
    } else {
        source_bytes
    };
    ensure_free(
        output,
        proportional.saturating_mul(120) / 100 + CAPACITY_MARGIN_BYTES,
        free_bytes,
    )
}

/// Refuses the export unless `path`'s volume keeps the recorder's floor free
/// after `needed` more bytes: the output's estimate, or the staged segments in
/// TEMP (t261101-e9ab).
pub(super) fn ensure_free(
    path: &Path,
    needed: u64,
    free_bytes: &impl Fn(&Path) -> std::io::Result<u64>,
) -> Result<(), ExportFailure> {
    let free = free_bytes(path)
        .map_err(|error| ExportFailure::new(failure::free_space_unreadable(error)))?;
    if free < ring_buffer::MIN_FREE_BYTES.saturating_add(needed) {
        return Err(ExportFailure::new(Failure::NotEnoughFreeSpace));
    }
    Ok(())
}

pub(super) fn sanitize_filename(value: &str) -> String {
    let sanitized = value
        .chars()
        .map(|character| {
            if matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            ) || character.is_control()
            {
                '_'
            } else {
                character
            }
        })
        .collect::<String>()
        .trim_matches([' ', '.'])
        .to_owned();
    if sanitized.is_empty() {
        "Replay".into()
    } else {
        sanitized.chars().take(80).collect()
    }
}

/// Local wall-clock `YYYYMMDD-HHMMSS` (design round18 §2/§4-1): unix seconds
/// used to be unreadable in a filename, and the file list has no separate
/// date column to fall back on. Seconds resolution is what keeps a burst of
/// saves inside the same minute from colliding on name alone -- the
/// `allocate_*_path` callers still add a numeric suffix on top for the same
/// second.
fn timestamp_label() -> String {
    let now = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
    )
}

pub(super) fn allocate_output_paths(
    directory: &Path,
    game: &str,
    part_count: usize,
) -> Vec<PathBuf> {
    allocate_free_path(directory, game, "mp4", part_count, |path| {
        path.exists() || partial_path(path).exists()
    })
}

/// The first `{game}_{YYYYMMDD-HHMMSS}[_NN][_partNN].{extension}` set none of
/// whose paths is `taken` (t261025-00ad: the one counter loop for exports and
/// screenshots). `_partNN` only when there is more than one part; `_NN` from
/// the first collision on.
fn allocate_free_path(
    directory: &Path,
    game: &str,
    extension: &str,
    part_count: usize,
    taken: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let base = format!("{}_{}", sanitize_filename(game), timestamp_label());
    let mut counter = 0u32;
    loop {
        let suffix = if counter == 0 {
            String::new()
        } else {
            format!("_{counter:02}")
        };
        let paths = (0..part_count)
            .map(|index| {
                let part = if part_count > 1 {
                    format!("_part{:02}", index + 1)
                } else {
                    String::new()
                };
                directory.join(format!("{base}{suffix}{part}.{extension}"))
            })
            .collect::<Vec<_>>();
        if !paths.iter().any(|path| taken(path)) {
            return paths;
        }
        counter = counter.saturating_add(1);
    }
}

/// What the save dialog opens with (task1050): the name the automatic route
/// would have chosen, so pressing 保存 straight away gives the old behaviour.
pub(super) fn suggested_export_filename(game: &str) -> String {
    format!("{}_{}.mp4", sanitize_filename(game), timestamp_label())
}

/// The files a job writes when the user named one in the save dialog
/// (task1050). One part is exactly the file they picked. A selection that
/// spans a gap is written as several, so the rest take `_partNN` off the same
/// stem -- the alternative is silently dropping all but one of them.
pub(super) fn named_output_paths(chosen: &Path, part_count: usize) -> Vec<PathBuf> {
    if part_count <= 1 {
        return vec![chosen.to_path_buf()];
    }
    let directory = chosen.parent().unwrap_or(Path::new("."));
    let stem = chosen
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export".to_owned());
    let extension = chosen
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mp4".to_owned());
    (0..part_count)
        .map(|index| directory.join(format!("{stem}_part{:02}.{extension}", index + 1)))
        .collect()
}

/// Same `{game}_{YYYYMMDD-HHMMSS}` base as the video exports, with a numeric
/// suffix on collision (task102). The suffix is what makes a burst of
/// screenshots inside one second land as separate files rather than
/// overwriting each other -- `timestamp_label` only has second resolution.
pub(super) fn allocate_screenshot_path(directory: &Path, game: &str) -> PathBuf {
    allocate_free_path(directory, game, "png", 1, Path::exists).remove(0)
}

pub(super) fn partial_path(final_path: &Path) -> PathBuf {
    final_path.with_extension("partial")
}

/// How much of the whole export is done, counting the part being written
/// (task1350): everything finished before it, plus how far into this one the
/// writer has got.
///
/// Clamped to the part's own span. The writer reports a sample's timestamp,
/// and the last samples of a part can sit a frame past its nominal end -- an
/// export must never report more than it has, and must never go backwards.
pub(super) fn processed_with_part(
    completed_100ns: i64,
    part_span_100ns: i64,
    into_part_100ns: i64,
) -> i64 {
    completed_100ns + into_part_100ns.clamp(0, part_span_100ns.max(0))
}

pub(super) fn ratio_millionths(processed: i64, total: i64) -> u32 {
    if total <= 0 {
        return 0;
    }
    ((processed.clamp(0, total) as i128 * 1_000_000 / total as i128) as u32).min(1_000_000)
}

pub(super) fn check_cancel(cancel: &AtomicBool) -> Result<(), ExportFailure> {
    if cancel.load(Ordering::Acquire) {
        Err(ExportFailure::cancelled())
    } else {
        Ok(())
    }
}
