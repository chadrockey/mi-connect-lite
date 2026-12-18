use std::io;

const PAT: &[u8] = &[
    0, 0, 0xb0, 0x0d, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0, 0x2a, 0xb1, 0x04, 0xb2,
];
const PMT: &[u8] = &[
    0, 2, 0xb0, 0x12, 0, 1, 0xc1, 0, 0, 0xe1, 1, 0xf0, 0, 0x1b, 0xe1, 1, 0xf0, 0, 0x4f, 0xc4, 0x3d,
    0x1b,
];
const PMT_LPCM: &[u8] = &[
    0, 2, 0xb0, 0x1b, 0, 1, 0xc1, 0, 0, 0xe1, 1, 0xf0, 0, 0x1b, 0xe1, 1, 0xf0, 0, 0x83, 0xe1, 0x10,
    0xf0, 4, 0x83, 2, 0x46, 0x2f, 0xa9, 0x33, 0x9b, 0x42,
];
const TS_SIZE: usize = 188;
const VIDEO_PID: u16 = 0x101;
const AUDIO_PID: u16 = 0x110;
const PTS_MASK: u64 = (1 << 33) - 1;
const FRAME_BYTES: usize = 4;
const LPCM_BLOCK: usize = 6 * 80 * FRAME_BYTES;
const LPCM_BLOCK_TICKS: u64 = 900;

#[derive(Default)]
struct Pcm {
    samples: Vec<u8>,
    pts: u64,
}

#[derive(Default)]
pub(super) struct Packetizer {
    sequence: u16,
    tables: u8,
    video: u8,
    audio: u8,
    pcm: Option<Pcm>,
    clock: Option<u64>,
}

impl Packetizer {
    pub(super) fn enable_audio(&mut self) {
        self.pcm = Some(Pcm::default());
    }

    pub(super) fn audio_enabled(&self) -> bool {
        self.pcm.is_some()
    }

    fn advance_clock(&mut self, pts: u64) -> u64 {
        let pts = pts & PTS_MASK;
        let clock = self.clock.get_or_insert(pts);
        if (pts.wrapping_sub(*clock) & PTS_MASK) < 1 << 32 {
            *clock = pts;
        }
        *clock
    }

    fn write_tables(&mut self, ts: &mut Vec<u8>) {
        let pmt = if self.audio_enabled() { PMT_LPCM } else { PMT };
        for (pid, section) in [(0, PAT), (0x1000, pmt)] {
            let mut packet = header(pid, self.tables, true);
            packet[4..4 + section.len()].copy_from_slice(section);
            ts.extend_from_slice(&packet);
        }
        self.tables = (self.tables + 1) & 15;
    }

    pub(super) fn send(
        &mut self,
        annex_b: &[u8],
        pts: u64,
        emit: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut ts = Vec::with_capacity((annex_b.len().div_ceil(184) + 4) * TS_SIZE);
        self.write_tables(&mut ts);
        let clock = self.advance_clock(pts);
        let mut pes = pes_header(0xe0, annex_b.len(), pts);
        pes.extend_from_slice(annex_b);
        write_pes(&mut ts, VIDEO_PID, &mut self.video, &pes, Some(clock));
        if pes[4..6] == [0, 0] {
            write_pes(
                &mut ts,
                VIDEO_PID,
                &mut self.video,
                &[0, 0, 1, 0xe0, 0, 3, 0x80, 0, 0],
                None,
            );
        }
        self.emit(&ts, clock, emit)
    }

