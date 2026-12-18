#![allow(unsafe_code)]

#[cfg(test)]
mod tests;
mod transform;

use std::io;

use ::windows::Win32::Media::MediaFoundation::{
    CMSH264EncoderMFT, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncCommonRealTime,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMFTransform, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE, MF_MT_SAMPLE_SIZE, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_YUV_MATRIX, MFNominalRange_16_235, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoTransferMatrix_BT601, eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Base,
};
use ::windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use ::windows::Win32::System::Variant::VARIANT;
use ::windows::core::Interface;
use mc_mirror::ts_demux::split_annex_b_nalus;

use super::Encoded;
use transform::{Runtime, begin, input_sample, media_type, output_sample, read_sample};

pub(in crate::grpc) struct Encoder {
    transform: IMFTransform,
    codec: ICodecAPI,
    width: u32,
    pixels: u32,
    _runtime: Runtime,
}

impl Encoder {
    pub(in crate::grpc) fn new(width: u32, height: u32) -> io::Result<Self> {
        let pixels = width
            .checked_mul(height)
            .filter(|&n| n != 0 && n <= u32::MAX / 4 && (width | height) & 1 == 0)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid NV12 dimensions")
            })?;
        let runtime = Runtime::start()?;
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CMSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let codec: ICodecAPI = transform.cast()?;
            codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true))?;
            codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32))?;
            codec.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &VARIANT::from(eAVEncCommonRateControlMode_CBR.0.cast_unsigned()),
            )?;
            let _ = codec.SetValue(&CODECAPI_AVEncCommonRealTime, &VARIANT::from(true));

            let output = media_type(&MFVideoFormat_H264, width, height)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, 6_000_000)?;
            output.SetUINT32(
                &MF_MT_MPEG2_PROFILE,
                eAVEncH264VProfile_Base.0.cast_unsigned(),
            )?;
            transform.SetOutputType(0, &output, 0)?;

            let input = media_type(&MFVideoFormat_NV12, width, height)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
            input.SetUINT32(&MF_MT_SAMPLE_SIZE, pixels + pixels / 2)?;
            input.SetUINT32(
                &MF_MT_VIDEO_NOMINAL_RANGE,
                MFNominalRange_16_235.0.cast_unsigned(),
            )?;
            input.SetUINT32(
                &MF_MT_YUV_MATRIX,
                MFVideoTransferMatrix_BT601.0.cast_unsigned(),
            )?;
            transform.SetInputType(0, &input, 0)?;
            begin(&transform)?;
            Ok(Self {
                transform,
                codec,
                width,
                pixels,
                _runtime: runtime,
            })
        }
    }

    pub(in crate::grpc) fn encode(
        &mut self,
        rgba: &[u8],
        pts_us: u64,
        force_idr: bool,
    ) -> io::Result<Vec<Encoded>> {
        if rgba.len() != self.pixels as usize * 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "incorrect RGBA length",
            ));
        }
        let sample = input_sample(&nv12(rgba, self.width as usize), pts_us)?;
        unsafe {
            if force_idr {
                self.codec
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        let mut frames = Vec::new();
        while let Some(sample) = output_sample(&self.transform)? {
            let pts_us =
                u64::try_from(unsafe { sample.GetSampleTime()? }).map_err(io::Error::other)? / 10;
            let data = self.access_unit(read_sample(&sample)?)?;
            frames.push(Encoded { data, pts_us });
        }
        Ok(frames)
    }

    fn access_unit(&self, data: Vec<u8>) -> io::Result<Vec<u8>> {
        let nalus = split_annex_b_nalus(&data);
        let has = |kind| nalus.iter().any(|nal| nal[0] & 31 == kind);
        if !has(5) && !has(1) {
            return Err(io::Error::other(
                "missing Annex B picture from H.264 encoder",
            ));
        }
        if !has(5) || (has(7) && has(8)) {
            return Ok(data);
        }
        let mut headers = unsafe {
            let media = self.transform.GetOutputCurrentType(0)?;
            let size = media.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)?;
            let mut bytes = vec![0; size as usize];
            media.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut bytes, None)?;
            bytes
        };
        headers.extend_from_slice(&data);
        Ok(headers)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

fn nv12(rgba: &[u8], width: usize) -> Vec<u8> {
    let pixels = rgba.len() / 4;
    let mut bytes = vec![0; pixels + pixels / 2];
    let (luma, chroma) = bytes.split_at_mut(pixels);
    for row in (0..pixels).step_by(2 * width) {
        for x in (0..width).step_by(2) {
            let top = row + x;
            let mut rgb = [0i32; 3];
            for index in [top, top + 1, top + width, top + width + 1] {
                let pixel = &rgba[4 * index..][..3];
                let (r, g, b) = (
                    i32::from(pixel[0]),
                    i32::from(pixel[1]),
                    i32::from(pixel[2]),
                );
                luma[index] = u8::try_from(16 + ((66 * r + 129 * g + 25 * b + 128) >> 8)).unwrap();
                rgb[0] += r;
                rgb[1] += g;
                rgb[2] += b;
            }
            let [r, g, b] = rgb;
            let uv = row / 2 + x;
            chroma[uv] = u8::try_from(128 + ((-38 * r - 74 * g + 112 * b + 512) >> 10)).unwrap();
            chroma[uv + 1] = u8::try_from(128 + ((112 * r - 94 * g - 18 * b + 512) >> 10)).unwrap();
        }
    }
    bytes
}
