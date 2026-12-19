//! The recorded session as a list of segments on its absolute timeline, in
//! 100ns ticks. Engine types: playback, the MCP server and the review screen
//! (`ui_state::timeline`, which re-exports them) all read the same snapshot.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::ring_buffer::{MarkerRecord, RingBuffer, SegmentRecord, SessionManifest, TimelineGap};

pub const HNS_PER_SECOND: i64 = 10_000_000;

/// The system's QPC clock in 100ns ticks -- the base WGC's `SystemRelativeTime`
/// and the playback clock both count in.
pub(crate) fn qpc_now_100ns() -> i64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut count, mut frequency) = (0i64, 0i64);
    // SAFETY: both write one i64 through a valid pointer; they cannot fail
    // on Windows XP and later.
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    if frequency <= 0 {
        return 0;
    }
    count / frequency * HNS_PER_SECOND + count % frequency * HNS_PER_SECOND / frequency
}

/// One frame at 60fps -- the minimum selectable range.
pub fn min_frame_100ns() -> i64 {
    (HNS_PER_SECOND + 59) / 60
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineSegment {
    pub index: u64,
    pub start_100ns: i64,
    pub end_100ns: i64,
    /// Shift applied to each audio track to seat its priming access unit
    /// (task204), one entry per track in track order (task1270). Empty, or a
    /// zero, for recordings made before priming existed.
    pub audio_offsets_100ns: Vec<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimelineSnapshot {
    pub session_id: String,
    pub segments: Vec<TimelineSegment>,
    pub gaps: Vec<TimelineGap>,
    pub live_edge_100ns: i64,
    pub target_title: Option<String>,
    /// The executable behind the captured window (task2350). `None` for a
    /// monitor recording and for everything recorded before the container
    /// carried it.
    pub target_executable: Option<String>,
    /// That executable's full image path (2026-09-20). `None` for everything
    /// recorded before the container carried it.
    pub target_executable_path: Option<String>,
    /// The executables this session recorded audio for, in track order
    /// (task1250). Empty for every recording made before multi-track audio,
    /// which is what makes the mixer stay hidden for them.
    pub audio_tracks: Vec<String>,
}

impl TimelineSnapshot {
    /// `manifestToTimeline`: sorts segments by start, live edge = last end.
    pub fn from_manifest(manifest: &SessionManifest) -> Self {
        let segments = manifest
            .segments
            .iter()
            .map(TimelineSegment::from)
            .collect();
        Self::from_unsorted(manifest, segments, manifest.gaps.clone())
    }

    /// Move the segments and gaps out of a private manifest copy. Metadata
    /// and markers stay available to the caller. Never use on a live catalog.
    pub fn take_from_manifest(manifest: &mut SessionManifest) -> Self {
        let segments = std::mem::take(&mut manifest.segments)
            .into_iter()
            .map(|segment| TimelineSegment {
                index: segment.index,
                start_100ns: segment.start_100ns,
                end_100ns: segment.end_100ns,
                audio_offsets_100ns: segment.audio_offsets_100ns,
            })
            .collect();
        let gaps = std::mem::take(&mut manifest.gaps);
        Self::from_unsorted(manifest, segments, gaps)
    }

    fn from_unsorted(
        manifest: &SessionManifest,
        mut segments: Vec<TimelineSegment>,
        gaps: Vec<TimelineGap>,
    ) -> Self {
        segments.sort_by_key(|segment| segment.start_100ns);
        let live_edge = segments.last().map_or(0, |segment| segment.end_100ns);
        Self::from_parts(manifest, segments, gaps, live_edge)
    }

    fn from_parts(
        manifest: &SessionManifest,
        segments: Vec<TimelineSegment>,
        gaps: Vec<TimelineGap>,
        live_edge_100ns: i64,
    ) -> Self {
        Self {
            session_id: manifest.session_id.clone(),
            live_edge_100ns,
            segments,
            gaps,
            target_title: manifest.target_title.clone(),
            target_executable: manifest.target_executable.clone(),
            target_executable_path: manifest.target_executable_path.clone(),
            audio_tracks: manifest
                .audio_tracks
                .iter()
                .map(|track| track.executable_name.clone())
                .collect(),
        }
    }

    pub fn start_100ns(&self) -> i64 {
        self.segments.first().map(|s| s.start_100ns).unwrap_or(0)
    }

    /// `toTimelineView().duration100ns`.
    pub fn full_duration_100ns(&self) -> i64 {
        (self.live_edge_100ns - self.start_100ns()).max(0)
    }

    /// How full the ring is (t260928-2f77): the recorded span against the
    /// session's retention window, clamped to `0.0..=1.0`. At `1.0` the old
    /// end is being overwritten -- the DS Timeline's `overwriting`. A session
    /// with no retention limit (`NO_RETENTION_LIMIT`, 0) never fills. The
    /// byte cap is deliberately not part of this.
    pub fn ring_fill(&self, retention_minutes: u16) -> f64 {
        if retention_minutes == crate::ring_buffer::NO_RETENTION_LIMIT {
            return 0.0;
        }
        let window = i64::from(retention_minutes) * 60 * HNS_PER_SECOND;
        (self.full_duration_100ns() as f64 / window as f64).clamp(0.0, 1.0)
    }

    /// 前方スナップ: 指定時刻が gap/prune 範囲なら次に記録済みの時刻へ進める。
    pub fn snap_to_recorded_time(&self, time_100ns: i64) -> Option<i64> {
        if self
            .segments
            .iter()
            .any(|s| time_100ns >= s.start_100ns && time_100ns < s.end_100ns)
        {
            return Some(time_100ns);
        }
        self.segments
            .iter()
            .find(|s| s.start_100ns >= time_100ns)
            .map(|s| s.start_100ns)
    }

    pub fn clamp_range(&self, start: i64, end: i64, min_frame_100ns: i64) -> Option<(i64, i64)> {
        let start = self.snap_to_recorded_time(start)?;
        let end = self.snap_to_recorded_time(end)?;
        (end - start >= min_frame_100ns).then_some((start, end))
    }

    pub fn next_range(
        &self,
        current: Option<(i64, i64)>,
        follows_live: bool,
        min_frame_100ns: i64,
    ) -> (i64, i64) {
        let live_range = (self.start_100ns(), self.live_edge_100ns - 1);
        if follows_live {
            return live_range;
        }
        let (start, end) = current.unwrap_or((0, 0));
        self.clamp_range(start, end, min_frame_100ns)
            .unwrap_or(live_range)
    }

    /// `None` seconds = 全体.
    pub fn quick_range(&self, seconds: Option<f64>, min_frame_100ns: i64) -> Option<(i64, i64)> {
        let start = match seconds {
            None => self.start_100ns(),
            Some(seconds) => {
                self.live_edge_100ns - (seconds * HNS_PER_SECOND as f64).round() as i64
            }
        };
        self.clamp_range(start, self.live_edge_100ns - 1, min_frame_100ns)
    }

    /// Last input for which a forward snap exists. A segment accepts
    /// everything through its start (including gaps before it), then
    /// everything strictly before its end. Take the maximum across segments
    /// so even overlapping or empty intervals match snap_to_recorded_time.
    pub fn last_snappable_time(&self) -> Option<i64> {
        self.segments
            .iter()
            .map(|s| s.start_100ns.max(s.end_100ns.saturating_sub(1)))
            .max()
    }

    /// `toTimelineView`'s marker filter: only markers that land on recorded
    /// time survive, unmapped -- the surviving `time_100ns` stays the exact
    /// backend identity.
    pub fn recorded_markers(&self, markers_100ns: &[i64]) -> Vec<i64> {
        if markers_100ns.is_empty() {
            return Vec::new();
        }
        let Some(last) = self.last_snappable_time() else {
            return Vec::new();
        };
        markers_100ns
            .iter()
            .copied()
            .filter(|&marker| marker <= last)
            .collect()
    }

    /// `findCoveringSegment`: exact cover or nothing -- deliberately NOT the
    /// forward snap, so a hover inside a gap resolves to the placeholder
    /// instead of an unrelated later segment. Binary search: segments are
    /// sorted and never overlap, and a long session has hundreds of them to
    /// answer on every pointer move.
    pub fn find_covering_segment(&self, time_100ns: i64) -> Option<&TimelineSegment> {
        let segments = &self.segments;
        let mut low = 0isize;
        let mut high = segments.len() as isize - 1;
        while low <= high {
            let mid = ((low + high) >> 1) as usize;
            let segment = &segments[mid];
            if time_100ns < segment.start_100ns {
                high = mid as isize - 1;
            } else if time_100ns >= segment.end_100ns {
                low = mid as isize + 1;
            } else {
                return Some(segment);
            }
        }
        None
    }
}

/// What a live session gained since the review screen last looked (task162).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistExtension {
    pub segments: Vec<TimelineSegment>,
    pub live_edge_100ns: i64,
}

/// The difference to push into a playing engine while its session is still
/// recording. `None` means nothing moved, which is the common case: the UI
/// drains at 100ms and segments finalize about every two seconds.
///
/// Reports segments past the current tail index and any advance of the live
/// edge. Head pruning stays local to the display so the engine can keep its
/// append-only playlist.
pub fn playlist_extension(
    current: &TimelineSnapshot,
    latest: &TimelineSnapshot,
) -> Option<PlaylistExtension> {
    if current.session_id != latest.session_id {
        return None;
    }
    let tail = current.segments.last().map(|segment| segment.index);
    let segments: Vec<TimelineSegment> = latest
        .segments
        .iter()
        .filter(|segment| tail.is_none_or(|tail| segment.index > tail))
        .cloned()
        .collect();
    if segments.is_empty() && latest.live_edge_100ns <= current.live_edge_100ns {
        return None;
    }
    Some(PlaylistExtension {
        segments,
        live_edge_100ns: latest.live_edge_100ns,
    })
}

impl From<&SegmentRecord> for TimelineSegment {
    fn from(segment: &SegmentRecord) -> Self {
        Self {
            index: segment.index,
            start_100ns: segment.start_100ns,
            end_100ns: segment.end_100ns,
            audio_offsets_100ns: segment.audio_offsets_100ns.clone(),
        }
    }
}

/// An in-process cursor for one copy of a session in the capture catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimelineVersion {
    generation: u64,
    revision: u64,
    markers_revision: u64,
}

