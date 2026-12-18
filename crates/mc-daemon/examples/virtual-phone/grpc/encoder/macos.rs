#![allow(unsafe_code)]

mod ffi;
#[cfg(test)]
mod tests;

use std::io;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use super::Encoded;
use ffi::{Context, Ref};

const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const START_CODE: &[u8] = &[0, 0, 0, 1];

fn check(action: &str, status: i32) -> io::Result<()> {
    if status != 0 {
        return Err(io::Error::other(format!("{action} failed ({status})")));
    }
    Ok(())
}

struct Owned(Ref);

impl Owned {
    fn new(value: Ref) -> io::Result<Self> {
        if value.is_null() {
            return Err(io::Error::other("null Core Foundation object"));
        }
        Ok(Self(value))
    }

    fn create(action: &str, make: impl FnOnce(&mut Ref) -> i32) -> io::Result<Self> {
        let mut value = null();
        check(action, make(&mut value))?;
        Self::new(value)
    }

    fn number(value: i32) -> io::Result<Self> {
        const SINT32: isize = 3;
        Self::new(unsafe { ffi::CFNumberCreate(null(), SINT32, &raw const value) })
    }

    fn dictionary(key: Ref, value: Ref) -> io::Result<Self> {
        Self::new(unsafe {
            ffi::CFDictionaryCreate(
                null(),
                &raw const key,
                &raw const value,
                1,
                &raw const ffi::kCFTypeDictionaryKeyCallBacks,
                &raw const ffi::kCFTypeDictionaryValueCallBacks,
            )
        })
    }

    fn pixel_format(code: u32) -> io::Result<Self> {
        Self::dictionary(
            unsafe { ffi::kCVPixelBufferPixelFormatTypeKey },
            Self::number(code.cast_signed())?.0,
        )
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { ffi::CFRelease(self.0) }
    }
}

struct Picture {
    data: Vec<u8>,
    idr: bool,
}

type Output = Mutex<Option<io::Result<Picture>>>;

pub(in crate::grpc) struct Encoder {
    session: Owned,
    output: Arc<Output>,
    force: Owned,
    width: usize,
    height: usize,
    first: bool,
}

impl Encoder {
    pub(in crate::grpc) fn new(width: u32, height: u32) -> io::Result<Self> {
        let dimension = |size: u32| {
            i32::try_from(size)
                .ok()
                .filter(|s| *s > 0 && s % 2 == 0)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid H.264 dimensions")
                })
        };
        let (w, h) = (dimension(width)?, dimension(height)?);
        let output = Arc::new(Output::default());
        let attributes = Owned::pixel_format(BGRA)?;
        unsafe {
            let force = Owned::dictionary(
                ffi::kVTEncodeFrameOptionKey_ForceKeyFrame,
                ffi::kCFBooleanTrue,
            )?;
            let session = Owned::create("create H.264 encoder", |out| {
                ffi::VTCompressionSessionCreate(
                    null(),
                    w,
                    h,
                    u32::from_be_bytes(*b"avc1"),
                    null(),
                    attributes.0,
                    null(),
                    compressed,
                    Arc::as_ptr(&output).cast_mut().cast(),
                    out,
                )
            })?;
            let encoder = Self {
                session,
                output,
                force,
                width: width as usize,
                height: height as usize,
                first: true,
            };
            let set = |key, value| {
                check(
                    "configure H.264 encoder",
                    ffi::VTSessionSetProperty(encoder.session.0, key, value),
                )
            };
            set(ffi::kVTCompressionPropertyKey_RealTime, ffi::kCFBooleanTrue)?;
            set(
                ffi::kVTCompressionPropertyKey_AllowFrameReordering,
                ffi::kCFBooleanFalse,
            )?;
            set(
                ffi::kVTCompressionPropertyKey_ProfileLevel,
                ffi::kVTProfileLevel_H264_Baseline_AutoLevel,
            )?;
            set(
                ffi::kVTCompressionPropertyKey_ExpectedFrameRate,
                Owned::number(30)?.0,
            )?;
            set(
                ffi::kVTCompressionPropertyKey_MaxKeyFrameInterval,
                Owned::number(60)?.0,
            )?;
            set(
                ffi::kVTCompressionPropertyKey_AverageBitRate,
                Owned::number(6_000_000)?.0,
            )?;
            check(
                "prepare H.264 encoder",
                ffi::VTCompressionSessionPrepareToEncodeFrames(encoder.session.0),
            )?;
            Ok(encoder)
        }
    }

    fn pixels(&self, rgba: &[u8]) -> io::Result<Owned> {
        let row = self.width * 4;
        if row * self.height != rgba.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "incorrect RGBA frame size",
            ));
        }
        unsafe {
            let pool = ffi::VTCompressionSessionGetPixelBufferPool(self.session.0);
            if pool.is_null() {
                return Err(io::Error::other("missing VideoToolbox pixel buffer pool"));
            }
            let buffer = Owned::create("allocate video frame", |out| {
                ffi::CVPixelBufferPoolCreatePixelBuffer(null(), pool, out)
            })?;
            let pixel = buffer.0;
            let stride = ffi::CVPixelBufferGetBytesPerRow(pixel);
            if ffi::CVPixelBufferGetPixelFormatType(pixel) != BGRA
                || ffi::CVPixelBufferGetWidth(pixel) != self.width
                || ffi::CVPixelBufferGetHeight(pixel) != self.height
                || stride < row
            {
                return Err(io::Error::other("unexpected VideoToolbox pixel layout"));
            }
            check(
                "lock video frame",
                ffi::CVPixelBufferLockBaseAddress(pixel, 0),
            )?;
            let dst = ffi::CVPixelBufferGetBaseAddress(pixel);
            let result = if dst.is_null() {
                Err(io::Error::other("missing video frame storage"))
            } else {
                let src = ffi::Image {
                    data: rgba.as_ptr().cast_mut(),
                    height: self.height,
                    width: self.width,
                    row_bytes: row,
                };
                let target = ffi::Image {
                    data: dst,
                    row_bytes: stride,
                    ..src
                };
                let status = ffi::vImagePermuteChannels_ARGB8888(
                    &raw const src,
                    &raw const target,
                    [2, 1, 0, 3].as_ptr(),
                    0,
                );
                if status == 0 {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "RGBA conversion failed ({status})"
                    )))
                }
            };
            check(
                "unlock video frame",
                ffi::CVPixelBufferUnlockBaseAddress(pixel, 0),
            )?;
            result?;
            Ok(buffer)
        }
    }

    pub(in crate::grpc) fn encode(
        &mut self,
        rgba: &[u8],
        pts_us: u64,
        force_idr: bool,
    ) -> io::Result<Vec<Encoded>> {
        let timestamp = i64::try_from(pts_us).map_err(io::Error::other)?;
        let pixels = self.pixels(rgba)?;
        let force = self.first || force_idr;
        let props = if force { self.force.0 } else { null() };
        unsafe {
            let pts = ffi::CMTimeMake(timestamp, 1_000_000);
            check(
                "encode H.264 frame",
                ffi::VTCompressionSessionEncodeFrame(
                    self.session.0,
                    pixels.0,
                    pts,
                    ffi::CMTimeMake(1, 30),
                    props,
                    null_mut(),
                    null_mut(),
                ),
            )?;
            check(
                "complete H.264 frame",
                ffi::VTCompressionSessionCompleteFrames(self.session.0, pts),
            )?;
        }
        let picture = self
            .output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| io::Error::other("no encoded frame"))??;
        if force && !picture.idr {
            return Err(io::Error::other(
                "VideoToolbox did not produce the requested IDR",
            ));
        }
        self.first = false;
        Ok(vec![Encoded {
            data: picture.data,
            pts_us,
        }])
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { ffi::VTCompressionSessionInvalidate(self.session.0) }
    }
}

