//! The mixed audio track of a multi-track export or clip (t261003-b713).
//!
//! Decisions 12-15: audible tracks are decoded, scaled by their saved levels (never
//! the review screen's master), summed, peak-limited and encoded once more as
//! AAC. The original tracks themselves are still copied untouched beside it --
//! this only builds the extra one.
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, MFAudioFormat_Float, MFCreateMediaType, MFMediaType_Audio,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
};

use super::failure;
use crate::encoder::aac::{AacEncoder, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};

use super::probe::{audio_stream_indices, SegmentInput};
use super::{ExportFailure, TrackLevel};

const CHANNELS: usize = AUDIO_CHANNELS as usize;

/// 100ns units to whole frames at the AAC rate, rounded to nearest.
fn frames_of(span_100ns: i64) -> i64 {
    (span_100ns * i64::from(AUDIO_SAMPLE_RATE) + 5_000_000).div_euclid(10_000_000)
}

fn encode_failed(error: impl std::fmt::Display) -> ExportFailure {
    ExportFailure::new(failure::encoder_device_failed(format!(
        "mixdown AAC: {error}"
    )))
}

/// One continuous mixed track across a part: one encoder, fed segment by
/// segment in order, so the AAC stream has no seam of its own.
pub(super) struct Mixdown {
    encoder: AacEncoder,
    levels: Vec<TrackLevel>,
    /// Where the last fed window ended, relative to the part's start.
    end: Option<i64>,
}

impl Mixdown {
    pub(super) fn new(levels: &[TrackLevel]) -> Result<Self, ExportFailure> {
        // The system AAC MFT is a COM object; the helper's main thread and a
        // test thread have not necessarily joined an apartment.
        crate::com::init_mta();
        Ok(Self {
            encoder: AacEncoder::create().map_err(encode_failed)?,
            levels: levels.to_vec(),
            end: None,
        })
    }

    pub(super) fn media_type(&self) -> &IMFMediaType {
        self.encoder.output_media_type()
    }

    /// Mixes `[window.0, window.1)` (absolute 100ns) of one segment and
    /// returns the AAC it encodes to, stamped relative to `part_start`. The
    /// window is the segment's selected track-0 access units, so the mix
    /// covers exactly what the original tracks do.
    pub(super) fn segment(
        &mut self,
        segment: &crate::ring_buffer::SegmentRecord,
        input: &SegmentInput<'_>,
        window: (i64, i64),
        part_start: i64,
    ) -> Result<Vec<(i64, IMFSample)>, ExportFailure> {
        let frames = frames_of(window.1 - window.0).max(0) as usize;
        let mut pcm = vec![0.0; frames * CHANNELS];
        unsafe { mix_tracks(segment, input, &self.levels, window.0, &mut pcm)? };
        limit_peaks(&mut pcm);
        let at = window.0 - part_start;
        self.end = Some(window.1 - part_start);
        self.encode(&pcm, at)
    }

    /// Pushes the encoder's last access units out with trailing silence and
    /// keeps only those that start inside the mixed span (the AAC MFT holds a
    /// frame back and has no drain here).
    pub(super) fn finish(&mut self) -> Result<Vec<(i64, IMFSample)>, ExportFailure> {
        let Some(end) = self.end else {
            return Ok(Vec::new());
        };
        let tail = vec![0.0; 4 * 1024 * CHANNELS];
        Ok(self
            .encode(&tail, end)?
            .into_iter()
            .filter(|(timestamp, _)| *timestamp < end)
            .collect())
    }

    fn encode(&self, pcm: &[f32], at: i64) -> Result<Vec<(i64, IMFSample)>, ExportFailure> {
        self.encoder
            .encode_f32(pcm, at)
            .map_err(encode_failed)?
            .into_iter()
            .map(|sample| {
                let timestamp = unsafe { sample.GetSampleTime() }.map_err(encode_failed)?;
                Ok((timestamp, sample))
            })
            .collect()
    }
}

fn track_scale(levels: &[TrackLevel], track: usize) -> f32 {
    levels.get(track).copied().unwrap_or_default().scale()
}

