use super::*;
use ::windows::Win32::Media::MediaFoundation::{
    CMSH264DecoderMFT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_SUBTYPE, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM,
};

#[test]
fn nv12_averages_chroma_in_top_down_blocks() {
    let colors = [
        255, 0, 0, 0, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 0,
    ];
    assert_eq!(nv12(&colors, 2), [82, 144, 41, 235, 128, 128]);
    assert_eq!(
        nv12(&[255, 0, 0, 255].repeat(4), 2),
        [82, 82, 82, 82, 90, 240]
    );
}

fn select_nv12(decoder: &IMFTransform) -> ::windows::core::Result<()> {
    unsafe {
        let mut index = 0;
        loop {
            let media = decoder.GetOutputAvailableType(0, index)?;
            if media.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                return decoder.SetOutputType(0, &media, 0);
            }
            index += 1;
        }
    }
}

fn decode_idr(frame: &Encoded) -> io::Result<Vec<u8>> {
    let nalus = split_annex_b_nalus(&frame.data);
    for kind in [7, 8, 5] {
        assert!(
            nalus.iter().any(|nal| nal[0] & 31 == kind),
            "missing NAL {kind}"
        );
    }
    unsafe {
        let decoder: IMFTransform =
            CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
        let input = media_type(&MFVideoFormat_H264, 320, 240)?;
        decoder.SetInputType(0, &input, 0)?;
        select_nv12(&decoder)?;
        begin(&decoder)?;
        let sample = input_sample(&frame.data, frame.pts_us)?;
        decoder.ProcessInput(0, &sample, 0)?;
        decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
        decoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        loop {
            match output_sample(&decoder) {
                Ok(Some(sample)) => return Ok(read_sample(&sample)?),
                Ok(None) => return Err(io::Error::other("decoder returned no frame")),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => select_nv12(&decoder)?,
                Err(err) => return Err(err.into()),
            }
        }
    }
}

#[test]
fn native_initial_and_forced_keyframes_decode_independently() -> io::Result<()> {
    let mut encoder = Encoder::new(320, 240)?;
    let mut frames = Vec::new();
    let timestamp = |i: u64| 1_000_000 + i * 1_000_000 / 30;
    for i in 0..8 {
        let top = if i < 4 { 0 } else { 255 };
        let mut rgba = vec![top; 320 * 240 * 4];
        rgba[320 * 120 * 4..].fill(255 - top);
        frames.extend(encoder.encode(&rgba, timestamp(i), i == 4)?);
    }
    assert!(frames.len() >= 5);
    for (i, frame) in frames.iter().enumerate() {
        assert_eq!(frame.pts_us, timestamp(i as u64));
    }
    let initial = decode_idr(&frames[0])?;
    let forced = decode_idr(&frames[4])?;
    assert!(initial[320 * 10] < 40 && initial[320 * 200] > 210);
    assert!(forced[320 * 10] > 210 && forced[320 * 200] < 40);
    Ok(())
}
