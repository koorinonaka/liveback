use std::time::Instant;

use super::*;
use crate::capture::tests::ring_with_segment;
use crate::test_support::TmpDir;

fn fixture(disk: &[u8]) -> (TmpDir, CaptureController, ControllerSource, String) {
    let root = TmpDir::new("livia-review-input");
    let controller = CaptureController::new();
    controller.insert_session(
        "session".into(),
        ring_with_segment(&root, "session", 7, disk),
    );
    let source = ControllerSource::new(controller.clone());
    let lease = source.acquire_lease("session", vec![7]).unwrap();
    (root, controller, source, lease)
}

fn read_stream(stream: &IMFByteStream) -> Vec<u8> {
    unsafe {
        let mut bytes = vec![0; stream.GetLength().unwrap() as usize];
        let mut read = 0;
        stream.Read(&mut bytes, &mut read).unwrap();
        assert_eq!(read as usize, bytes.len());
        bytes
    }
}

#[test]
fn review_playback_streams_preserve_repair_fallback_and_lease_checks() {
    const GRID: usize = 64 * 1024;
    const MOOF_START: usize = GRID - 8;
    let _runtime = crate::encoder::mf_test_runtime();
    let (_root, controller, source, lease) = fixture(b"from-disk");
    let mut cached = vec![0; MOOF_START];
    cached[..4].copy_from_slice(&(MOOF_START as u32).to_be_bytes());
    cached[4..8].copy_from_slice(b"free");
    cached.extend_from_slice(b"\0\0\0\x10moof\0\0\0\x08free");
    controller.cache_review_segment_for_test("session", 7, cached.clone());
    controller.cache_review_segment_for_test("session", 8, vec![1]);

    let normal = source.byte_stream(&lease, 7, 0).unwrap();
    let (seek, from) = source.byte_stream_from(&lease, 7, 0, 10_000_000).unwrap();
    assert_eq!(from, 0);
    assert_eq!(
        source.byte_stream(&lease, 8, 1).unwrap_err(),
        "segment access denied"
    );
    assert_eq!(
        source
            .byte_stream_from(&lease, 8, 1, 10_000_000)
            .unwrap_err(),
        "segment access denied"
    );

    // Push three newer segments through the cache to evict index 7.
    for index in 9..12 {
        controller.cache_review_segment_for_test("session", index, vec![1]);
    }
    assert_eq!(
        read_stream(&source.byte_stream(&lease, 7, 0).unwrap()),
        b"from-disk"
    );
    let (disk_seek, from) = source.byte_stream_from(&lease, 7, 0, 10_000_000).unwrap();
    assert_eq!(from, 0);
    assert_eq!(read_stream(&disk_seek), b"from-disk");

    controller.cache_review_segment_for_test("session", 7, cached.clone());
    source.release_lease(&lease);
    assert_eq!(
        source.byte_stream(&lease, 7, 0).unwrap_err(),
        "segment access denied"
    );
    assert_eq!(
        source
            .byte_stream_from(&lease, 7, 0, 10_000_000)
            .unwrap_err(),
        "segment access denied"
    );
    drop(source);
    drop(controller);

    cached.splice(MOOF_START..MOOF_START, *b"\0\0\0\x08free");
    assert_eq!(read_stream(&normal), cached);
    assert_eq!(read_stream(&seek), cached);
}

#[test]
fn review_source_reader_can_decode_after_the_cache_and_lease_are_gone() {
    use super::super::segment_reader::{open_segment_with, open_stream_as, VideoFormat};

    let path = crate::clips::tests::fixture("review-input");
    let bytes = std::fs::read(&path).unwrap();
    crate::clips::tests::cleanup(&path);
    let _runtime = crate::encoder::mf_test_runtime();
    let (_root, controller, source, lease) = fixture(b"from-disk");
    controller.cache_review_segment_for_test("session", 7, bytes);
    let mut normal = open_segment_with(0, None, || source.byte_stream(&lease, 7, 0)).unwrap();
    let (seek, from) = source.byte_stream_from(&lease, 7, 0, 100_000).unwrap();
    assert_eq!(from, 0);
    let mut seek = open_stream_as(seek, 0, VideoFormat::Nv12, None).unwrap();
    source.release_lease(&lease);
    drop(source);
    drop(controller);

    assert!(seek.seek_local(100_000));
    assert!(normal.next_video_sample().is_some());
    assert!(seek.next_video_sample().is_some());
}

#[test]
#[ignore = "task8160 timing: run in isolation"]
fn task8160_review_input_probe() {
    const WARMUP: usize = 10;
    const SAMPLES: usize = 101;
    let _runtime = crate::encoder::mf_test_runtime();
    for mib in [1, 4, 16] {
        let (_root, controller, source, lease) = fixture(b"from-disk");
        let size = mib * 1024 * 1024;
        let mut bytes = vec![0x5a; size];
        bytes[..4].copy_from_slice(&(size as u32).to_be_bytes());
        bytes[4..8].copy_from_slice(b"free");
        controller.cache_review_segment_for_test("session", 7, bytes);

        for seek in [false, true] {
            // Preserve the old entry points in this arm so both routes can run
            // against the same warm cache, allocator and MF startup.
            let before = || {
                let bytes = if seek {
                    controller
                        .read_review_segment_from(&lease, 7, 10_000_000)
                        .unwrap()
                        .0
                } else {
                    controller.read_review_segment(&lease, 7).unwrap()
                };
                memory_byte_stream(&bytes, 0).unwrap()
            };
            let after = || {
                if seek {
                    source.byte_stream_from(&lease, 7, 0, 10_000_000).unwrap().0
                } else {
                    source.byte_stream(&lease, 7, 0).unwrap()
                }
            };

            let measure = |open: &dyn Fn() -> IMFByteStream| {
                let start = Instant::now();
                let stream = open();
                let elapsed = start.elapsed().as_secs_f64() * 1_000.0;
                assert_eq!(unsafe { stream.GetLength().unwrap() }, size as u64);
                elapsed
            };

            let mut old = Vec::with_capacity(SAMPLES);
            let mut new = Vec::with_capacity(SAMPLES);
            for trial in 0..(WARMUP + SAMPLES) {
                let (old_ms, new_ms) = if trial % 2 == 0 {
                    let old = measure(&before);
                    (old, measure(&after))
                } else {
                    let new = measure(&after);
                    (measure(&before), new)
                };
                if trial >= WARMUP {
                    old.push(old_ms);
                    new.push(new_ms);
                }
            }

            let stats = |samples: &mut [f64]| {
                samples.sort_by(f64::total_cmp);
                [samples[0], samples[50], samples[95], samples[100]]
            };
            println!(
                "{mib} MiB seek={seek}: min/p50/p95/max ms old={:.3?} new={:.3?}",
                stats(&mut old),
                stats(&mut new)
            );
        }
        source.release_lease(&lease);
    }
}
