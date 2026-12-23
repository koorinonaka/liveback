//! Review-lease side of `CaptureController`: leasing segments for the review
//! UI, serving their bytes, and serving thumbnail sidecars. Split out of
//! `capture.rs`, which keeps the record/stop lifecycle.

use std::{
    collections::HashSet,
    sync::{atomic::Ordering, Arc},
};

use crate::ring_buffer;

use super::CaptureController;

pub(super) struct SessionLease {
    session_id: String,
    indexes: LeaseIndexes,
}

enum LeaseIndexes {
    Linear(Vec<u64>),
    Indexed(HashSet<u64>),
}

impl LeaseIndexes {
    fn contains(&self, index: u64) -> bool {
        match self {
            Self::Linear(indexes) => indexes.contains(&index),
            Self::Indexed(indexes) => indexes.contains(&index),
        }
    }

    fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        let (linear, indexed) = match self {
            Self::Linear(indexes) => (indexes.as_slice(), None),
            Self::Indexed(indexes) => (&[][..], Some(indexes)),
        };
        linear.iter().chain(indexed.into_iter().flatten()).copied()
    }
}

pub(crate) enum ReviewSegmentBytes {
    Recent(Arc<Vec<u8>>),
    Disk(Vec<u8>),
}

impl AsRef<[u8]> for ReviewSegmentBytes {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Recent(bytes) => bytes,
            Self::Disk(bytes) => bytes,
        }
    }
}

impl ReviewSegmentBytes {
    fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Recent(bytes) => bytes.as_ref().clone(),
            Self::Disk(bytes) => bytes,
        }
    }
}

impl CaptureController {
    // review lease契約: lease は特定 session の特定 index 集合にのみ紐づく(session 全体への
    // アクセス権ではない)。`read_review_segment` は lease に含まれる index 以外を 403 で拒否する。
    // session catalog(`sessions`)に存在しない session の lease は取得できない。
    pub fn acquire_review_lease(
        &self,
        session_id: Option<String>,
        indexes: Vec<u64>,
    ) -> Result<String, String> {
        self.acquire_lease(session_id, LeaseIndexes::Linear(indexes))
    }

    pub(crate) fn acquire_export_lease(
        &self,
        session_id: String,
        indexes: HashSet<u64>,
    ) -> Result<String, String> {
        self.acquire_lease(Some(session_id), LeaseIndexes::Indexed(indexes))
    }

    fn acquire_lease(
        &self,
        session_id: Option<String>,
        indexes: LeaseIndexes,
    ) -> Result<String, String> {
        if indexes.iter().next().is_none() {
            return Err("select a segment first".into());
        }
        // Resolved *before* `sessions` is taken (task1990): the fallback reaches
        // for `active`, and `start` holds `active` while it takes `sessions`, so
        // pairing them the other way round here would be a deadlock. It used to
        // be safe only because the running session's id lived in a mutex of its
        // own.
        let resolved = match session_id {
            Some(session_id) => session_id,
            None => self
                .inner
                .last_timeline
                .lock()
                .ok()
                .and_then(|timeline| timeline.as_ref()?.lock().ok().map(|m| m.session_id.clone()))
                .or_else(|| self.last_started_session())
                .ok_or_else(|| "there is no session".to_owned())?,
        };
        let (lease, session_id) = {
            // The wait for the mutex, scoped apart from everything it guards:
            // the index writer holds it across its container I/O, so a review
            // read can be slow without touching a disk itself (task3460).
            let mut sessions = {
                crate::insight_scope!("review_sessions_lock");
                self.lock_sessions()?
            };
            let ring = sessions
                .get_mut(&resolved)
                .ok_or_else(|| "no such session".to_owned())?;
            if indexes.iter().any(|index| !ring.contains(index)) {
                return Err("the selected segment is not in that session".into());
            }
            for index in indexes.iter() {
                ring.lease(index);
            }
            let lease = format!(
                "{}-{}",
                ring.manifest().session_id,
                self.inner.next_review_lease.fetch_add(1, Ordering::Relaxed)
            );
            (lease, resolved)
        };
        let active_count = {
            let mut leases = self.lock_review_leases()?;
            leases.insert(
                lease.clone(),
                SessionLease {
                    session_id,
                    indexes,
                },
            );
            leases.len()
        };
        tracing::info!(
            event = "review_lease_acquired",
            active_count,
            "review lease acquired"
        );
        Ok(lease)
    }