/// Clip a decoded stereo block to the output window once, then add
/// interleaved samples in track order. Ignore incomplete trailing frames.
fn mix_block(out: &mut [f32], first: i64, block: &[f32], scale: f32) {
    let src = first.saturating_neg().max(0) as usize;
    let dst = first.max(0) as usize;
    let frames = (block.len() / CHANNELS)
        .saturating_sub(src)
        .min((out.len() / CHANNELS).saturating_sub(dst));
    if frames == 0 {
        return;
    }
    let input = &block[src * CHANNELS..(src + frames) * CHANNELS];
    let output = &mut out[dst * CHANNELS..(dst + frames) * CHANNELS];
    for (slot, sample) in output.iter_mut().zip(input) {
        *slot += sample * scale;
    }
}

/// Decision 15. A soft knee rather than playback's hard clamp
/// (`playback::mixer::clip`): below `KNEE` (-1.9 dBFS) nothing changes, so a
/// mix that fits is untouched; above it the excess is folded into the
/// remaining headroom with `tanh`, which approaches but never reaches full
/// scale. Stateless per sample: no look-ahead, no gain riding between blocks.
pub(super) fn limit_peaks(pcm: &mut [f32]) {
    const KNEE: f32 = 0.8;
    const ROOM: f32 = 1.0 - KNEE;
    for sample in pcm {
        let level = sample.abs();
        if level > KNEE {
            *sample = sample.signum() * (KNEE + ROOM * ((level - KNEE) / ROOM).tanh());
        }
    }
}

/// One AAC access unit of digital silence, steady state, for a track a segment
/// does not have (it was added later in the recording). The export writer
/// stamps a fresh sample with the time it is given, so this one sample serves
/// every position.
pub(super) fn silent_aac_frame() -> Result<IMFSample, ExportFailure> {
    crate::com::init_mta();
    let encoder = AacEncoder::create().map_err(encode_failed)?;
    encoder
        .encode_f32(&vec![0.0; 8 * 1024 * CHANNELS], 0)
        .map_err(encode_failed)?
        .pop()
        .ok_or_else(|| encode_failed("the encoder returned no silent frame"))
}

