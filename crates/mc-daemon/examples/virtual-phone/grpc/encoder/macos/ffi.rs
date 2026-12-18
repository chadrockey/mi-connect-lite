use std::ffi::c_void;

pub(super) type Ref = *const c_void;
pub(super) type Context = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Time {
    value: i64,
    scale: i32,
    flags: u32,
    epoch: i64,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub(super) static kCFBooleanTrue: Ref;
    pub(super) static kCFBooleanFalse: Ref;
    pub(super) static kCFTypeDictionaryKeyCallBacks: u8;
    pub(super) static kCFTypeDictionaryValueCallBacks: u8;
    pub(super) fn CFRelease(object: Ref);
    pub(super) fn CFNumberCreate(allocator: Ref, kind: isize, value: *const i32) -> Ref;
    pub(super) fn CFDictionaryCreate(
        allocator: Ref,
        keys: *const Ref,
        values: *const Ref,
        count: isize,
        key_callbacks: *const u8,
        value_callbacks: *const u8,
    ) -> Ref;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    pub(super) static kCVPixelBufferPixelFormatTypeKey: Ref;
    pub(super) fn CVPixelBufferPoolCreatePixelBuffer(
        allocator: Ref,
        pool: Ref,
        out: *mut Ref,
    ) -> i32;
    pub(super) fn CVPixelBufferLockBaseAddress(buffer: Ref, flags: u64) -> i32;
    pub(super) fn CVPixelBufferUnlockBaseAddress(buffer: Ref, flags: u64) -> i32;
    pub(super) fn CVPixelBufferGetBaseAddress(buffer: Ref) -> *mut u8;
    pub(super) fn CVPixelBufferGetBytesPerRow(buffer: Ref) -> usize;
    pub(super) fn CVPixelBufferGetWidth(buffer: Ref) -> usize;
    pub(super) fn CVPixelBufferGetHeight(buffer: Ref) -> usize;
    pub(super) fn CVPixelBufferGetPixelFormatType(buffer: Ref) -> u32;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    pub(super) fn CMTimeMake(value: i64, scale: i32) -> Time;
    pub(super) fn CMSampleBufferGetFormatDescription(sample: Ref) -> Ref;
    pub(super) fn CMSampleBufferGetDataBuffer(sample: Ref) -> Ref;
    pub(super) fn CMBlockBufferGetDataLength(block: Ref) -> usize;
    pub(super) fn CMBlockBufferCopyDataBytes(
        block: Ref,
        offset: usize,
        count: usize,
        destination: *mut u8,
    ) -> i32;
    pub(super) fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        desc: Ref,
        index: usize,
        bytes: *mut *const u8,
        len: *mut usize,
        count: *mut usize,
        prefix_size: *mut i32,
    ) -> i32;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    pub(super) static kVTCompressionPropertyKey_RealTime: Ref;
    pub(super) static kVTCompressionPropertyKey_AllowFrameReordering: Ref;
    pub(super) static kVTCompressionPropertyKey_ProfileLevel: Ref;
    pub(super) static kVTProfileLevel_H264_Baseline_AutoLevel: Ref;
    pub(super) static kVTCompressionPropertyKey_AverageBitRate: Ref;
    pub(super) static kVTCompressionPropertyKey_ExpectedFrameRate: Ref;
    pub(super) static kVTCompressionPropertyKey_MaxKeyFrameInterval: Ref;
    pub(super) static kVTEncodeFrameOptionKey_ForceKeyFrame: Ref;
    pub(super) fn VTCompressionSessionCreate(
        allocator: Ref,
        width: i32,
        height: i32,
        codec: u32,
        specification: Ref,
        attributes: Ref,
        data_allocator: Ref,
        callback: unsafe extern "C" fn(Context, Context, i32, u32, Ref),
        context: Context,
        out: *mut Ref,
    ) -> i32;
    pub(super) fn VTSessionSetProperty(session: Ref, key: Ref, value: Ref) -> i32;
    pub(super) fn VTCompressionSessionPrepareToEncodeFrames(session: Ref) -> i32;
    pub(super) fn VTCompressionSessionGetPixelBufferPool(session: Ref) -> Ref;
    pub(super) fn VTCompressionSessionEncodeFrame(
        session: Ref,
        buffer: Ref,
        pts: Time,
        duration: Time,
        properties: Ref,
        context: Context,
        info: *mut u32,
    ) -> i32;
    pub(super) fn VTCompressionSessionCompleteFrames(session: Ref, through: Time) -> i32;
    pub(super) fn VTCompressionSessionInvalidate(session: Ref);
}

#[repr(C)]
pub(super) struct Image {
    pub(super) data: *mut u8,
    pub(super) height: usize,
    pub(super) width: usize,
    pub(super) row_bytes: usize,
}

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    pub(super) fn vImagePermuteChannels_ARGB8888(
        src: *const Image,
        dst: *const Image,
        order: *const u8,
        flags: u32,
    ) -> isize;
}
