use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

mod rtp;

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    Play,
    Keyframe,
    Close,
}

pub(super) struct Server {
    listener: TcpListener,
    port: u16,
    audio: bool,
    peer: Option<Peer>,
}

impl Server {
    pub(super) fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            port: listener.local_addr()?.port(),
            listener,
            audio: false,
            peer: None,
        })
    }

    pub(super) fn bind_with_audio(audio: bool) -> io::Result<Self> {
        Ok(Self {
            audio,
            ..Self::bind()?
        })
    }

    pub(super) fn audio_enabled(&self) -> bool {
        self.peer
            .as_ref()
            .is_some_and(|peer| peer.phase == Phase::Playing && peer.rtp.audio_enabled())
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn poll(&mut self) -> io::Result<Vec<Event>> {
        if self.peer.is_none() {
            match self.listener.accept() {
                Ok((stream, _)) => self.peer = Some(Peer::new(stream, self.audio)?),
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(Vec::new()),
                Err(err) => return Err(err),
            }
        }
        let events = self.peer.as_mut().unwrap().poll()?;
        if events.contains(&Event::Close) {
            self.peer = None;
        }
        Ok(events)
    }

    pub(super) fn send(&mut self, annex_b: &[u8], pts_90k: u64) -> io::Result<()> {
        if let Some(peer) = &mut self.peer
            && peer.phase == Phase::Playing
        {
            peer.send(Media::Video(annex_b), pts_90k)?;
        }
        Ok(())
    }

    pub(super) fn send_audio(&mut self, pcm_le: &[u8], pts_90k: u64) -> io::Result<()> {
        if let Some(peer) = &mut self.peer
            && peer.phase == Phase::Playing
            && peer.rtp.audio_enabled()
        {
            peer.send(Media::Audio(pcm_le), pts_90k)?;
        }
        Ok(())
    }

    pub(super) fn disconnect(&mut self) {
        if let Some(mut peer) = self.peer.take()
            && peer.phase == Phase::Playing
        {
            peer.request("SET_PARAMETER", 4, "wfd_trigger_method: TEARDOWN\r\n");
            let _ = peer.flush();
        }
    }
}

