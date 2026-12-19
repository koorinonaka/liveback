use super::*;
use crate::encoder::mp4_boxes::test_builders::{make_box, make_tfhd_minimal, make_trak};
use crate::ring_buffer::container::fragments::CUT_SLACK_100NS;

fn fragmented_body(count: u32) -> (Vec<u8>, Vec<u8>) {
    if count == 0 {
        let plain = b"unfragmented fixture".to_vec();
        return (plain.clone(), plain);
    }
    let head = make_box(b"moov", &make_trak(1, 100, false));
    let mut whole = head.clone();
    let mut tail = head;
    for i in 0..count {
        let mut time = [0u8; 8];
        time[4..].copy_from_slice(&i.to_be_bytes());
        let traf = [
            make_tfhd_minimal(1),
            make_box(b"tfdt", &time),
            make_box(b"trun", &[0, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0]),
        ]
        .concat();
        let fragment = [
            make_box(b"moof", &make_box(b"traf", &traf)),
            make_box(b"mdat", &i.to_be_bytes()),
        ]
        .concat();
        whole.extend_from_slice(&fragment);
        if i == count - 1 {
            tail.extend_from_slice(&fragment);
        }
    }
    (whole, tail)
}

#[test]
fn disk_review_whole_and_seek_preserve_bytes_time_and_crc_errors() {
    for count in [0, 3, 256] {
        let root = TmpDir::new("livia-review-fragments");
        let (whole, cut) = fragmented_body(count);
        let ring = ring_with_segment(&root, "session", 7, &whole);
        let controller = CaptureController::new();
        controller.insert_session("session".into(), ring);
        let lease = controller
            .acquire_review_lease(Some("session".into()), vec![7])
            .unwrap();
        let cut_time = i64::from(count.saturating_sub(1)) * 100_000 + CUT_SLACK_100NS;
        let expected_time = if count == 0 { 0 } else { cut_time };
        assert_eq!(controller.read_review_segment(&lease, 7).unwrap(), whole);
        assert_eq!(
            controller
                .read_review_segment_from(&lease, 7, cut_time)
                .unwrap(),
            (cut.clone(), expected_time)
        );
        let path = root.join("session.lvb");
        let mut file = std::fs::read(&path).unwrap();
        let offset = file.windows(whole.len()).position(|w| w == whole).unwrap();
        file[offset + whole.len() - 1] ^= 1;
        std::fs::write(path, file).unwrap();
        for from in [None, Some(cut_time)] {
            assert_eq!(
                controller
                    .read_review_segment_input(&lease, 7, from)
                    .err()
                    .as_deref(),
                Some("segment read failed")
            );
            assert_eq!(
                controller
                    .read_review_segment_input(&lease, 8, from)
                    .err()
                    .as_deref(),
                Some("segment access denied")
            );
        }
    }
}
