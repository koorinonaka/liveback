//! Review-lease and thumbnail access tests.
use super::*;

#[test]
fn review_lease_authorizes_only_current_leased_segments() {
    let root = TmpDir::new("livia-review");
    let ring = ring_with_segment(&root, "session", 7, b"review-video");
    let controller = CaptureController::new();
    controller.insert_session("session".into(), ring);

    let lease = controller
        .acquire_review_lease(Some("session".into()), vec![7])
        .unwrap();
    assert_eq!(
        controller.read_review_segment(&lease, 7).unwrap(),
        b"review-video"
    );
    assert!(controller.read_review_segment(&lease, 8).is_err());
    assert!(controller.read_review_segment("../outside", 7).is_err());
    controller.release_review_lease(&lease);
    assert!(controller.read_review_segment(&lease, 7).is_err());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn overlapping_export_and_short_review_leases_pin_until_the_last_release() {
    let root = TmpDir::new("livia-review-overlapping");
    let path = root.join("session.lvb");
    ring_buffer::container::ContainerBuilder::new("session")
        .retention_minutes(1)
        .segment(7, 0, 10_000_000, b"shared")
        .segment(8, 10_000_000, 20_000_000, b"review only")
        .segment(9, 20_000_000, 30_000_000, b"export only")
        .segment(10, 900_000_000, 910_000_000, b"within retention")
        .checkpoint()
        .build(&path)
        .unwrap();

    let controller = CaptureController::new();
    controller.insert_session(
        "session".into(),
        ring_buffer::RingBuffer::open_container(path).unwrap(),
    );
    controller.insert_session(
        "other".into(),
        ring_with_segment(&root, "other", 7, b"other"),
    );

    assert!(controller
        .acquire_export_lease("session".into(), [7, 11].into_iter().collect())
        .is_err());
    assert!(!controller.lock_sessions().unwrap()["session"].has_leases());

    let short = controller
        .acquire_review_lease(Some("session".into()), vec![7, 7, 8, 8])
        .unwrap();
    let export = controller
        .acquire_export_lease("session".into(), [7, 7, 9].into_iter().collect())
        .unwrap();
    let other = controller
        .acquire_export_lease("other".into(), [7].into_iter().collect())
        .unwrap();

    assert_eq!(
        controller.read_review_segment(&export, 7).unwrap(),
        b"shared"
    );
    assert_eq!(
        controller.read_review_segment(&export, 9).unwrap(),
        b"export only"
    );
    assert_eq!(controller.read_review_segment(&other, 7).unwrap(), b"other");
    assert!(controller.read_review_segment(&other, 9).is_err());
    assert!(controller.read_review_segment(&export, 8).is_err());

    let prune = || {
        let mut sessions = controller.lock_sessions().unwrap();
        let ring = sessions.get_mut("session").unwrap();
        ring.prune().unwrap();
        ring.manifest()
            .segments
            .iter()
            .map(|s| s.index)
            .collect::<Vec<_>>()
    };

    assert_eq!(prune(), [7, 8, 9, 10]);
    controller.release_review_lease(&short);
    controller.release_review_lease(&short);
    assert!(controller.read_review_segment(&short, 7).is_err());
    assert_eq!(prune(), [7, 9, 10]);

    controller.release_review_lease(&export);
    assert!(controller.read_review_segment(&export, 7).is_err());
    assert_eq!(prune(), [10]);
    controller.release_review_lease(&other);
}

/// t261012-5b97: a recording's newest segments are served from memory, behind
/// the same lease check as a disk read. The two hold different bytes here so
/// the answer says which one served it.
#[test]
fn a_review_read_takes_the_newest_segments_from_memory_but_only_under_the_lease() {
    let root = TmpDir::new("livia-review-recent");
    let ring = ring_with_segment(&root, "session", 7, b"from-disk");
    let controller = CaptureController::new();
    controller.insert_session("session".into(), ring);
    let lease = controller
        .acquire_review_lease(Some("session".into()), vec![7])
        .unwrap();
    // The control: nothing in memory yet, so the disk answers.
    assert_eq!(
        controller.read_review_segment(&lease, 7).unwrap(),
        b"from-disk"
    );

    let recent = &controller.inner.recent_segments;
    let cached = Arc::new(b"from-memory".to_vec());
    recent.put("session", 7, cached.clone());
    recent.put("session", 8, Arc::new(b"not leased".to_vec()));
    let (normal, from) = controller
        .read_review_segment_input(&lease, 7, None)
        .unwrap();
    assert_eq!(from, 0);
    let (seek, from) = controller
        .read_review_segment_input(&lease, 7, Some(10_000_000))
        .unwrap();
    assert_eq!(from, 0);
    let cached_ptr = cached.as_ptr();
    assert_eq!(normal.as_ref().as_ptr(), cached_ptr);
    assert_eq!(seek.as_ref().as_ptr(), cached_ptr);
    let owned = controller.read_review_segment(&lease, 7).unwrap();
    assert_ne!(owned.as_ptr(), cached_ptr);
    assert_eq!(owned, b"from-memory");
    assert_eq!(
        controller
            .read_review_segment_from(&lease, 7, 10_000_000)
            .unwrap(),
        (b"from-memory".to_vec(), 0),
        "a seek's read gets the whole segment, from its start"
    );
    assert!(controller.read_review_segment(&lease, 8).is_err());
    assert!(controller.read_review_segment_from(&lease, 8, 0).is_err());

    recent.forget("session");
    drop(cached);
    assert_eq!(normal.as_ref(), b"from-memory");
    assert_eq!(seek.as_ref(), b"from-memory");
    assert_eq!(
        controller.read_review_segment(&lease, 7).unwrap(),
        b"from-disk"
    );
    controller.release_review_lease(&lease);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn read_review_segment_releases_sessions_lock_before_the_disk_read() {
    let root = TmpDir::new("livia-review-io");
    // Large enough that a synchronous read takes measurable time even on fast
    // storage, so a regression that holds `sessions` across the read is observable
    // rather than racing past unnoticed. Just under a container record's
    // 256 MiB cap.
    let payload = vec![0u8; 200 * 1024 * 1024];
    let ring = ring_with_segment(&root, "session", 0, &payload);
    let controller = CaptureController::new();
    controller.insert_session("session".into(), ring);
    let lease = controller
        .acquire_review_lease(Some("session".into()), vec![0])
        .unwrap();

    let reader = {
        let controller = controller.clone();
        let lease = lease.clone();
        std::thread::spawn(move || controller.read_review_segment(&lease, 0))
    };

    // Give the reader thread a moment to enter read_review_segment and start the
    // disk read, then confirm `sessions` is acquirable well before the read
    // finishes. If the lock were held across `fs::read` (the bug this guards
    // against), this try_lock would only succeed once `reader` has completed.
    std::thread::sleep(Duration::from_millis(5));
    let acquired_while_reading = controller.inner.sessions.try_lock().is_ok();
    let result = reader.join().unwrap();

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(result.unwrap().len(), payload.len());
    assert!(
        acquired_while_reading,
        "sessions lock must be released before the segment disk read runs"
    );
    controller.release_review_lease(&lease);
    let _ = std::fs::remove_dir_all(root);
}

/// Task069: a session absent from `self.sessions` (unclosed, or
/// crash-recovered — never inserted into the catalog) must still be able
/// to serve a thumbnail by opening its container straight off disk.
#[test]
fn read_review_thumbnail_falls_back_to_disk_for_a_catalog_unregistered_session() {
    let root = TmpDir::new("livia-review-thumbnail-fallback");
    std::fs::create_dir_all(&root).unwrap();
    ring_buffer::container::ContainerBuilder::new("crash-session")
        .segment(0, 0, 20_000_000, b"payload")
        .thumbnail(0, b"jpg-bytes")
        .checkpoint()
        .build(&root.join("crash-session.lvb"))
        .unwrap();

    // Deliberately never inserted into `controller.inner.sessions`, matching an
    // unclosed or crash-recovered session that `load_closed_sessions`/
    // `recover_session` never add to the in-memory catalog.
    let controller = CaptureController::new();
    let result = controller.read_review_thumbnail_at(&root, "crash-session", 0);

    assert_eq!(result, Ok(b"jpg-bytes".to_vec()));
    // The control: an id in neither the catalog nor the disk is refused.
    assert!(controller
        .read_review_thumbnail_at(&root, "no-such-session", 0)
        .is_err());
    let _ = std::fs::remove_dir_all(&root);
}

/// A recording that opens on a black screen is shown by a later picture, black
/// with a thin bright edge counts as black, and one that is black throughout
/// still has a face.
#[test]
fn a_session_cover_skips_a_black_opening() {
    let jpeg = |edge_rows: u32, level: u8| {
        let picture = image::RgbImage::from_fn(160, 96, |_, y| {
            image::Rgb([if y < edge_rows { 255 } else { level }; 3])
        });
        let mut bytes = std::io::Cursor::new(Vec::new());
        picture
            .write_to(&mut bytes, image::ImageFormat::Jpeg)
            .unwrap();
        bytes.into_inner()
    };
    let black = jpeg(0, 0);
    let edged = jpeg(8, 0);
    let grey = jpeg(0, 120);
    let white = jpeg(0, 250);

    let root = TmpDir::new("livia-session-cover");
    std::fs::create_dir_all(&root).unwrap();
    let controller = CaptureController::new();
    // Probed in the order first, middle, quarter, three quarters, last.
    for (name, pictures, segment, level) in [
        ("bright-first", vec![&grey, &white, &white, &white], 3, 120),
        ("black-first", vec![&black, &white, &grey, &white], 5, 120),
        ("edged-first", vec![&edged, &black, &grey, &white], 5, 120),
        ("black-middle", vec![&black, &grey, &black, &white], 4, 120),
        (
            "just-out-of-black",
            vec![&black, &black, &black, &black, &grey],
            7,
            120,
        ),
        ("all-black", vec![&black, &black, &black, &black], 3, 0),
    ] {
        let mut builder = ring_buffer::container::ContainerBuilder::new(name);
        // Starts past 0, as a pruned session does.
        for (index, picture) in (3u64..).zip(pictures) {
            let start = index as i64 * 20_000_000;
            builder = builder
                .segment(index, start, start + 20_000_000, b"payload")
                .thumbnail(index, picture);
        }
        builder
            .checkpoint()
            .build(&root.join(format!("{name}.lvb")))
            .unwrap();
        let (index, cover, black) = controller.read_session_cover_at(&root, name).unwrap();
        let got = cover.get_pixel(80, 60).0[0];
        assert!(got.abs_diff(level) <= 3, "{name}: {got}, wanted {level}");
        assert_eq!((index, black), (segment, name == "all-black"), "{name}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn read_review_thumbnail_rejects_traversal_session_ids_without_touching_outside_root() {
    let base = TmpDir::new("livia-review-thumbnail-id-traversal");
    let root = base.join("buffer");
    std::fs::create_dir_all(&root).unwrap();
    let sentinel = base.join("outside.jpg");
    std::fs::write(&sentinel, b"sentinel-data").unwrap();

    let controller = CaptureController::new();
    for id in ["../outside", "..\\outside", "C:\\outside"] {
        let result = controller.read_review_thumbnail_at(&root, id, 0);
        assert!(result.is_err(), "session id {id:?} must be rejected");
    }

    assert!(sentinel.exists());
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"sentinel-data");
    let _ = std::fs::remove_dir_all(&base);
}

mod fragments;