impl TimelineVersion {
    pub(crate) fn new() -> Self {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);
        Self {
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            revision: 0,
            markers_revision: 0,
        }
    }

    pub(crate) fn changed(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn markers_changed(&mut self) {
        self.changed();
        self.markers_revision = self.revision;
    }
}

/// Data copied under the capture catalog lock. The UI applies it after releasing the lock.
pub struct TimelineUpdate {
    version: TimelineVersion,
    change: TimelineChange,
}

enum TimelineChange {
    Resync(SessionManifest),
    Splice {
        tail: TimelineSnapshot,
        markers: Option<Vec<MarkerRecord>>,
        drop_segments: usize,
        drop_gaps: usize,
    },
}

pub struct AppliedTimelineUpdate {
    pub version: TimelineVersion,
    pub markers: Option<Vec<MarkerRecord>>,
    pub extension: Option<PlaylistExtension>,
    pub segments_changed: bool,
}

impl TimelineUpdate {
    pub(crate) fn read(
        ring: &RingBuffer,
        current: &TimelineSnapshot,
        since: TimelineVersion,
    ) -> Option<Self> {
        let version = ring.timeline_version();
        if version == since {
            return None;
        }
        let manifest = ring.manifest();
        let change = (since.generation == version.generation && ring.timeline_index_ordered())
            .then(|| Self::read_splice(manifest, current, since, version))
            .flatten()
            .unwrap_or_else(|| TimelineChange::Resync(manifest.clone()));
        Some(Self { version, change })
    }