    pub fn release_review_lease(&self, lease: &str) {
        let Ok(mut leases) = self.inner.review_leases.lock() else {
            return;
        };
        let Some(record) = leases.remove(lease) else {
            return;
        };
        let active_count = leases.len();
        drop(leases);
        if let Ok(mut sessions) = self.inner.sessions.lock() {
            if let Some(ring) = sessions.get_mut(&record.session_id) {
                for index in record.indexes.iter() {
                    ring.release(index);
                }
            }
        }
        tracing::info!(
            event = "review_lease_released",
            active_count,
            "review lease released"
        );
    }

    pub fn read_review_segment(&self, lease: &str, index: u64) -> Result<Vec<u8>, String> {
        self.read_review_segment_input(lease, index, None)
            .map(|(bytes, _)| bytes.into_vec())
    }

    /// [`Self::read_review_segment`] for a reader that starts at segment-local
    /// `from_100ns` (t261017-3f94): the bytes from that time's GOP on when the
    /// segment has a fragment table, and the earliest local time they serve
    /// (0 for a whole read). A seek's read; the read-ahead stays whole.
    pub fn read_review_segment_from(
        &self,
        lease: &str,
        index: u64,
        from_100ns: i64,
    ) -> Result<(Vec<u8>, i64), String> {
        self.read_review_segment_input(lease, index, Some(from_100ns))
            .map(|(bytes, from)| (bytes.into_vec(), from))
    }

    /// The playback input keeps a cache hit alive until the MF stream copies it.
    pub(crate) fn read_review_segment_input(
        &self,
        lease: &str,
        index: u64,
        from_100ns: Option<i64>,
    ) -> Result<(ReviewSegmentBytes, i64), String> {
        let session_id = self.review_segment_session(lease, index)?;
        // Check the lease even for a cache hit. A cached seek can use the whole
        // segment from time zero without cutting it (t261012-5b97).
        if let Some(bytes) = self.inner.recent_segments.get(&session_id, index) {
            return Ok((ReviewSegmentBytes::Recent(bytes), 0));
        }
        let (target, fragments) =
            self.review_segment_target(&session_id, index, from_100ns.is_some())?;
        let result = match from_100ns {
            Some(from) => ring_buffer::read_target_from(&target, fragments.as_ref(), from),
            None => ring_buffer::read_target(&target, false).map(|bytes| (bytes, 0)),
        };
        result
            .map(|(bytes, from)| (ReviewSegmentBytes::Disk(bytes), from))
            .map_err(|_| "segment read failed".to_owned())
    }

    /// The lease check: the session `lease` holds `index` of, or a refusal.
    fn review_segment_session(&self, lease: &str, index: u64) -> Result<String, String> {
        self.lock_review_leases()?
            .get(lease)
            .filter(|record| record.indexes.contains(index))
            .map(|record| record.session_id.clone())
            .ok_or_else(|| "segment access denied".to_owned())
    }

    /// The target, resolved under `sessions` and returned for a read after it.
    fn review_segment_target(
        &self,
        session_id: &str,
        index: u64,
        seek: bool,
    ) -> Result<
        (
            ring_buffer::ReadTarget,
            Option<ring_buffer::container::FragmentTable>,
        ),
        String,
    > {
        let target = {
            let sessions = {
                crate::insight_scope!("review_sessions_lock");
                self.lock_sessions()?
            };
            let session = sessions
                .get(session_id)
                .ok_or_else(|| "no such session".to_owned())?;
            (
                session
                    .segment_target(index)
                    .ok_or_else(|| "segment not found".to_owned())?,
                if seek {
                    session.segment_fragments(index)
                } else {
                    None
                },
            )
        };
        // `sessions`/`review_leases` are released above: disk I/O must never run while
        // holding a lock that other review-lease/segment operations also need, or one
        // slow read serializes every concurrent segment fetch behind it. The
        // target resolved inside the lock is a description, not the bytes.
        Ok(target)
    }

