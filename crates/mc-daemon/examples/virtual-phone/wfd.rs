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
    peer: Option<Peer>,
}

impl Server {
    pub(super) fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            port: listener.local_addr()?.port(),
            listener,
            peer: None,
        })
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn poll(&mut self) -> io::Result<Vec<Event>> {
        if self.peer.is_none() {
            match self.listener.accept() {
                Ok((stream, _)) => self.peer = Some(Peer::new(stream)?),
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
            peer.send(annex_b, pts_90k)?;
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
    udp: Option<UdpSocket>,
    incoming: Vec<u8>,
    outgoing: VecDeque<u8>,
    phase: Phase,
    deadline: Instant,
    first_idr: bool,
    rtp: rtp::Packetizer,
}

impl Peer {
    fn new(tcp: TcpStream) -> io::Result<Self> {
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
            first_idr: true,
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
                        "wfd_video_formats\r\nwfd_client_rtp_ports\r\n",
                    );
                    self.phase = Phase::Capabilities;
                }
            }
            "RTSP/1.0" => {
                if self.phase == Phase::Capabilities && msg.cseq == 2 {
                    let addr = self.tcp.local_addr()?;
                    self.request("SET_PARAMETER", 3, &format!(
                        "wfd_presentation_URL: rtsp://{addr}/wfd1.0/streamid=0 none\r\nwfd_trigger_method: SETUP\r\n"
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
                    self.udp = Some(udp);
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
                events.push(Event::Play);
            }
            "SET_PARAMETER" | "GET_PARAMETER" => {
                self.respond(msg.cseq, "Session: 1\r\n");
                if self.phase == Phase::Playing && msg.body.trim() == "wfd_idr_request" {
                    if !self.first_idr && !events.contains(&Event::Keyframe) {
                        events.push(Event::Keyframe);
                    }
                    self.first_idr = false;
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

    fn send(&mut self, annex_b: &[u8], pts: u64) -> io::Result<()> {
        if self.outgoing.len() > 4 * 1024 * 1024 {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.rtp.send(annex_b, pts, |packet| {
            if let Some(udp) = &self.udp {
                udp.send(packet)?;
            } else {
                self.outgoing.extend([b'$', 0]);
                self.outgoing
                    .extend(u16::try_from(packet.len()).unwrap().to_be_bytes());
                self.outgoing.extend(packet);
            }
            Ok(())
        })?;
        self.flush()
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
