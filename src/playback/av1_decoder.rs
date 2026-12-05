//! The AV1 decoder MFT driven by hand instead of by the Source Reader
//! (t261205-0c15).
//!
//! A Source Reader given a D3D device manager leaks ~51MB of the device's memory
//! for every AV1 segment it opens and reads with the Store AV1 extension's
//! decoder (t261205-80da). The same decoder, created and fed here on the same
//! manager, does not: one probe-run set the first decoder's ~54MB once and
//! stayed flat over 30 segments, whether one MFT was reused or a new one made
//! per segment, with output samples held past the MFT's release, with two
//! decoders alive at once, and over 120 decodes abandoned mid-segment. So the
//! reader stays the demuxer (compressed video, decoded audio) and this decodes.

use windows::core::Interface;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFTransform, MFMediaType_Video,
    MFVideoFormat_AV1, MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_REGISTER_TYPE_INFO,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_SA_D3D11_AWARE,
    MF_TRANSFORM_ASYNC,
};

use crate::encoder::{first_available_type, process_output_once, with_mft_activates};

/// What one [`Av1Decoder::pull`] produced.
pub(super) enum Pulled {
    Frame(IMFSample),
    /// The decoder wants another compressed sample, or has drained.
    NeedInput,
    /// The output type changed and NV12 was set again: re-read the geometry.
    TypeChanged,
}

pub(super) struct Av1Decoder {
    transform: IMFTransform,
}

impl Av1Decoder {
    /// A synchronous, D3D11-aware AV1 decoder decoding `input` onto `manager`
    /// into NV12, or `None` when no installed decoder is one.
    // shortcut: synchronous MFTs only -- the one AV1 decoder seen so far (the
    // Store extension) is; an asynchronous hardware one is skipped and the
    // segment decodes off the device, add the event loop if one turns up.
    pub(super) fn new(input: &IMFMediaType, manager: &IMFDXGIDeviceManager) -> Option<Self> {
        let av1 = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_AV1,
        };
        let nv12 = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        unsafe {
            with_mft_activates(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_ALL,
                Some(&av1),
                Some(&nv12),
                |entries| {
                    entries.iter().flatten().find_map(|activate| {
                        let made = Self::start(activate, input, manager);
                        if made.is_none() {
                            // A decoder that would not take the job is released, not
                            // left holding what ActivateObject gave it.
                            let _ = activate.ShutdownObject();
                        }
                        made
                    })
                },
            )
            .ok()
            .flatten()
        }
    }

    fn start(
        activate: &IMFActivate,
        input: &IMFMediaType,
        manager: &IMFDXGIDeviceManager,
    ) -> Option<Self> {
        unsafe {
            let transform = activate.ActivateObject::<IMFTransform>().ok()?;
            let attributes = transform.GetAttributes().ok()?;
            if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
                || attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0
            {
                return None;
            }
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .ok()?;
            transform.SetInputType(0, input, 0).ok()?;
            let decoder = Self { transform };
            decoder.set_nv12().then_some(())?;
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ok()?;
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ok()?;
            Some(decoder)
        }
    }

    fn set_nv12(&self) -> bool {
        unsafe {
            matches!(
                first_available_type(&self.transform, false, MFVideoFormat_NV12, |_| {
                    Ok::<(), ()>(())
                }),
                Ok(Some(media_type)) if self.transform.SetOutputType(0, &media_type, 0).is_ok()
            )
        }
    }

    pub(super) fn output_type(&self) -> windows::core::Result<IMFMediaType> {
        unsafe { self.transform.GetOutputCurrentType(0) }
    }

    pub(super) fn feed(&self, sample: &IMFSample) -> windows::core::Result<()> {
        unsafe { self.transform.ProcessInput(0, sample, 0) }
    }

    /// No more input: what the decoder still holds comes out of [`Self::pull`].
    pub(super) fn drain(&self) -> windows::core::Result<()> {
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
        }
    }

    /// Drops what the decoder holds, for a source seek.
    pub(super) fn flush(&self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
    }

    pub(super) fn pull(&self) -> windows::core::Result<Pulled> {
        match unsafe { process_output_once(&self.transform) } {
            Ok(Some(sample)) => Ok(Pulled::Frame(sample)),
            // A sync MFT that provides its samples has nothing to hand back
            // only alongside NEED_MORE_INPUT; treat a bare empty success alike.
            Ok(None) => Ok(Pulled::NeedInput),
            Err((_, error)) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                Ok(Pulled::NeedInput)
            }
            Err((_, error)) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if self.set_nv12() {
                    Ok(Pulled::TypeChanged)
                } else {
                    Err(error)
                }
            }
            Err((_, error)) => Err(error),
        }
    }
}

impl Drop for Av1Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}