    /// Serves a segment's thumbnail sidecar. Unlike `read_review_segment`,
    /// this deliberately does **not** require (or accept) a review lease:
    /// review leases pin their segments against prune (Task050 fought a
    /// prune-blocked-by-lease bug), and a thumbnail is displayed for the
    /// *whole* timeline while hovering — leasing every segment just to show
    /// its thumbnail would defeat prune almost entirely. Authorization for a
    /// catalog-registered session is instead just "this session exists in the
    /// in-memory catalog" (i.e. is loaded/active), the same bar
    /// `session_manifest`/`get_timeline` use.
    ///
    /// Task069: a session absent from the catalog (unclosed, or crash-
    /// recovered — `load_closed_sessions` skips open containers and
    /// `recover_session` never inserts into `self.inner.sessions`, same precedent
    /// as `discard_session_from_disk`) falls back to opening its container
    /// straight off disk so its row in the session list can still show a
    /// thumbnail.
    pub fn read_review_thumbnail(&self, session_id: &str, index: u64) -> Result<Vec<u8>, String> {
        self.read_review_thumbnail_at(&Self::buffer_root(), session_id, index)
    }

    /// The session's sound levels from `from_100ns` on, for the timeline's
    /// waveform (t261222-a8f9). Empty when it has none. They lie beside the
    /// container, which a changed buffer folder does not move.
    pub fn read_review_peaks(&self, session_id: &str, from_100ns: i64) -> Vec<(i64, u8)> {
        self.with_review_ring(&Self::buffer_root(), session_id, |ring| {
            ring.container_path().to_owned()
        })
        .ok()
        .and_then(|container| {
            ring_buffer::peaks::read_peaks(container.parent()?, session_id, from_100ns..i64::MAX)
        })
        .unwrap_or_default()
    }

    // `disk_root` is a parameter (rather than always `Self::buffer_root()`) purely so
    // unit tests can exercise the disk-fallback branch without writing into the real
    // %LOCALAPPDATA%\Liveback\buffer -- same rationale as `discard_session_from_disk`'s
    // `root: &Path` parameter.
    pub(super) fn read_review_thumbnail_at(
        &self,
        disk_root: &std::path::Path,
        session_id: &str,
        index: u64,
    ) -> Result<Vec<u8>, String> {
        let target = self
            .with_review_ring(disk_root, session_id, |ring| ring.thumbnail_target(index))?
            .ok_or_else(|| "segment has no thumbnail".to_owned())?;
        // The index lookup, not a path, says whether the record is there
        // (task440).
        ring_buffer::read_target(&target, true).map_err(|_| "thumbnail read failed".to_owned())
    }

    /// The decoded picture that stands for a session in the history, chosen by
    /// `session_cover`, with its segment before it and whether it is black after.
    pub fn read_session_cover(
        &self,
        session_id: &str,
    ) -> Result<(u64, image::RgbaImage, bool), String> {
        self.read_session_cover_at(&Self::buffer_root(), session_id)
    }

    pub(super) fn read_session_cover_at(
        &self,
        disk_root: &std::path::Path,
        session_id: &str,
    ) -> Result<(u64, image::RgbaImage, bool), String> {
        let targets = self.with_review_ring(disk_root, session_id, |ring| ring.cover_targets())?;
        let jpegs = targets.iter().filter_map(|target| {
            Some((target.index, ring_buffer::read_target(target, true).ok()?))
        });
        crate::session_cover::pick(jpegs)
            .ok_or_else(|| "session has no readable thumbnail".to_owned())
    }

    /// Runs `read` on a session's ring, from the catalog or straight off disk.
    fn with_review_ring<T>(
        &self,
        disk_root: &std::path::Path,
        session_id: &str,
        read: impl Fn(&ring_buffer::RingBuffer) -> T,
    ) -> Result<T, String> {
        if session_id.contains(['/', '\\']) || session_id.contains("..") {
            return Err("invalid session id".into());
        }
        let from_catalog = self.lock_sessions()?.get(session_id).map(&read);
        match from_catalog {
            Some(value) => Ok(value),
            None => {
                // A session absent from the catalog is read straight off disk.
                // It resolves the same way the catalog one would, so a `.lvb`
                // row can show its thumbnail without being loaded first
                // (task069's contract).
                let container = disk_root
                    .join(session_id)
                    .with_extension(ring_buffer::CONTAINER_EXTENSION);
                let ring = ring_buffer::RingBuffer::open_container(container)
                    .map_err(|_| "no such session".to_owned())?;
                Ok(read(&ring))
            }
        }
    }
}
