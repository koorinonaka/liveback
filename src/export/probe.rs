mod file;

use super::failure;
use std::path::Path;

use windows::core::Interface;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSourceReader, MFAudioFormat_AAC, MFCreateMFByteStreamOnStream,
    MFCreateSourceReaderFromByteStream, MFVideoFormat_AV1, MFVideoFormat_H264,
    MF_BYTESTREAM_CONTENT_TYPE, MF_E_INVALIDSTREAMNUMBER, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_SUBTYPE, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
};

use windows::Win32::System::Com::IStream;

use crate::{encoder, encoder::VideoCodec, ring_buffer};

use super::ExportFailure;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VideoFingerprint {
    /// **Which codec this stream is, carried in the fingerprint itself**
    /// (task1770), and for H.264 the `profile_idc` its SPS declares.
    ///
    /// The two travel together on purpose. `part_writer`'s boundary re-encoder
    /// feeds this straight to `create_with_codec`, so an AV1 source cannot be
    /// handed to an H.264 encoder. A bare `profile: u32` could: Media
    /// Foundation reuses `MF_MT_MPEG2_PROFILE` across codec families -- the AV1
    /// MFT reports its own `seq_profile` (0/1/2) there -- so a number alone
    /// says nothing about whose profile it is, and the mismatch would be
    /// silent. That is the shape of the accident task1310 fixed.
    pub(super) codec: VideoCodec,
    pub(super) sequence_header: Vec<u8>,
    pub(super) level: u32,
    pub(super) frame_size: u64,
    pub(super) frame_rate: u8,
}