    fn read_splice(
        manifest: &SessionManifest,
        current: &TimelineSnapshot,
        since: TimelineVersion,
        version: TimelineVersion,
    ) -> Option<TimelineChange> {
        let (drop_segments, drop_gaps, append_from, gaps_from) =
            if let Some(previous_tail) = current.segments.last() {
                let first = manifest.segments.first()?;
                let append_from = manifest
                    .segments
                    .partition_point(|row| row.index <= previous_tail.index);
                // A catalog swap, reorder or prune around a lease invalidates the
                // generation. Also require the old tail and all its retained rows.
                let retained_tail = manifest.segments.get(append_from.checked_sub(1)?)?;
                if retained_tail.index != previous_tail.index {
                    return None;
                }
                let drop_segments = current
                    .segments
                    .partition_point(|row| row.index < first.index);
                if current.segments.len() - drop_segments != append_from {
                    return None;
                }
                let drop_gaps = current
                    .gaps
                    .partition_point(|gap| gap.end_100ns <= first.start_100ns);
                let gaps_from = manifest
                    .gaps
                    .partition_point(|gap| gap.end_100ns <= previous_tail.start_100ns);
                (drop_segments, drop_gaps, append_from, gaps_from)
            } else {
                (0, 0, 0, 0)
            };
        let tail = &manifest.segments[append_from..];
        let snapshot = TimelineSnapshot::from_parts(
            manifest,
            tail.iter().map(TimelineSegment::from).collect(),
            manifest.gaps[gaps_from..].to_vec(),
            manifest
                .segments
                .last()
                .map_or(0, |segment| segment.end_100ns),
        );
        let markers = (!tail.is_empty() || since.markers_revision != version.markers_revision)
            .then(|| manifest.markers.clone());
        Some(TimelineChange::Splice {
            tail: snapshot,
            markers,
            drop_segments,
            drop_gaps,
        })
    }