    pub(super) fn send_audio(
        &mut self,
        pcm_le: &[u8],
        pts: u64,
        mut emit: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        if !pcm_le.len().is_multiple_of(FRAME_BYTES) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut consumed = 0;
        while consumed < pcm_le.len() {
            let Some(pcm) = &mut self.pcm else {
                return Ok(());
            };
            if consumed == 0 {
                let frames = u64::try_from(pcm.samples.len() / FRAME_BYTES).unwrap();
                let expected = pcm.pts.wrapping_add(frames * 90_000 / 48_000);
                let delta = pts.wrapping_sub(expected) & PTS_MASK;
                let distance = delta.min((PTS_MASK + 1) - delta);
                if pcm.samples.is_empty() || distance > LPCM_BLOCK_TICKS {
                    pcm.samples.clear();
                    pcm.pts = pts;
                }
            }
            let size = (LPCM_BLOCK - pcm.samples.len()).min(pcm_le.len() - consumed);
            pcm.samples
                .extend_from_slice(&pcm_le[consumed..consumed + size]);
            consumed += size;
            if pcm.samples.len() < LPCM_BLOCK {
                break;
            }
            let block_pts = pcm.pts;
            pcm.pts = block_pts.wrapping_add(LPCM_BLOCK_TICKS);
            let mut pes = pes_header(0xbd, LPCM_BLOCK + 4, block_pts);
            pes.extend_from_slice(&[0xa0, 6, 0, 0x11]);
            for &[lo, hi] in pcm.samples.as_chunks::<2>().0 {
                pes.extend_from_slice(&[hi, lo]);
            }
            pcm.samples.clear();

            let mut ts = Vec::with_capacity(14 * TS_SIZE);
            self.write_tables(&mut ts);
            let clock = self.advance_clock(block_pts);
            let mut pcr = header(VIDEO_PID, 0, false);
            pcr[3] = 0x20 | (self.video.wrapping_sub(1) & 15);
            pcr[4] = 183;
            write_pcr(&mut pcr, clock);
            ts.extend_from_slice(&pcr);
            write_pes(&mut ts, AUDIO_PID, &mut self.audio, &pes, None);
            self.emit(&ts, clock, &mut emit)?;
        }
        Ok(())
    }

    fn emit(
        &mut self,
        ts: &[u8],
        clock: u64,
        mut emit: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut packet = [0; 12 + 7 * TS_SIZE];
        packet[..2].copy_from_slice(&[0x80, 33]);
        packet[4..8].copy_from_slice(&clock.to_be_bytes()[4..]);
        packet[8..12].copy_from_slice(&1_u32.to_be_bytes());
        for payload in ts.chunks(7 * TS_SIZE) {
            packet[2..4].copy_from_slice(&self.sequence.to_be_bytes());
            self.sequence = self.sequence.wrapping_add(1);
            packet[12..12 + payload.len()].copy_from_slice(payload);
            emit(&packet[..12 + payload.len()])?;
        }
        Ok(())
    }
}

fn pes_header(stream: u8, size: usize, pts: u64) -> Vec<u8> {
    let pts = pts & PTS_MASK;
    let encoded = 0x21_0001_0001
        | ((pts >> 30) << 33)
        | (((pts >> 15) & 0x7fff) << 17)
        | ((pts & 0x7fff) << 1);
    let length = u16::try_from(size + 8).unwrap_or(0);
    let mut pes = Vec::with_capacity(size + 14);
    pes.extend_from_slice(&[0, 0, 1, stream]);
    pes.extend_from_slice(&length.to_be_bytes());
    pes.extend_from_slice(&[0x80, 0x80, 5]);
    pes.extend_from_slice(&encoded.to_be_bytes()[3..]);
    pes
}

fn write_pes(
    ts: &mut Vec<u8>,
    pid: u16,
    counter: &mut u8,
    mut data: &[u8],
    mut clock: Option<u64>,
) {
    let mut first = true;
    while !data.is_empty() {
        let mut packet = header(pid, *counter, first);
        *counter = (*counter + 1) & 15;
        first = false;
        let size = data.len().min(if clock.is_some() { 176 } else { 184 });
        let offset = TS_SIZE - size;
        if offset > 4 {
            packet[3] |= 0x20;
            packet[4] = u8::try_from(offset - 5).unwrap();
            if let Some(clock) = clock.take() {
                write_pcr(&mut packet, clock);
            } else if offset > 5 {
                packet[5] = 0;
            }
        }
        packet[offset..].copy_from_slice(&data[..size]);
        data = &data[size..];
        ts.extend_from_slice(&packet);
    }
}

fn write_pcr(packet: &mut [u8; TS_SIZE], clock: u64) {
    packet[5] = 0x10;
    packet[6..12].copy_from_slice(&((clock << 15) | 0x7e00).to_be_bytes()[2..]);
}

fn header(pid: u16, counter: u8, start: bool) -> [u8; TS_SIZE] {
    let mut packet = [0xff; TS_SIZE];
    packet[0] = 0x47;
    packet[1..3].copy_from_slice(&(pid | if start { 0x4000 } else { 0 }).to_be_bytes());
    packet[3] = 0x10 | counter;
    packet
}