impl VideoFingerprint {
    /// Task080: whether two video streams are safe to splice/compare for export
    /// purposes, deliberately ignoring `frame_rate`. `frame_rate` is
    /// `classify_frame_rate`'s bucketed guess at the *nominal* encode rate,
    /// derived from the source container's *observed* average sample timing --
    /// which WGC's irregular frame delivery can put far from the rate the
    /// hardware encoder was actually configured at (confirmed on real data: a
    /// true 60fps encode, level=40, with a container-computed average of only
    /// ~34-37fps). `sequence_header`/`profile`/`level`/`frame_size` are read
    /// directly from the real H.264 SPS bytes and need no such inference, so
    /// they alone are the trustworthy signal of codec compatibility.
    ///
    /// For AV1 the sequence-header bytes are the AV1 sequence header OBU, whose
    /// `seq_profile`/`seq_level_idx` are inside those very bytes -- so the byte
    /// comparison already covers everything `profile`/`level` say for H.264,
    /// and `level` stays 0 there rather than being parsed back out (task1770).
    pub(super) fn codec_compatible(&self, other: &VideoFingerprint) -> bool {
        self.codec == other.codec
            && self.sequence_header == other.sequence_header
            && self.level == other.level
            && self.frame_size == other.frame_size
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AudioFingerprint {
    sample_rate: u32,
    channels: u32,
    avg_bytes_per_second: u32,
}

pub(super) struct SourceTypes {
    pub(super) video: IMFMediaType,
    /// One entry per audio track, in track order (task1280). Empty only when
    /// *no* segment in the part has audio at all: the export then writes a
    /// video-only MP4 instead of failing (task124).
    pub(super) audio: Vec<IMFMediaType>,
    pub(super) video_fingerprint: VideoFingerprint,
    audio_fingerprint: Vec<AudioFingerprint>,
}

pub(super) fn probe_source_types(
    segments: &[ring_buffer::SegmentRecord],
    _runtime: &encoder::MfRuntime,
) -> Result<SourceTypes, ExportFailure> {
    let mut baseline: Option<SourceTypes> = None;
    for segment in segments {
        let SourceTypes {
            video,
            audio,
            video_fingerprint,
            audio_fingerprint,
        } = probe_segment_types(&segment.path)?;
        if let Some(existing) = &mut baseline {
            // `codec_compatible` (Task080), not `!=`: `video_fingerprint.frame_rate`
            // is `classify_frame_rate`'s bucketed guess at the *observed*
            // average sample timing, which WGC's irregular frame delivery
            // can flip between adjacent segments of the very same
            // recording even though the encoder's actual configuration
            // never changed (confirmed on real data, see Task086).
            // `sequence_header`/`profile`/`level`/`frame_size` are read
            // directly from the real H.264 SPS bytes and need no such
            // tolerance. `AudioFingerprint`'s fields are all declared AAC
            // media-type attributes (MF_MT_AUDIO_*), not derived from
            // observed timing, so they have no equivalent noisy field and
            // keep the strict comparison -- see `audio_tracks_conflict`
            // for which tracks are compared.
            let audio_mismatch =
                audio_tracks_conflict(&existing.audio_fingerprint, &audio_fingerprint);
            if !existing
                .video_fingerprint
                .codec_compatible(&video_fingerprint)
                || audio_mismatch
            {
                return Err(ExportFailure::new(failure::segments_config_mismatch()));
            }
            // A video-only segment can appear anywhere in a part, including
            // first (capture task085). Adopting the first audio type found
            // -- rather than only the first segment's -- keeps the output's
            // audio track for every segment that does have one, instead of
            // silently dropping a part's entire audio because its opening
            // segment happened to be degenerate.
            if existing.audio.len() < audio.len() {
                existing.audio = audio;
                existing.audio_fingerprint = audio_fingerprint;
            }
        } else {
            baseline = Some(SourceTypes {
                video,
                audio,
                video_fingerprint,
                audio_fingerprint,
            });
        }
    }
    baseline.ok_or_else(|| ExportFailure::new(failure::no_segment_to_export()))
}

fn probe_segment_types(path: &Path) -> Result<SourceTypes, ExportFailure> {
    if let Some((types, _)) = bounded_source_types(path) {
        return Ok(types);
    }
    source_types(&unsafe { open_reader(path)? })
}

fn bounded_source_types(path: &Path) -> Option<(SourceTypes, u64)> {
    let input = file::ProbeFile::open(path)?;
    let stream = file::ProbeFile::stream(&input);
    let reader = unsafe { reader_from_stream(path, &stream) }.ok()?;
    let types = source_types(&reader).ok()?;
    drop(reader);
    let bytes_read = input.lock().ok()?.complete()?;
    Some((types, bytes_read))
}

fn source_types(reader: &IMFSourceReader) -> Result<SourceTypes, ExportFailure> {
    unsafe {
        let video = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .map_err(|error| ExportFailure::new(failure::video_info_unreadable(error)))?;
        let audio = audio_media_types(reader)?;
        let video_fingerprint = video_fingerprint(&video)?;
        let audio_fingerprint = audio
            .iter()
            .map(audio_fingerprint)
            .collect::<Result<_, _>>()?;
        Ok(SourceTypes {
            video,
            audio,
            video_fingerprint,
            audio_fingerprint,
        })
    }
}

/// Whether two segments' audio tracks disagree, compared track for track and
/// only where both sides have one (t261003-b713): a video-only segment, or one
/// recorded before a track was added mid-recording, has fewer tracks and that
/// is not a mismatch. The longer list wins in `probe_source_types`, so the
/// export carries the most tracks any segment in the range has.
pub(super) fn audio_tracks_conflict(
    existing: &[AudioFingerprint],
    incoming: &[AudioFingerprint],
) -> bool {
    existing.iter().zip(incoming).any(|(a, b)| a != b)
}

/// `Ok(None)` when the segment genuinely has no audio track.
///
/// A recorded segment shorter than one AAC frame (~21.33ms) finalizes
/// video-only -- `capture.rs` task085 covers producing exactly that shape --
/// and Media Foundation answers any request for its (nonexistent) first audio
/// stream with `MF_E_INVALIDSTREAMNUMBER`. That single HRESULT is the "no
/// audio here" answer and must not fail the export; every other error still
/// does, so a present-but-broken audio track is still reported instead of
/// being silently dropped.
pub(super) unsafe fn audio_media_types(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
) -> Result<Vec<IMFMediaType>, ExportFailure> {
    unsafe {
        let mut out = Vec::new();
        for stream in audio_stream_indices(reader) {
            match reader.GetCurrentMediaType(stream) {
                Ok(media_type) => out.push(media_type),
                Err(error) if error.code() == MF_E_INVALIDSTREAMNUMBER => {}
                Err(error) => return Err(ExportFailure::new(failure::aac_info_unreadable(error))),
            }
        }
        Ok(out)
    }
}

/// The reader stream index of each audio track, **in track order**, each one
/// selected: `playback`'s enumeration, which carries the measurement behind
/// the order (task1260 / task1270). Export takes every audio stream as it is.
pub(super) unsafe fn audio_stream_indices(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
) -> Vec<u32> {
    crate::playback::audio_streams_in_track_order(reader, |_| true)
}

/// A segment's bytes off disk, a failure naming the segment the way the
/// URL-based reader's did.
///
/// Split out of [`open_reader`] so the failure can be checked without Media
/// Foundation.
fn read_segment(path: &Path) -> Result<Vec<u8>, ExportFailure> {
    std::fs::read(path)
        .map_err(|error| ExportFailure::new(failure::segment_open_failed(path.display(), error)))
}

/// A single segment's input, with the playback path's 64KiB boundary
/// repair (task1920) applied once before any reader sees it.
pub(super) struct SegmentInput<'a> {
    path: &'a Path,
    stream: IStream,
}

impl<'a> SegmentInput<'a> {
    pub(super) fn load(path: &'a Path) -> Result<Self, ExportFailure> {
        let bytes = read_segment(path)?;
        let stream = crate::playback::segment_memory_stream(&bytes, 0)
            .map_err(|error| segment_open_failed(path, error))?;
        Ok(Self { path, stream })
    }

