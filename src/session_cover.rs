//! Which of a session's thumbnails stands for it: in the history, and in
//! Explorer (`crates/livia-thumb` includes this file, so the two agree).

/// How much of a picture has to be dark for it to count as black. Measured over
/// 56 recordings: black openings, some with a thin bright window edge, came out
/// at 91 and up, and pictures with something in them at 83 and down.
const BLACK_PERCENT: u32 = 90;

/// The places worth trying among `count` thumbnails, best first: the first,
/// then the middle, then the quarters, then the last -- which is where a
/// recording that has only just left its black opening has its picture.
pub(crate) fn positions(count: usize) -> Vec<usize> {
    let mut positions = Vec::new();
    for position in [
        0,
        count / 2,
        count / 4,
        count * 3 / 4,
        count.saturating_sub(1),
    ] {
        if position < count && !positions.contains(&position) {
            positions.push(position);
        }
    }
    positions
}

/// The first picture that is not black, since many recordings open on a black
/// screen. The least dark one when every one is black, `None` when none
/// decodes. Comes with the tag its JPEG came with, and with whether it is
/// black. Takes no more from `jpegs` than it needs.
pub(crate) fn pick<T>(
    jpegs: impl Iterator<Item = (T, Vec<u8>)>,
) -> Option<(T, image::RgbaImage, bool)> {
    let mut least_dark: Option<(u32, T, image::RgbaImage)> = None;
    for (tag, jpeg) in jpegs {
        let Ok(picture) = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
        else {
            continue;
        };
        let picture = picture.to_rgba8();
        let dark = dark_percent(&picture);
        if dark < BLACK_PERCENT {
            return Some((tag, picture, false));
        }
        if least_dark.as_ref().is_none_or(|(kept, ..)| dark < *kept) {
            least_dark = Some((dark, tag, picture));
        }
    }
    least_dark.map(|(_, tag, picture)| (tag, picture, true))
}

/// The share of near-black pixels, in percent.
fn dark_percent(picture: &image::RgbaImage) -> u32 {
    let dark = picture
        .pixels()
        .filter(|pixel| pixel.0[..3].iter().all(|channel| *channel <= 24))
        .count() as u64;
    let total = u64::from(picture.width()) * u64::from(picture.height());
    (dark * 100 / total.max(1)) as u32
}
