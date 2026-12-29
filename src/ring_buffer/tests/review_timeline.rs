use super::*;
use crate::timeline::{TimelineUpdate, TimelineVersion};
use crate::ui_state::timeline::{self, playlist_extension, PlaylistExtension, TimelineSnapshot};
use std::hint::black_box;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SEGMENTS: u64 = 14_400;
const SAMPLES: u32 = 64;

fn fixture() -> RingBuffer {
    let mut ring = ring_at(Path::new(""), "review", 480);
    for i in 0..SEGMENTS {
        ring.add(seg(i)).unwrap();
    }
    ring
}

fn baseline_refresh(
    ring: &Mutex<RingBuffer>,
    current: &mut TimelineSnapshot,
) -> (Option<PlaylistExtension>, Duration, usize) {
    let mut locked = Duration::ZERO;
    let extent = {
        let ring = ring.lock().unwrap();
        let start = Instant::now();
        let segments = &ring.manifest().segments;
        let extent = (
            segments.len(),
            segments.last().map(|segment| segment.end_100ns),
        );
        locked += start.elapsed();
        extent
    };
    let grew = extent.0 > current.segments.len()
        || extent.1.is_some_and(|end| end > current.live_edge_100ns);
    assert!(grew);
    let manifest = {
        let ring = ring.lock().unwrap();
        let start = Instant::now();
        let copy = ring.manifest().clone();
        locked += start.elapsed();
        copy
    };
    let latest = TimelineSnapshot::from_manifest(&manifest);
    let extension = playlist_extension(current, &latest);
    black_box(manifest.markers.clone());
    black_box(timeline::range_after_growth(
        &latest,
        0,
        None,
        timeline::min_frame_100ns(),
    ));
    *current = latest;
    (extension, locked, manifest.segments.len())
}

fn compare_with_manifest(
    ring: &RingBuffer,
    current: &mut TimelineSnapshot,
    version: TimelineVersion,
    expected_copies: (bool, usize),
) -> TimelineVersion {
    let expected = TimelineSnapshot::from_manifest(ring.manifest());
    let expected_extension = playlist_extension(current, &expected);
    let update = TimelineUpdate::read(ring, current, version).unwrap();
    assert_eq!(update.copied_segments(), expected_copies);
    let applied = update.apply(current);
    assert_eq!(*current, expected);
    assert_eq!(applied.extension, expected_extension);
    if let Some(markers) = applied.markers {
        assert_eq!(markers, ring.manifest().markers);
    }
    assert!(TimelineUpdate::read(ring, current, applied.version).is_none());
    applied.version
}

#[test]
fn moving_a_private_manifest_matches_the_borrowed_timeline() {
    let mut ring = ring_at(Path::new(""), "review", 5);
    ring.add(seg(0)).unwrap();
    ring.add(seg(2)).unwrap();
    let mut manifest = ring.manifest().clone();
    manifest.segments.reverse();
    manifest.segments[0].audio_offsets_100ns = vec![123, 456];
    manifest.markers.push(MarkerRecord::at(10));
    let expected = TimelineSnapshot::from_manifest(&manifest);
    assert_eq!(
        TimelineSnapshot::take_from_manifest(&mut manifest),
        expected
    );
    assert!(manifest.segments.is_empty());
    assert!(manifest.gaps.is_empty());
    assert_eq!(manifest.markers[0].time_100ns, 10);
    assert_eq!(manifest.session_id, expected.session_id);
}

#[test]
fn live_review_appends_after_empty_load_and_prunes_gaps_and_markers() {
    let mut ring = ring_at(Path::new(""), "review", 5);
    let mut current = TimelineSnapshot::from_manifest(ring.manifest());
    let mut version = ring.timeline_version();
    ring.add(seg(0)).unwrap();
    version = compare_with_manifest(&ring, &mut current, version, (false, 1));
    ring.add(seg(2)).unwrap();
    ring.add(seg(4)).unwrap();
    ring.merge_markers(vec![MarkerRecord::at(0), MarkerRecord::at(40_000_000)])
        .unwrap();
    version = compare_with_manifest(&ring, &mut current, version, (false, 2));
    assert_eq!(current.gaps.len(), 2);

    ring.add(seg(151)).unwrap();
    assert_eq!(ring.prune().unwrap(), Some(2));
    let update = TimelineUpdate::read(&ring, &current, version).unwrap();
    assert_eq!(update.copied_segments(), (false, 1));
    let applied = update.apply(&mut current);
    assert_eq!(applied.markers.unwrap(), ring.manifest().markers);
    assert_eq!(ring.manifest().markers.len(), 1);
    assert_eq!(current.gaps.len(), 2);
    assert_eq!(current, TimelineSnapshot::from_manifest(ring.manifest()));
    assert_eq!(applied.extension.unwrap().segments[0].index, 151);
}