unsafe extern "C" fn compressed(context: Context, _: Context, status: i32, _: u32, sample: Ref) {
    let output = unsafe { &*context.cast::<Output>() };
    let result = check("H.264 compression", status).and_then(|()| {
        if sample.is_null() {
            return Err(io::Error::other("VideoToolbox dropped a frame"));
        }
        unsafe { annex_b(sample) }
    });
    *output
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
}

unsafe fn annex_b(sample: Ref) -> io::Result<Picture> {
    let format = unsafe { ffi::CMSampleBufferGetFormatDescription(sample) };
    let block = unsafe { ffi::CMSampleBufferGetDataBuffer(sample) };
    if format.is_null() || block.is_null() {
        return Err(io::Error::other("missing H.264 sample data"));
    }
    let mut sets = 0;
    let mut prefix = 0;
    check("read H.264 format", unsafe {
        ffi::CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format,
            0,
            null_mut(),
            null_mut(),
            &raw mut sets,
            &raw mut prefix,
        )
    })?;
    let mut bytes = vec![0; unsafe { ffi::CMBlockBufferGetDataLength(block) }];
    check("copy H.264 sample", unsafe {
        ffi::CMBlockBufferCopyDataBytes(block, 0, bytes.len(), bytes.as_mut_ptr())
    })?;
    let units = split_avcc(&bytes, prefix)?;
    let idr = units.iter().any(|unit| unit[0] & 31 == 5);
    let mut data = Vec::with_capacity(bytes.len() + 128);
    if idr {
        for i in 0..sets {
            let mut ptr = null();
            let mut len = 0;
            check("read H.264 parameter set", unsafe {
                ffi::CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format,
                    i,
                    &raw mut ptr,
                    &raw mut len,
                    null_mut(),
                    null_mut(),
                )
            })?;
            if ptr.is_null() || len == 0 {
                return Err(io::Error::other("empty H.264 parameter set"));
            }
            data.extend_from_slice(START_CODE);
            data.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr, len) });
        }
    }
    for unit in units {
        data.extend_from_slice(START_CODE);
        data.extend_from_slice(unit);
    }
    Ok(Picture { data, idr })
}

fn split_avcc(mut bytes: &[u8], prefix: i32) -> io::Result<Vec<&[u8]>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid H.264 sample");
    if !matches!(prefix, 1 | 2 | 4) || bytes.is_empty() {
        return Err(invalid());
    }
    let mut units = Vec::new();
    while !bytes.is_empty() {
        let (header, rest) = bytes
            .split_at_checked(usize::try_from(prefix).map_err(|_| invalid())?)
            .ok_or_else(invalid)?;
        let len = header
            .iter()
            .fold(0_usize, |v, b| (v << 8) | usize::from(*b));
        let (unit, next) = rest.split_at_checked(len).ok_or_else(invalid)?;
        if unit.is_empty() {
            return Err(invalid());
        }
        units.push(unit);
        bytes = next;
    }
    Ok(units)
}