    pub fn apply(self, current: &mut TimelineSnapshot) -> AppliedTimelineUpdate {
        let (snapshot, markers, extension, segments_changed) = match self.change {
            TimelineChange::Resync(mut manifest) => {
                let snapshot = TimelineSnapshot::take_from_manifest(&mut manifest);
                let extension = playlist_extension(current, &snapshot);
                (snapshot, Some(manifest.markers), extension, true)
            }
            TimelineChange::Splice {
                mut tail,
                markers,
                drop_segments,
                drop_gaps,
            } => {
                let extension = (!tail.segments.is_empty()).then(|| PlaylistExtension {
                    segments: tail.segments.clone(),
                    live_edge_100ns: tail.live_edge_100ns,
                });
                let segments_changed = extension.is_some() || drop_segments != 0;
                if drop_segments != 0 {
                    current.segments.drain(..drop_segments);
                }
                current.segments.append(&mut tail.segments);
                if drop_gaps != 0 {
                    current.gaps.drain(..drop_gaps);
                }
                current.gaps.append(&mut tail.gaps);
                std::mem::swap(&mut current.segments, &mut tail.segments);
                std::mem::swap(&mut current.gaps, &mut tail.gaps);
                (tail, markers, extension, segments_changed)
            }
        };
        *current = snapshot;
        AppliedTimelineUpdate {
            version: self.version,
            markers,
            extension,
            segments_changed,
        }
    }

    #[cfg(test)]
    pub(crate) fn copied_segments(&self) -> (bool, usize) {
        match &self.change {
            TimelineChange::Resync(manifest) => (true, manifest.segments.len()),
            TimelineChange::Splice { tail, .. } => (false, tail.segments.len()),
        }
    }
}
