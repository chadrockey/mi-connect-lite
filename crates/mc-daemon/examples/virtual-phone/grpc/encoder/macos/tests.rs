use super::ffi::*;
use super::*;
use mc_mirror::ts_demux::split_annex_b_nalus;

#[repr(C)]
struct Callback {
    decoded: unsafe extern "C" fn(Context, Context, i32, u32, Ref, Time, Time),
    context: Context,
}

unsafe extern "C" {
    fn CFRetain(object: Ref) -> Ref;
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: Ref,
        count: usize,
        sets: *const *const u8,
        sizes: *const usize,
        prefix: i32,
        out: *mut Ref,
    ) -> i32;
    fn CMBlockBufferCreateWithMemoryBlock(
        allocator: Ref,
        memory: Context,
        length: usize,
        block_allocator: Ref,
        source: Ref,
        offset: usize,
        size: usize,
        flags: u32,
        out: *mut Ref,
    ) -> i32;
    fn CMBlockBufferReplaceDataBytes(
        source: *const u8,
        block: Ref,
        offset: usize,
        size: usize,
    ) -> i32;
    fn CMSampleBufferCreateReady(
        allocator: Ref,
        block: Ref,
        format: Ref,
        count: isize,
        times: isize,
        timing: Ref,
        sizes: isize,
        lengths: *const usize,
        out: *mut Ref,
    ) -> i32;
    fn VTDecompressionSessionCreate(
        allocator: Ref,
        format: Ref,
        spec: Ref,
        attributes: Ref,
        callback: *const Callback,
        out: *mut Ref,
    ) -> i32;
    fn VTDecompressionSessionDecodeFrame(
        decoder: Ref,
        sample: Ref,
        flags: u32,
        frame: Context,
        info: *mut u32,
    ) -> i32;
    fn VTDecompressionSessionInvalidate(session: Ref);
}

unsafe extern "C" fn decoded(
    _: Context,
    frame: Context,
    status: i32,
    _: u32,
    pixel: Ref,
    _: Time,
    _: Time,
) {
    if status == 0 && !pixel.is_null() {
        unsafe { *frame.cast::<Ref>() = CFRetain(pixel) }
    }
}

fn decode_idr(bytes: &[u8]) -> io::Result<Owned> {
    let units = split_annex_b_nalus(bytes);
    assert_eq!(units[0][0] & 31, 7);
    assert_eq!(units[1][0] & 31, 8);
    assert!(units.iter().any(|unit| unit[0] & 31 == 5));
    let sets = [units[0].as_ptr(), units[1].as_ptr()];
    let lengths = [units[0].len(), units[1].len()];
    let mut data = Vec::new();
    for unit in &units[2..] {
        data.extend_from_slice(&u32::try_from(unit.len()).unwrap().to_be_bytes());
        data.extend_from_slice(unit);
    }
    let size = data.len();
    unsafe {
        let format = Owned::create("read SPS/PPS", |out| {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                null(),
                2,
                sets.as_ptr(),
                lengths.as_ptr(),
                4,
                out,
            )
        })?;
        let block = Owned::create("create block", |out| {
            CMBlockBufferCreateWithMemoryBlock(
                null(),
                null_mut(),
                size,
                null(),
                null(),
                0,
                size,
                1,
                out,
            )
        })?;
        check(
            "copy sample",
            CMBlockBufferReplaceDataBytes(data.as_ptr(), block.0, 0, size),
        )?;
        let sample = Owned::create("create sample", |out| {
            CMSampleBufferCreateReady(
                null(),
                block.0,
                format.0,
                1,
                0,
                null(),
                1,
                &raw const size,
                out,
            )
        })?;
        let callback = Callback {
            decoded,
            context: null_mut(),
        };
        let attributes = Owned::pixel_format(BGRA)?;
        let decoder = Owned::create("create decoder", |out| {
            VTDecompressionSessionCreate(
                null(),
                format.0,
                null(),
                attributes.0,
                &raw const callback,
                out,
            )
        })?;
        let mut pixel: Ref = null();
        let status = VTDecompressionSessionDecodeFrame(
            decoder.0,
            sample.0,
            0,
            (&raw mut pixel).cast(),
            null_mut(),
        );
        VTDecompressionSessionInvalidate(decoder.0);
        let buffer = Owned::new(pixel);
        check("decode frame", status)?;
        buffer
    }
}

#[test]
fn native_decoder_reads_first_and_requested_keyframes() -> io::Result<()> {
    let (width, height) = (238, 426);
    let mut rgba = [235, 20, 10, 255].repeat(width * height / 2);
    rgba.extend([10, 20, 235, 255].repeat(width * height / 2));
    let mut encoder = Encoder::new(width.try_into().unwrap(), height.try_into().unwrap())?;
    assert!(encoder.encode(&rgba[..100], 0, false).is_err());
    for index in 0..=4 {
        let pts = 1_700_000_000_000_000 + index * 1_000_000 / 30;
        let frames = encoder.encode(&rgba, pts, index == 4)?;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].pts_us, pts);
        if index == 0 || index == 4 {
            let pixel = decode_idr(&frames[0].data)?;
            unsafe {
                assert_eq!(CVPixelBufferGetWidth(pixel.0), width);
                assert_eq!(CVPixelBufferGetHeight(pixel.0), height);
                assert_eq!(CVPixelBufferGetPixelFormatType(pixel.0), BGRA);
                check(
                    "lock decoder output",
                    CVPixelBufferLockBaseAddress(pixel.0, 1),
                )?;
                let stride = CVPixelBufferGetBytesPerRow(pixel.0);
                let base = CVPixelBufferGetBaseAddress(pixel.0);
                assert!(!base.is_null());
                let top = base.add(stride * height.div_ceil(4));
                let bottom = base.add(stride * (3 * height / 4));
                let colors = [*top, *top.add(2), *bottom, *bottom.add(2)];
                check(
                    "unlock decoder output",
                    CVPixelBufferUnlockBaseAddress(pixel.0, 1),
                )?;
                let [blue_top, red_top, blue_bottom, red_bottom] = colors;
                assert!(
                    blue_top < 60 && red_top > 180 && blue_bottom > 180 && red_bottom < 60,
                    "{colors:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn avcc_uses_reported_prefix_and_rejects_truncation() {
    let expected = vec![&[0x65, 3][..], &[0x41][..]];
    assert_eq!(split_avcc(&[2, 0x65, 3, 1, 0x41], 1).unwrap(), expected);
    assert_eq!(
        split_avcc(&[0, 2, 0x65, 3, 0, 1, 0x41], 2).unwrap(),
        expected
    );
    assert!(split_avcc(&[0, 0, 0, 3, 0x65, 3], 4).is_err());
    assert!(split_avcc(&[0, 0], 2).is_err());
}
