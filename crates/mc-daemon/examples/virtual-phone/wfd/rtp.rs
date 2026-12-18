use std::io;

const PAT: &[u8] = &[
    0, 0, 0xb0, 0x0d, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0, 0x2a, 0xb1, 0x04, 0xb2,
];
const PMT: &[u8] = &[
    0, 2, 0xb0, 0x12, 0, 1, 0xc1, 0, 0, 0xe1, 1, 0xf0, 0, 0x1b, 0xe1, 1, 0xf0, 0, 0x4f, 0xc4, 0x3d,
    0x1b,
];
const TS_SIZE: usize = 188;
const VIDEO_PID: u16 = 0x101;

#[derive(Default)]
pub(super) struct Packetizer {
    sequence: u16,
    tables: u8,
    video: u8,
}

impl Packetizer {
    pub(super) fn send(
        &mut self,
        annex_b: &[u8],
        pts: u64,
        mut emit: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut ts = Vec::with_capacity((annex_b.len().div_ceil(184) + 4) * TS_SIZE);
        for (pid, section) in [(0, PAT), (0x1000, PMT)] {
            let mut packet = header(pid, self.tables, true);
            packet[4..4 + section.len()].copy_from_slice(section);
            ts.extend_from_slice(&packet);
        }
        self.tables = (self.tables + 1) & 15;

        let pts = pts & 0x1_ffff_ffff;
        let encoded = 0x21_0001_0001
            | ((pts >> 30) << 33)
            | (((pts >> 15) & 0x7fff) << 17)
            | ((pts & 0x7fff) << 1);
        let length = u16::try_from(annex_b.len() + 8).unwrap_or(0);
        let mut pes = Vec::with_capacity(annex_b.len() + 14);
        pes.extend_from_slice(&[0, 0, 1, 0xe0]);
        pes.extend_from_slice(&length.to_be_bytes());
        pes.extend_from_slice(&[0x80, 0x80, 5]);
        pes.extend_from_slice(&encoded.to_be_bytes()[3..]);
        pes.extend_from_slice(annex_b);
        self.write_pes(&mut ts, &pes, Some(pts));
        if length == 0 {
            self.write_pes(&mut ts, &[0, 0, 1, 0xe0, 0, 3, 0x80, 0, 0], None);
        }

        let mut packet = [0; 12 + 7 * TS_SIZE];
        packet[..2].copy_from_slice(&[0x80, 33]);
        packet[4..8].copy_from_slice(&pts.to_be_bytes()[4..]);
        packet[8..12].copy_from_slice(&1_u32.to_be_bytes());
        for payload in ts.chunks(7 * TS_SIZE) {
            packet[2..4].copy_from_slice(&self.sequence.to_be_bytes());
            self.sequence = self.sequence.wrapping_add(1);
            packet[12..12 + payload.len()].copy_from_slice(payload);
            emit(&packet[..12 + payload.len()])?;
        }
        Ok(())
    }

    fn write_pes(&mut self, ts: &mut Vec<u8>, mut data: &[u8], mut pts: Option<u64>) {
        let mut first = true;
        while !data.is_empty() {
            let mut packet = header(VIDEO_PID, self.video, first);
            self.video = (self.video + 1) & 15;
            first = false;
            let size = data.len().min(if pts.is_some() { 176 } else { 184 });
            let offset = TS_SIZE - size;
            if offset > 4 {
                packet[3] |= 0x20;
                packet[4] = u8::try_from(offset - 5).unwrap();
                if let Some(clock) = pts.take() {
                    packet[5] = 0x10;
                    packet[6..12].copy_from_slice(&((clock << 15) | 0x7e00).to_be_bytes()[2..]);
                } else if offset > 5 {
                    packet[5] = 0;
                }
            }
            packet[offset..].copy_from_slice(&data[..size]);
            data = &data[size..];
            ts.extend_from_slice(&packet);
        }
    }
}

fn header(pid: u16, counter: u8, start: bool) -> [u8; TS_SIZE] {
    let mut packet = [0xff; TS_SIZE];
    packet[0] = 0x47;
    packet[1..3].copy_from_slice(&(pid | if start { 0x4000 } else { 0 }).to_be_bytes());
    packet[3] = 0x10 | counter;
    packet
}