    pub(super) unsafe fn open_reader(&self) -> Result<IMFSourceReader, ExportFailure> {
        // Only the clones advance. Each starts at zero and owns a reference
        // to the bytes, independently of the other readers' lifetimes.
        let stream = unsafe { self.stream.Clone() }
            .map_err(|error| segment_open_failed(self.path, error))?;
        unsafe { reader_from_stream(self.path, &stream) }
    }
}

pub(super) unsafe fn open_reader(path: &Path) -> Result<IMFSourceReader, ExportFailure> {
    let input = SegmentInput::load(path)?;
    unsafe { reader_from_stream(path, &input.stream) }
}

fn segment_open_failed(path: &Path, error: impl std::fmt::Display) -> ExportFailure {
    ExportFailure::new(failure::segment_open_failed(path.display(), error))
}

unsafe fn reader_from_stream(
    path: &Path,
    stream: &IStream,
) -> Result<IMFSourceReader, ExportFailure> {
    unsafe {
        let byte_stream = MFCreateMFByteStreamOnStream(stream)
            .map_err(|error| segment_open_failed(path, format!("byte stream: {error}")))?;
        // The resolver sniffs fMP4 fine; naming the type costs nothing and
        // spares a blind debugging session if it ever stops.
        if let Ok(attributes) = byte_stream.cast::<IMFAttributes>() {
            let _ = attributes.SetString(
                &MF_BYTESTREAM_CONTENT_TYPE,
                &windows::core::HSTRING::from("video/mp4"),
            );
        }
        MFCreateSourceReaderFromByteStream(&byte_stream, None)
            .map_err(|error| segment_open_failed(path, error))
    }
}

fn media_blob(media_type: &IMFMediaType, key: &windows::core::GUID) -> Vec<u8> {
    unsafe {
        let size = media_type.GetBlobSize(key).unwrap_or_default();
        if size == 0 {
            return Vec::new();
        }
        let mut bytes = vec![0; size as usize];
        let mut written = 0;
        if media_type
            .GetBlob(key, &mut bytes, Some(&mut written))
            .is_err()
        {
            return Vec::new();
        }
        bytes.truncate(written as usize);
        bytes
    }
}

pub(super) fn video_fingerprint(
    media_type: &IMFMediaType,
) -> Result<VideoFingerprint, ExportFailure> {
    unsafe {
        let subtype = media_type.GetGUID(&MF_MT_SUBTYPE).ok();
        let raw = media_blob(media_type, &MF_MT_MPEG_SEQUENCE_HEADER);
        let (codec, sequence_header, level) = if subtype == Some(MFVideoFormat_H264) {
            let sequence_header = normalize_annex_b(&raw);
            if sequence_header.is_empty() {
                return Err(ExportFailure::new(failure::h264_sequence_header_missing()));
            }
            let (profile, level) = sps_profile_level(&sequence_header)
                .ok_or_else(|| ExportFailure::new(failure::h264_sps_unparsable()))?;
            (VideoCodec::H264 { profile }, sequence_header, level)
        } else if subtype == Some(MFVideoFormat_AV1) {
            // Measured 2026-08-25 (`av1_export_probe_reports_sequence_header_and_
            // sink_writer_support`): Media Foundation publishes
            // `MF_MT_MPEG_SEQUENCE_HEADER` for AV1 too -- 17 bytes, the AV1
            // sequence header OBU, against H.264's 39-byte SPS+PPS.
            //
            // Taken raw, deliberately. `normalize_annex_b` rewrites 4-byte
            // start codes into 3-byte ones, which is an Annex-B concept AV1 has
            // no equivalent of: run it here and any `00 00 00 01` that happens
            // to fall inside the OBU is silently corrupted, and the byte
            // comparison that is the whole matching mechanism compares the
            // wrong bytes.
            if raw.is_empty() {
                return Err(ExportFailure::new(failure::av1_sequence_header_missing()));
            }
            (VideoCodec::Av1, raw, 0)
        } else {
            return Err(ExportFailure::new(failure::video_codec_unsupported(
                format!("{subtype:?}"),
            )));
        };
        Ok(VideoFingerprint {
            codec,
            sequence_header,
            level,
            frame_size: media_type
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(|_| ExportFailure::new(failure::video_frame_size_missing()))?,
            frame_rate: classify_frame_rate(
                media_type
                    .GetUINT64(&MF_MT_FRAME_RATE)
                    .map_err(|_| ExportFailure::new(failure::video_frame_rate_missing()))?,
            )?,
        })
    }
}

fn normalize_annex_b(bytes: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index..].starts_with(&[0, 0, 0, 1]) {
            normalized.extend_from_slice(&[0, 0, 1]);
            index += 4;
        } else {
            normalized.push(bytes[index]);
            index += 1;
        }
    }
    normalized
}