/// Decode audible tracks straight into the 48 kHz stereo mix. Each block
/// keeps its timestamp, including gaps. As for the copied tracks,
/// a block before its track's priming shift is the priming unit and is
/// dropped, and the shift is undone on the rest (task204).
///
/// # Safety
///
/// Media Foundation must be initialised on this thread.
unsafe fn mix_tracks(
    segment: &crate::ring_buffer::SegmentRecord,
    input: &SegmentInput<'_>,
    levels: &[TrackLevel],
    window_start: i64,
    out: &mut [f32],
) -> Result<(), ExportFailure> {
    unsafe {
        let reader = input.open_reader()?;
        let read_failed = |error: windows::core::Error| {
            ExportFailure::new(failure::aac_sample_read_failed(error))
        };
        for (track, stream) in audio_stream_indices(&reader).into_iter().enumerate() {
            let scale = track_scale(levels, track);
            if scale == 0.0 {
                continue;
            }
            let pcm = MFCreateMediaType().map_err(read_failed)?;
            pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(read_failed)?;
            pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)
                .map_err(read_failed)?;
            pcm.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
                .map_err(read_failed)?;
            pcm.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(AUDIO_CHANNELS))
                .map_err(read_failed)?;
            pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)
                .map_err(read_failed)?;
            reader
                .SetCurrentMediaType(stream, None, &pcm)
                .map_err(read_failed)?;
            let offset = segment.audio_offsets_100ns.get(track).copied().unwrap_or(0);
            crate::encoder::mf_sample::for_each_sample(
                &reader,
                stream,
                read_failed,
                |timestamp, sample| {
                    if timestamp < offset {
                        return Ok(());
                    }
                    let first = frames_of(segment.start_100ns + timestamp - offset - window_start);
                    crate::encoder::mf_sample::with_bytes(&sample, |bytes| {
                        let block = std::slice::from_raw_parts(
                            bytes.as_ptr().cast::<f32>(),
                            bytes.len() / std::mem::size_of::<f32>(),
                        );
                        mix_block(out, first, block, scale);
                    })
                    .map_err(read_failed)?;
                    Ok(())
                },
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix_blocks(
        window_start: i64,
        frames: usize,
        blocks: &[(usize, i64, Vec<f32>)],
        levels: &[TrackLevel],
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; frames * CHANNELS];
        for (track, absolute, block) in blocks {
            let scale = track_scale(levels, *track);
            if scale == 0.0 {
                continue;
            }
            let first = frames_of(absolute - window_start);
            mix_block(&mut out, first, block, scale);
        }
        out
    }

    #[test]
    fn clips_both_ends_and_ignores_partial_stereo_frames() {
        let mut out = [0.0; 6];
        mix_block(&mut out, -1, &[10., 11., 2., 4., 6., 8., 99.], 0.5);
        mix_block(&mut out, 2, &[5., 6., 7., 8.], 1.);
        mix_block(&mut out, -4, &[1., 2.], 1.);
        mix_block(&mut out, 3, &[1., 2.], 1.);
        assert_eq!(out, [1., 2., 3., 4., 5., 6.]);
    }

    fn level(volume_percent: u8, muted: bool) -> TrackLevel {
        TrackLevel {
            volume_percent,
            muted,
        }
    }

    fn block(value: f32, frames: usize) -> Vec<f32> {
        vec![value; frames * CHANNELS]
    }

    /// Each track's own volume and mute decide its share of the sum.
    #[test]
    fn each_track_is_scaled_by_its_own_level() {
        let blocks = vec![(0, 0, block(0.2, 4)), (1, 0, block(0.4, 4))];
        let mixed = mix_blocks(0, 4, &blocks, &[level(100, false), level(50, false)]);
        assert!(mixed.iter().all(|s| (s - 0.4).abs() < 1e-6), "{mixed:?}");
        let mixed = mix_blocks(0, 4, &blocks, &[level(100, false), level(100, true)]);
        assert!(mixed.iter().all(|s| (s - 0.2).abs() < 1e-6), "{mixed:?}");
        // A track past the end of the levels plays at 100%.
        let mixed = mix_blocks(0, 4, &blocks, &[]);
        assert!(mixed.iter().all(|s| (s - 0.6).abs() < 1e-6), "{mixed:?}");
    }

    /// A block lands where its timestamp says; a track that starts later
    /// leaves the earlier frames to the others alone.
    #[test]
    fn a_block_is_placed_by_its_own_timestamp() {
        // 1024 frames = 213_333 100ns at 48 kHz.
        let blocks = vec![(0, 0, block(0.1, 2048)), (1, 213_333, block(0.3, 1024))];
        let mixed = mix_blocks(0, 2048, &blocks, &[]);
        assert!((mixed[1023 * CHANNELS] - 0.1).abs() < 1e-6);
        assert!((mixed[1024 * CHANNELS] - 0.4).abs() < 1e-6);
        assert!((mixed[2047 * CHANNELS] - 0.4).abs() < 1e-6);
    }

    /// Decision 15: a sum past full scale comes back inside it, and one that
    /// fits below the knee is untouched.
    #[test]
    fn peaks_are_limited_and_quiet_audio_is_untouched() {
        let mut loud = mix_blocks(0, 4, &[(0, 0, block(0.9, 4)), (1, 0, block(0.9, 4))], &[]);
        limit_peaks(&mut loud);
        assert!(loud.iter().all(|s| *s < 1.0 && *s > 0.8), "{loud:?}");
        let mut negative = vec![-1.8f32];
        limit_peaks(&mut negative);
        assert!(negative[0] > -1.0 && negative[0] < -0.8);
        let mut quiet = vec![0.5f32, -0.79];
        limit_peaks(&mut quiet);
        assert_eq!(quiet, vec![0.5, -0.79]);
    }
}