#[test]
fn live_review_copies_metadata_without_recreating_segment_rows() {
    let mut ring = ring_at(Path::new(""), "review", 5);
    ring.add(seg(0)).unwrap();
    let mut current = TimelineSnapshot::from_manifest(ring.manifest());
    let mut version = ring.timeline_version();
    let rows = current.segments.as_ptr();
    ring.stage_audio_tracks(vec![container::AudioTrackInfo {
        executable_name: "application.exe".into(),
        microphone: None,
    }]);
    let update = TimelineUpdate::read(&ring, &current, version).unwrap();
    assert_eq!(update.copied_segments(), (false, 0));
    let applied = update.apply(&mut current);
    assert!(applied.markers.is_none());
    assert!(!applied.segments_changed);
    assert_eq!(current.audio_tracks, ["application.exe"]);
    version = applied.version;

    ring.merge_markers(vec![MarkerRecord::at(0)]).unwrap();
    version = compare_with_manifest(&ring, &mut current, version, (false, 0));
    ring.stage_marker_renamed(0, "label".into(), Some("note".into()))
        .unwrap();
    let applied = TimelineUpdate::read(&ring, &current, version)
        .unwrap()
        .apply(&mut current);
    assert_eq!(applied.markers.unwrap()[0].label, "label");
    ring.stage_marker_removed(0).unwrap();
    let applied = TimelineUpdate::read(&ring, &current, applied.version)
        .unwrap()
        .apply(&mut current);
    assert_eq!(applied.markers, Some(Vec::new()));
    assert_eq!(current.segments.as_ptr(), rows);
}

#[test]
fn live_review_resyncs_on_lease_holes_and_reordered_rows() {
    let mut ring = ring_at(Path::new(""), "review", 5);
    for i in 0..4 {
        ring.add(seg(i)).unwrap();
    }
    let mut current = TimelineSnapshot::from_manifest(ring.manifest());
    let mut version = ring.timeline_version();
    ring.lease(0);
    ring.add(seg(152)).unwrap();
    assert_eq!(ring.prune().unwrap(), Some(0));
    version = compare_with_manifest(&ring, &mut current, version, (true, 4));

    let mut replacement = seg(0);
    replacement.start_100ns = 50_000_000;
    replacement.end_100ns = 60_000_000;
    ring.add(replacement).unwrap();
    version = compare_with_manifest(&ring, &mut current, version, (true, 4));
    assert_eq!(current.segments[1].index, 0);

    assert!(TimelineUpdate::read(&ring, &current, version).is_none());
}

#[test]
fn live_review_resyncs_when_retention_ages_out_the_previous_tail() {
    let mut ring = ring_at(Path::new(""), "review", 5);
    ring.add(seg(0)).unwrap();
    let mut current = TimelineSnapshot::from_manifest(ring.manifest());
    let version = ring.timeline_version();

    ring.add(seg(400)).unwrap();
    assert_eq!(ring.prune().unwrap(), Some(400));
    let version = compare_with_manifest(&ring, &mut current, version, (true, 1));

    ring.add(seg(401)).unwrap();
    compare_with_manifest(&ring, &mut current, version, (false, 1));
}

#[test]
#[ignore = "synthetic timing comparison; run explicitly in release mode"]
fn profile_live_review_refresh() {
    for prune in [false, true] {
        let mut ring = fixture();
        let loaded = TimelineSnapshot::from_manifest(ring.manifest());
        let version = ring.timeline_version();
        // At exactly 480 min the first segment still survives (strict cutoff).
        // Move the last end far enough for one head segment to expire.
        let next = if prune { SEGMENTS + 1 } else { SEGMENTS };
        ring.add(seg(next)).unwrap();
        assert_eq!(ring.prune().unwrap(), prune.then_some(1));
        let shared = Mutex::new(ring);
        let mut baseline = (Duration::ZERO, Duration::ZERO, 0);
        let mut incremental = (Duration::ZERO, Duration::ZERO, 0);

        for _ in 0..SAMPLES {
            let (mut old, mut new) = (loaded.clone(), loaded.clone());
            let start = Instant::now();
            let (old_extension, old_locked, old_rows) = baseline_refresh(&shared, &mut old);
            baseline.0 += start.elapsed();
            baseline.1 += old_locked;
            baseline.2 += old_rows;

            let start = Instant::now();
            let (update, new_locked) = {
                let ring = shared.lock().unwrap();
                let locked_at = Instant::now();
                let update = TimelineUpdate::read(&ring, &new, version).unwrap();
                (update, locked_at.elapsed())
            };
            let (full, new_rows) = update.copied_segments();
            let applied = update.apply(&mut new);
            let new_range =
                timeline::range_after_growth(&new, 0, None, timeline::min_frame_100ns());
            black_box((&applied.markers, new_range));
            incremental.0 += start.elapsed();
            incremental.1 += new_locked;
            incremental.2 += new_rows;

            assert!(!full);
            assert_eq!(new, old);
            assert_eq!(applied.extension, old_extension);
            for quick in [0, 60, -1, timeline::QUICK_END_PINNED] {
                let selection = Some((loaded.start_100ns(), loaded.live_edge_100ns - 1));
                assert_eq!(
                    timeline::range_after_growth(
                        &new,
                        quick,
                        selection,
                        timeline::min_frame_100ns()
                    ),
                    timeline::range_after_growth(
                        &old,
                        quick,
                        selection,
                        timeline::min_frame_100ns()
                    ),
                );
            }
        }
        for (label, (total, locked, snapshot_rows)) in
            [("baseline", baseline), ("incremental", incremental)]
        {
            let snapshot_rows = snapshot_rows / SAMPLES as usize;
            let manifest_rows = if label == "baseline" {
                snapshot_rows
            } else {
                0
            };
            println!(
                "{label} prune={prune} n={SAMPLES} manifest_rows={manifest_rows} snapshot_rows={snapshot_rows} lock_ns={} ui_ns={}",
                (locked / SAMPLES).as_nanos(), (total / SAMPLES).as_nanos(),
            );
        }
    }
}
