//! Encodes one known picture for end-to-end decoder tests.

use std::mem::ManuallyDrop;

use deskpane_protocol::VideoCodec;
use windows::{
    Win32::{Media::MediaFoundation::*, System::Com::CoTaskMemFree},
    core::Result,
};

use super::video::{Runtime, subtype};
use crate::bridge::annexb::is_random_access;

/// Left half luma 76, right half 150, chroma 85 and 255 throughout.
pub const LUMA: [u8; 2] = [76, 150];
pub const CHROMA: [u8; 2] = [85, 255];

pub fn encode(codec: VideoCodec, width: u32, height: u32) -> Result<Vec<u8>> {
    std::thread::spawn(move || {
        let _runtime = Runtime::new()?;
        let mut last = windows::core::Error::from(MF_E_TOPO_CODEC_NOT_FOUND);
        for encoder in encoders(codec)? {
            match encode_with(&encoder, codec, width, height) {
                Ok(data) if is_random_access(codec, &data) => return Ok(data),
                Ok(_) => last = MF_E_INVALID_STREAM_DATA.into(),
                Err(error) => last = error,
            }
        }
        Err(last)
    })
    .join()
    .expect("encoder thread")
}

fn encoders(codec: VideoCodec) -> Result<Vec<IMFTransform>> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    unsafe {
        let (mut list, mut count) = (std::ptr::null_mut::<Option<IMFActivate>>(), 0);
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let found = std::slice::from_raw_parts_mut(list, count as usize)
            .iter_mut()
            .filter_map(|entry| entry.take()?.ActivateObject().ok())
            .collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(found)
    }
}

fn media_type(format: &windows::core::GUID, width: u32, height: u32) -> Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, format)?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, (60 << 32) | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32)?;
        Ok(media)
    }
}

fn encode_with(
    encoder: &IMFTransform,
    codec: VideoCodec,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    let mut picture = Vec::with_capacity(w * h * 3 / 2);
    for _ in 0..h {
        picture.extend((0..w).map(|x| LUMA[usize::from(x >= w / 2)]));
    }
    picture.extend((0..w * h / 2).map(|i| CHROMA[i % 2]));
    unsafe {
        let output = media_type(&subtype(codec), width, height)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, 8_000_000)?;
        encoder.SetOutputType(0, &output, 0)?;
        encoder.SetInputType(0, &media_type(&MFVideoFormat_NV12, width, height)?, 0)?;
        encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        let buffer = MFCreateMemoryBuffer(picture.len() as u32)?;
        let mut start = std::ptr::null_mut();
        buffer.Lock(&mut start, None, None)?;
        std::ptr::copy_nonoverlapping(picture.as_ptr(), start, picture.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(picture.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(0)?;
        sample.SetSampleDuration(166_667)?;
        encoder.ProcessInput(0, &sample, 0)?;
        encoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;

        let mut data = Vec::new();
        loop {
            let info = encoder.GetOutputStreamInfo(0)?;
            let sample = if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
                Some(sample)
            } else {
                None
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(sample),
                ..Default::default()
            }];
            let mut status = 0;
            let result = encoder.ProcessOutput(0, &mut out, &mut status);
            let [out] = out;
            let sample = ManuallyDrop::into_inner(out.pSample);
            drop(ManuallyDrop::into_inner(out.pEvents));
            match result {
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    encoder.SetOutputType(0, &encoder.GetOutputAvailableType(0, 0)?, 0)?;
                    continue;
                }
                result => result?,
            }
            let Some(sample) = sample else { continue };
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut start, mut length) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut start, None, Some(&mut length))?;
            data.extend_from_slice(std::slice::from_raw_parts(start, length as usize));
            buffer.Unlock()?;
        }
        // Some encoders keep the parameter sets out of the stream.
        let current = encoder.GetOutputCurrentType(0)?;
        if let Ok(size) = current.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
            let mut header = vec![0; size as usize];
            current.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
            if !header.is_empty() && !data.starts_with(&header) {
                data.splice(0..0, header);
            }
        }
        Ok(data)
    }
}