fn sps_profile_level(sequence_header: &[u8]) -> Option<(u32, u32)> {
    sequence_header
        .windows(7)
        .find(|window| window[..4] == [0, 0, 1, 0x67])
        .map(|window| (u32::from(window[4]), u32::from(window[6])))
}

/// Every nominal rate `encoder::validate_config` will build an encoder at, in
/// the order the boundary re-encoder should try them (task370). This is a
/// *candidate list*, not a classification: `classify_frame_rate` only picks
/// which one to try first, because the observed average it buckets on is not
/// trustworthy enough to decide alone -- see `codec_compatible`.
pub(super) const BOUNDARY_FRAME_RATE_CANDIDATES: [u8; 3] = [30, 60, 120];

pub(super) fn classify_frame_rate(packed: u64) -> Result<u8, ExportFailure> {
    // No plausibility range: the rate is one observed sample interval, not
    // the encode rate. A 120fps recording on a 280Hz monitor read 279.720
    // (two frames one vsync apart) and a 240fps ceiling failed the whole
    // export over a value that only orders the candidates below.
    const BUCKET_MIDPOINT_FPS: f64 = 45.0;
    // Task370: only ever a first guess. A 120fps recording whose delivery was
    // steady lands here and saves the boundary re-encoder two attempts; one
    // whose observed average sagged into the 30 bucket (which is what really
    // happens -- see `part_writer`) is still recovered by walking the rest of
    // `BOUNDARY_FRAME_RATE_CANDIDATES`. Moving this boundary alone would fix
    // nothing, which is why it is not the fix.
    const HIGH_BUCKET_MIDPOINT_FPS: f64 = 90.0;
    let numerator = (packed >> 32) as u32;
    let denominator = packed as u32;
    if numerator == 0 || denominator == 0 {
        return Err(ExportFailure::new(failure::video_frame_rate_invalid()));
    }
    let rate = numerator as f64 / denominator as f64;
    if rate < BUCKET_MIDPOINT_FPS {
        Ok(30)
    } else if rate < HIGH_BUCKET_MIDPOINT_FPS {
        Ok(60)
    } else {
        Ok(120)
    }
}