#[derive(Clone, Copy)]
enum Media<'a> {
    Video(&'a [u8]),
    Audio(&'a [u8]),
}

#[derive(PartialEq, Eq)]
enum Phase {
    Options,
    Capabilities,
    Setup,
    Play,
    Playing,
    Closing,
}

struct Peer {
    tcp: TcpStream,
    udp: Option<UdpOutput>,
    incoming: Vec<u8>,
    outgoing: VecDeque<u8>,
    phase: Phase,
    deadline: Instant,
    request_audio: bool,
    startup_idr: Option<(u32, Instant)>,
    rtp: rtp::Packetizer,
}

impl Peer {
    fn new(tcp: TcpStream, request_audio: bool) -> io::Result<Self> {
        tcp.set_nonblocking(true)?;
        tcp.set_nodelay(true)?;
        Ok(Self {
            tcp,
            udp: None,
            incoming: Vec::new(),
            outgoing: VecDeque::from(
                b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\n\r\n".to_vec(),
            ),
            phase: Phase::Options,
            deadline: Instant::now() + Duration::from_secs(10),
            request_audio,
            startup_idr: None,
            rtp: rtp::Packetizer::default(),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        while !self.outgoing.is_empty() {
            match self.tcp.write(self.outgoing.as_slices().0) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => self.outgoing.drain(..n),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            };
        }
        if self.phase == Phase::Playing
            && let Some(udp) = &mut self.udp
        {
            udp.flush()?;
        }
        Ok(())
    }

    fn poll(&mut self) -> io::Result<Vec<Event>> {
        if self.phase != Phase::Playing && Instant::now() >= self.deadline {
            return Ok(vec![Event::Close]);
        }
        let mut events = Vec::new();
        let mut buf = [0; 8192];
        match self.tcp.read(&mut buf) {
            Ok(0) => return Ok(vec![Event::Close]),
            Ok(n) => self.incoming.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            Err(err) => return Err(err),
        }
        while let Some(message) = Message::read(&mut self.incoming)? {
            self.handle(&message, &mut events)?;
            if self.phase == Phase::Closing {
                break;
            }
        }
        self.flush()?;
        if self.phase == Phase::Closing && self.outgoing.is_empty() {
            return Ok(vec![Event::Close]);
        }
        Ok(events)
    }

    fn request(&mut self, method: &str, cseq: u32, body: &str) {
        self.outgoing.extend(format!(
            "{method} rtsp://127.0.0.1/wfd1.0 RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        ).bytes());
    }

    fn respond(&mut self, cseq: u32, headers: &str) {
        self.outgoing
            .extend(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{headers}\r\n").bytes());
    }

    fn handle(&mut self, msg: &Message, events: &mut Vec<Event>) -> io::Result<()> {
        match msg.method.as_str() {
            "OPTIONS" => {
                self.respond(
                    msg.cseq,
                    "Public: org.wfa.wfd1.0, SETUP, PLAY, TEARDOWN, SET_PARAMETER\r\n",
                );
                if self.phase == Phase::Options {
                    self.request(
                        "GET_PARAMETER",
                        2,
                        if self.request_audio {
                            "wfd_video_formats\r\nwfd_client_rtp_ports\r\nwfd_audio_codecs\r\n"
                        } else {
                            "wfd_video_formats\r\nwfd_client_rtp_ports\r\n"
                        },
                    );
                    self.phase = Phase::Capabilities;
                }
            }
            "RTSP/1.0" => {
                if self.phase == Phase::Capabilities && msg.cseq == 2 {
                    let addr = self.tcp.local_addr()?;
                    let audio = if self.request_audio && supports_lpcm(&msg.body) {
                        self.rtp.enable_audio();
                        "wfd_audio_codecs: LPCM 00000002 00\r\n"
                    } else {
                        ""
                    };
                    self.request("SET_PARAMETER", 3, &format!(
                        "{audio}wfd_presentation_URL: rtsp://{addr}/wfd1.0/streamid=0 none\r\nwfd_trigger_method: SETUP\r\n"
                    ));
                    self.phase = Phase::Setup;
                }
            }
            "SETUP" if self.phase == Phase::Setup => {
                let transport = &msg.transport;
                let mut headers = format!("Session: 1\r\nTransport: {transport}");
                if transport.starts_with("RTP/AVP/UDP;") {
                    let port = transport
                        .split(';')
                        .find_map(|s| s.trim().strip_prefix("client_port="))
                        .and_then(|s| s.split('-').next()?.parse::<u16>().ok())
                        .filter(|p| *p > 0)
                        .ok_or(ErrorKind::InvalidData)?;
                    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
                    udp.connect((Ipv4Addr::LOCALHOST, port))?;
                    udp.set_nonblocking(true)?;
                    write!(headers, ";server_port={}", udp.local_addr()?.port()).unwrap();
                    self.udp = Some(UdpOutput::new(udp));
                } else if transport != "RTP/AVP/TCP;interleaved=0-1" {
                    return Err(ErrorKind::InvalidData.into());
                }
                headers.push_str("\r\n");
                self.respond(msg.cseq, &headers);
                self.phase = Phase::Play;
            }
            "PLAY" if self.phase == Phase::Play => {
                self.respond(msg.cseq, "Session: 1\r\n");
                self.phase = Phase::Playing;
                self.startup_idr = Some((msg.cseq.wrapping_add(1), Instant::now()));
                events.push(Event::Play);
            }
            "SET_PARAMETER" | "GET_PARAMETER" => {
                self.respond(msg.cseq, "Session: 1\r\n");
                if self.phase == Phase::Playing && msg.body.trim() == "wfd_idr_request" {
                    let automatic = self.startup_idr.take().is_some_and(|(seq, at)| {
                        msg.cseq == seq && at.elapsed() < Duration::from_millis(250)
                    });
                    if !automatic && !events.contains(&Event::Keyframe) {
                        events.push(Event::Keyframe);
                    }
                }
            }
            "TEARDOWN" => {
                self.respond(msg.cseq, "Session: 1\r\n");
                self.phase = Phase::Closing;
                self.deadline = Instant::now() + Duration::from_millis(500);
            }
            _ => return Err(ErrorKind::InvalidData.into()),
        }
        Ok(())
    }

    fn send(&mut self, media: Media<'_>, pts: u64) -> io::Result<()> {
        let emit = |packet: &[u8]| {
            if let Some(udp) = &mut self.udp {
                udp.queue(packet)?;
            } else {
                if self.outgoing.len() > 4 * 1024 * 1024 {
                    return Err(ErrorKind::WouldBlock.into());
                }
                self.outgoing.extend([b'$', 0]);
                self.outgoing
                    .extend(u16::try_from(packet.len()).unwrap().to_be_bytes());
                self.outgoing.extend(packet);
            }
            Ok(())
        };
        match media {
            Media::Video(frame) => self.rtp.send(frame, pts, emit)?,
            Media::Audio(pcm) => self.rtp.send_audio(pcm, pts, emit)?,
        }
        self.flush()
    }
}

fn supports_lpcm(body: &str) -> bool {
    body.lines().any(|line| {
        let Some((key, codecs)) = line.split_once(':') else {
            return false;
        };
        key.trim().eq_ignore_ascii_case("wfd_audio_codecs")
            && codecs.split(',').any(|codec| {
                let mut fields = codec.split_whitespace();
                fields
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case("LPCM"))
                    && fields
                        .next()
                        .and_then(|mask| u32::from_str_radix(mask, 16).ok())
                        .is_some_and(|mask| mask & 2 != 0)
            })
    })
}

struct UdpOutput {
    socket: UdpSocket,
    pending: VecDeque<Vec<u8>>,
    next_burst: Instant,
}

impl UdpOutput {
    fn new(socket: UdpSocket) -> Self {
        Self {
            socket,
            pending: VecDeque::new(),
            next_burst: Instant::now(),
        }
    }

    fn queue(&mut self, packet: &[u8]) -> io::Result<()> {
        if self.pending.len() >= 3072 {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.pending.push_back(packet.to_vec());
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() || Instant::now() < self.next_burst {
            return Ok(());
        }
        // The Windows receiver waits for RTSP before draining up to 64 UDP
        // datagrams. Pace large keyframes across timer ticks so the final
        // video fragments and following audio fit in the receive buffer.
        let (burst, interval_ms) = if cfg!(windows) { (16, 4) } else { (32, 1) };
        for _ in 0..burst {
            let Some(packet) = self.pending.front() else {
                break;
            };
            match self.socket.send(packet) {
                Ok(_) => {
                    self.pending.pop_front();
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }
        self.next_burst = Instant::now() + Duration::from_millis(interval_ms);
        Ok(())
    }
}

struct Message {
    method: String,
    cseq: u32,
    transport: String,
    body: String,
}

impl Message {
    fn read(data: &mut Vec<u8>) -> io::Result<Option<Self>> {
        if data.len() > 64 * 1024 {
            return Err(ErrorKind::InvalidData.into());
        }
        let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
            return Ok(None);
        };
        let header = std::str::from_utf8(&data[..end]).map_err(|_| ErrorKind::InvalidData)?;
        let mut lines = header.lines();
        let method = lines
            .next()
            .and_then(|s| s.split_whitespace().next())
            .ok_or(ErrorKind::InvalidData)?;
        let mut cseq = None;
        let mut transport = "";
        let mut size = 0;
        for line in lines {
            let (key, value) = line.split_once(':').ok_or(ErrorKind::InvalidData)?;
            let value = value.trim();
            if key.eq_ignore_ascii_case("CSeq") {
                cseq = value.parse().ok();
            } else if key.eq_ignore_ascii_case("Transport") {
                transport = value;
            } else if key.eq_ignore_ascii_case("Content-Length") {
                size = value.parse::<u16>().map_err(|_| ErrorKind::InvalidData)?;
            }
        }
        let total = end + 4 + usize::from(size);
        let Some(body) = data.get(end + 4..total) else {
            return Ok(None);
        };
        let message = Self {
            method: method.to_owned(),
            cseq: cseq.ok_or(ErrorKind::InvalidData)?,
            transport: transport.to_owned(),
            body: String::from_utf8_lossy(body).into_owned(),
        };
        data.drain(..total);
        Ok(Some(message))
    }
}
