use std::io;

use mc_mirror::ts_demux::split_annex_b_nalus;

#[derive(Default)]
pub(super) struct Frames {
    bytes: Vec<u8>,
    cursor: usize,
    slice: bool,
    idr: bool,
    headers: Vec<u8>,
}

impl Frames {
    pub(super) fn push(&mut self, data: &[u8]) -> io::Result<()> {
        if self.bytes.len() + data.len() > 8 * 1024 * 1024 {
            return Err(io::Error::other(
                "screenrecord produced no H.264 frame boundary",
            ));
        }
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    pub(super) fn next(&mut self, idle: bool) -> Option<Vec<u8>> {
        while self.cursor + 5 <= self.bytes.len() {
            let pos = self.cursor;
            if self.bytes[pos..pos + 3] != [0, 0, 1] {
                self.cursor += 1;
                continue;
            }
            let kind = self.bytes[pos + 3] & 0x1f;
            let slice = matches!(kind, 1 | 5);
            let first_slice = slice && self.bytes[pos + 4] & 0x80 != 0;
            if self.slice && (first_slice || matches!(kind, 6..=9 | 14..=18)) {
                let prefix = usize::from(pos > 0 && self.bytes[pos - 1] == 0);
                return Some(self.finish(pos - prefix));
            }
            self.slice |= slice;
            self.idr |= kind == 5;
            self.cursor += 4;
        }
        (idle && self.slice).then(|| self.finish(self.bytes.len()))
    }

    fn finish(&mut self, len: usize) -> Vec<u8> {
        self.cursor = 0;
        self.slice = false;
        let tail = self.bytes.split_off(len);
        let frame = std::mem::replace(&mut self.bytes, tail);
        if std::mem::take(&mut self.idr) {
            let mut headers = Vec::new();
            for nal in split_annex_b_nalus(&frame) {
                if matches!(nal[0] & 0x1f, 7 | 8) {
                    headers.extend_from_slice(&[0, 0, 0, 1]);
                    headers.extend_from_slice(nal);
                }
            }
            if headers.is_empty() {
                return [self.headers.as_slice(), &frame].concat();
            }
            self.headers = headers;
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADERS: &[u8] = &[0, 0, 0, 1, 0x67, 0xab, 0, 0, 0, 1, 0x68, 0x12];
    const IDR: &[u8] = &[0, 0, 1, 0x65, 0x80, 0, 0, 3, 1, 0x51];
    const PICTURE: &[u8] = &[0, 0, 0, 1, 0x41, 0x80, 0x24, 0, 0, 1, 0x41, 0x40, 0x52];

    #[test]
    fn joins_fragmented_slices_and_repeats_headers_at_idr() {
        let stream = [HEADERS, IDR, PICTURE, IDR].concat();
        for chunk_size in 1..=stream.len() {
            let mut frames = Frames::default();
            let mut output = vec![];
            for chunk in stream.chunks(chunk_size) {
                frames.push(chunk).unwrap();
                while let Some(frame) = frames.next(false) {
                    output.push(frame);
                }
            }
            output.push(frames.next(true).unwrap());
            assert_eq!(
                output,
                [
                    [HEADERS, IDR].concat(),
                    PICTURE.to_vec(),
                    [HEADERS, IDR].concat()
                ]
            );
            assert!(frames.next(true).is_none());
        }
    }

    #[test]
    fn idle_headers_wait_for_a_picture() {
        let mut frames = Frames::default();
        frames.push(HEADERS).unwrap();
        assert!(frames.next(true).is_none());
        frames.push(IDR).unwrap();
        assert_eq!(frames.next(true).unwrap(), [HEADERS, IDR].concat());
    }
}
