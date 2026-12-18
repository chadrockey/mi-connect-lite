use std::io;
use std::mem::ManuallyDrop;

use ::windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFTransform, MF_16_BYTE_ALIGNMENT, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_UNEXPECTED, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_VERSION, MFCreateAlignedMemoryBuffer,
    MFCreateMediaType, MFCreateSample, MFMediaType_Video, MFSTARTUP_FULL, MFShutdown, MFStartup,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoInterlace_Progressive,
};
use ::windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use ::windows::core::{GUID, Result};

const FPS: u32 = 30;

pub(super) struct Runtime;

impl Runtime {
    pub(super) fn start() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(err) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(err);
            }
        }
        Ok(Self)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

pub(super) fn media_type(subtype: &GUID, width: u32, height: u32) -> Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            u64::from(width) << 32 | u64::from(height),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, u64::from(FPS) << 32 | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        media.SetUINT32(
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_Progressive.0.cast_unsigned(),
        )?;
        Ok(media)
    }
}

pub(super) fn begin(transform: &IMFTransform) -> Result<()> {
    unsafe {
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
    }
}

pub(super) fn input_sample(data: &[u8], pts_us: u64) -> io::Result<IMFSample> {
    let len = u32::try_from(data.len()).map_err(io::Error::other)?;
    let time = i64::try_from(pts_us)
        .ok()
        .and_then(|n| n.checked_mul(10))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "sample timestamp overflow"))?;
    unsafe {
        let sample = MFCreateSample()?;
        let buffer = MFCreateAlignedMemoryBuffer(len, MF_16_BYTE_ALIGNMENT)?;
        let mut destination = std::ptr::null_mut();
        buffer.Lock(&raw mut destination, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), destination, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(10_000_000 / i64::from(FPS))?;
        Ok(sample)
    }
}

pub(super) fn output_sample(transform: &IMFTransform) -> Result<Option<IMFSample>> {
    unsafe {
        let info = transform.GetOutputStreamInfo(0)?;
        let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
        if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0.cast_unsigned() == 0 {
            let alignment = info.cbAlignment.max(16).next_power_of_two() - 1;
            let buffer = MFCreateAlignedMemoryBuffer(info.cbSize, alignment)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            output[0].pSample = ManuallyDrop::new(Some(sample));
        }
        let result = transform.ProcessOutput(0, &mut output, &mut 0);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        drop(ManuallyDrop::take(&mut output[0].pEvents));
        match result {
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(err) => Err(err),
            Ok(()) => sample.map(Some).ok_or_else(|| MF_E_UNEXPECTED.into()),
        }
    }
}

pub(super) fn read_sample(sample: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut source = std::ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&raw mut source, None, Some(&raw mut length))?;
        let data = std::slice::from_raw_parts(source, length as usize).to_vec();
        buffer.Unlock()?;
        Ok(data)
    }
}