pub(super) fn audio_fingerprint(
    media_type: &IMFMediaType,
) -> Result<AudioFingerprint, ExportFailure> {
    unsafe {
        if media_type.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFAudioFormat_AAC) {
            return Err(ExportFailure::new(failure::audio_codec_not_aac()));
        }
        Ok(AudioFingerprint {
            sample_rate: media_type
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .map_err(|_| ExportFailure::new(failure::aac_sample_rate_missing()))?,
            channels: media_type
                .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                .map_err(|_| ExportFailure::new(failure::aac_channels_missing()))?,
            avg_bytes_per_second: media_type
                .GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND)
                .unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod audio_compare_tests {
    use super::{audio_tracks_conflict, AudioFingerprint};

    fn aac(channels: u32) -> AudioFingerprint {
        AudioFingerprint {
            sample_rate: 48_000,
            channels,
            avg_bytes_per_second: 24_000,
        }
    }

    /// t261003-b713: a track added mid-recording makes the later segments
    /// longer, and that alone must not fail the export.
    #[test]
    fn a_track_list_that_grows_mid_session_is_compatible() {
        assert!(!audio_tracks_conflict(&[aac(2)], &[aac(2), aac(2)]));
        assert!(!audio_tracks_conflict(&[aac(2), aac(2)], &[aac(2)]));
        assert!(!audio_tracks_conflict(&[], &[aac(2)]));
    }

    #[test]
    fn a_track_whose_type_differs_still_fails() {
        assert!(audio_tracks_conflict(&[aac(2)], &[aac(1), aac(2)]));
        assert!(audio_tracks_conflict(&[aac(2), aac(2)], &[aac(2), aac(1)]));
    }
}

#[cfg(test)]
mod repair_tests {
    use super::{read_segment, SegmentInput};
    use crate::encoder::mp4_boxes::test_builders::{file, make_box, straddling};
    use crate::export::failure::{self, last_detail};
    use windows::Win32::Media::MediaFoundation::MFCreateMFByteStreamOnStream;

    const GRID: usize = 64 * 1024;

    /// A `moof` whose single `traf` is `default-base-is-moof`, followed by its
    /// `mdat`, placed so the `moof` crosses a 64KiB boundary.
    fn segment(straddles: bool) -> Vec<u8> {
        let mut tfhd = 0x0002_0000u32.to_be_bytes().to_vec();
        tfhd.extend_from_slice(&1u32.to_be_bytes());
        let moof = make_box(b"moof", &make_box(b"traf", &make_box(b"tfhd", &tfhd)));
        let start = if straddles { GRID - 8 } else { GRID + 8 };
        let moov = make_box(b"moov", &[0u8; 1000]);
        file(&moov, &[start], &moof, &[7u8; 2_000])
    }

    fn straddles(bytes: &[u8]) -> bool {
        !straddling(bytes, GRID).is_empty()
    }

    fn written(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("livia-{name}-{}.mp4", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// What `open_reader` hands the source reader: the byte stream's own
    /// bytes, read back.
    fn served(path: &std::path::Path) -> Vec<u8> {
        let input = SegmentInput::load(path).expect("the segment reads");
        unsafe {
            let first = MFCreateMFByteStreamOnStream(&input.stream.Clone().unwrap()).unwrap();
            let mut read = 0;
            first.Read(&mut [0; 8], &mut read).unwrap();
            assert_eq!(read, 8);
            first.Close().unwrap();

            let stream = MFCreateMFByteStreamOnStream(&input.stream.Clone().unwrap()).unwrap();
            drop(input);
            assert_eq!(stream.GetCurrentPosition().unwrap(), 0);
            let len = stream.GetLength().expect("length") as usize;
            let mut out = vec![0u8; len];
            let mut read = 0u32;
            stream
                .Read(&mut out, &mut read)
                .expect("the byte stream reads");
            out.truncate(read as usize);
            out
        }
    }

    /// Task1920: what the export hands Media Foundation is the *repaired*
    /// bytes, not the file on disk -- read back from the byte stream
    /// `open_reader` builds, so no source reader is involved.
    #[test]
    fn the_export_read_path_repairs_a_straddling_segment() {
        let bytes = segment(true);
        assert!(straddles(&bytes), "fixture is not the case");
        let path = written("task1920-straddling", &bytes);
        assert!(super::file::ProbeFile::open(&path).is_none());

        let opened = served(&path);

        assert!(
            !straddles(&opened),
            "the export still hands MF a straddling fragment"
        );
        assert!(opened.len() > bytes.len(), "the padding is missing");
        let _ = std::fs::remove_file(&path);
    }

    /// The other half of the same contract: a segment that needs nothing is
    /// handed over exactly as it lies on disk.
    #[test]
    fn a_segment_that_needs_no_repair_reaches_media_foundation_verbatim() {
        let bytes = segment(false);
        assert!(!straddles(&bytes), "fixture is not the case");
        let path = written("task1920-healthy", &bytes);
        assert!(super::file::ProbeFile::open(&path).is_some());

        assert_eq!(
            served(&path),
            bytes,
            "an untouched segment must reach MF byte for byte"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A missing file still reports the segment's path, the way the URL-based
    /// reader's failure did -- in the log since t260926-97dd, where the path
    /// moved off the screen (Goal 1: 「`{path}` の生値は本文に出さず」).
    #[test]
    fn a_read_failure_still_names_the_segment() {
        let path = std::env::temp_dir().join("livia-task1920-does-not-exist.mp4");
        let error = read_segment(&path).expect_err("a missing segment fails");
        let detail = last_detail();
        // Against the wording module rather than a copy of the string.
        let expected = failure::segment_open_failed(path.display(), "");
        assert_eq!(error.failure, expected);
        let shown = crate::ui_state::export_failure::text(
            &error.failure,
            crate::ui_state::locale::Locale::Ja,
        );
        assert!(!shown.contains("livia-task1920-does-not-exist"));
        assert!(
            detail.contains("livia-task1920-does-not-exist"),
            "unexpected detail: {detail}"
        );
    }
}

#[cfg(test)]
pub(super) fn assert_bounded_probe_matches_legacy(path: &Path) -> u64 {
    use windows::Win32::Media::MediaFoundation::MF_ATTRIBUTES_MATCH_ALL_ITEMS;
    let (bounded, bytes) =
        bounded_source_types(path).expect("the bounded probe handles the fixture");
    let legacy = source_types(&unsafe { open_reader(path).unwrap() }).unwrap();
    assert_eq!(bounded.video_fingerprint, legacy.video_fingerprint);
    assert_eq!(bounded.audio_fingerprint, legacy.audio_fingerprint);
    unsafe {
        assert!(bounded
            .video
            .Compare(&legacy.video, MF_ATTRIBUTES_MATCH_ALL_ITEMS)
            .unwrap()
            .as_bool());
        for (bounded, legacy) in bounded.audio.iter().zip(&legacy.audio) {
            assert!(bounded
                .Compare(legacy, MF_ATTRIBUTES_MATCH_ALL_ITEMS)
                .unwrap()
                .as_bool());
        }
    }
    bytes
}

#[cfg(test)]
pub(super) fn assert_probe_uses_fallback(path: &Path) {
    assert!(bounded_source_types(path).is_none());
}
