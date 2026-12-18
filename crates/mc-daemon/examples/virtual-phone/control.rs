use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use mc_identity::logical_crypto::RecordKey;
use mc_identity::socket_crypto::{self, FragmentReassembler};
use mc_mirror::wire::{
    self, ProtoScreenAction, ProtoScreenConfigurationChanged, ScreenActionKind, ScreenConfiguration,
};
use mc_proto::announce::{self, Announcement, FileAuthRequest};
use mc_proto::channel::{
    self, ChannelPayload, DEFAULT_CHANNEL_MTU, PortRequest, SocketNegotiation,
    SocketNegotiationResponse,
};
use mc_proto::did::DidShort;
use mc_proto::discovery::Advert;
use mc_proto::hello::{DeviceInfo, Hello};
use mc_proto::logical::{self, ConnectionRequest};
use mc_transport::endpoint::{Endpoint, Message, keepalive_request_counter};
use mc_transport::link::{Envelope, KIND_ENCRYPTED};
use ring::rand::{SecureRandom as _, SystemRandom};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const CHANNEL: u32 = 1;
const SETUP_TIMEOUT: Duration = Duration::from_secs(12);
const IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const PING_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(super) enum Event {
    Open,
    Input(u8, Vec<u8>),
    Close,
}

struct Link {
    socket: UdpSocket,
    peer: Option<SocketAddr>,
    endpoint: Endpoint,
}

impl Link {
    fn bind() -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            peer: None,
            endpoint: Endpoint::new(),
        })
    }

    fn send(&mut self, bytes: &[u8], now: u32) -> Result<()> {
        let peer = self.peer.ok_or("missing peer")?;
        for packet in self.endpoint.send_datagrams(bytes, now)? {
            self.socket.send_to(&packet, peer)?;
        }
        Ok(())
    }

    fn receive(&mut self, now: u32, accepts: fn(&[u8]) -> bool) -> Result<Vec<Message>> {
        let mut messages = Vec::new();
        let mut buf = [0; 4096];
        for _ in 0..64 {
            let (len, from) = match self.socket.recv_from(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if self.peer.is_none() && e.kind() == io::ErrorKind::ConnectionReset => {
                    continue;
                }
                packet => packet?,
            };
            if let Some(peer) = self.peer {
                if from == peer {
                    messages.extend(self.endpoint.receive(&buf[..len], now)?);
                }
            } else if from.ip().is_loopback() {
                let mut candidate = Endpoint::new();
                if let Ok(first) = candidate.receive(&buf[..len], now)
                    && first.first().is_some_and(|msg| accepts(&msg.bytes))
                {
                    self.peer = Some(from);
                    self.endpoint = candidate;
                    messages.extend(first);
                }
            }
        }
        if let Some(peer) = self.peer {
            for packet in self.endpoint.flush_datagrams(now)? {
                self.socket.send_to(&packet, peer)?;
            }
        }
        Ok(messages)
    }
}

enum Stage {
    Hello,
    Offer,
    Status,
    Key,
    Protected(Box<RecordKey>, Option<PortRequest>),
    Cast(Box<Cast>),
}

pub(super) struct Server {
    primary: Link,
    hello: Hello,
    stage: Stage,
    transaction: u64,
    started: Instant,
    setup_started: Instant,
    last_seen: Instant,
    last_ping: Instant,
}

impl Server {
    pub(super) fn bind(did: DidShort, name: &str) -> io::Result<Self> {
        let primary = Link::bind()?;
        let port = primary.socket.local_addr()?.port();
        let hello = Hello {
            role: 2,
            body_field: 4,
            device: DeviceInfo {
                device_id: did.to_text(),
                marker: 1,
                account_hash: "0000".into(),
                device_type: 1,
                name: name.to_owned(),
                sdk_version: "android".into(),
                hardware: "Android Emulator".into(),
                ..DeviceInfo::default()
            },
            advert: Advert::synthetic(did, [0, 0], name, port)
                .as_bytes()
                .to_vec(),
            ..Hello::default()
        };
        let started = Instant::now();
        Ok(Self {
            primary,
            hello,
            stage: Stage::Hello,
            transaction: 0,
            started,
            setup_started: started,
            last_seen: started,
            last_ping: started,
        })
    }

    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.primary.socket.local_addr()
    }

    pub(super) fn disconnect(&mut self) {
        if let Stage::Cast(cast) = &mut self.stage
            && let Some(screen) = cast.screen.take()
        {
            let _ = cast.configure(
                screen,
                ScreenConfiguration::OnHide,
                0,
                mc_daemon::link_tick(self.started),
            );
        }
        self.primary.endpoint = Endpoint::new();
        self.primary.peer = None;
        self.stage = Stage::Hello;
    }

    pub(super) fn poll(&mut self, wfd_port: u16, size: (u32, u32)) -> io::Result<Vec<Event>> {
        let mut events = Vec::new();
        if let Err(error) = self.advance(wfd_port, size, &mut events) {
            if matches!(&self.stage, Stage::Cast(cast) if cast.screen.is_some()) {
                events.push(Event::Close);
            }
            self.disconnect();
            // Winsock reports an ICMP port-unreachable reply on a later UDP
            // operation after the client exits. Only that session has ended.
            if let Ok(error) = error.downcast::<io::Error>()
                && !matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
                )
            {
                return Err(*error);
            }
        }
        Ok(events)
    }

    fn advance(&mut self, wfd_port: u16, size: (u32, u32), events: &mut Vec<Event>) -> Result<()> {
        let now = mc_daemon::link_tick(self.started);
        let messages = self.primary.receive(now, |bytes| {
            Hello::parse(bytes).is_ok_and(|hello| {
                hello.role == 1
                    && hello.body_field == 3
                    && hello.device.account_hash == "0000"
                    && DidShort::parse(&hello.device.device_id).is_ok()
            })
        })?;
        for msg in &messages {
            self.handle(msg, now)?;
        }
        if let Stage::Cast(cast) = &mut self.stage {
            cast.poll(wfd_port, size, now, events)?;
            if cast.screen.is_some() {
                if self.last_seen.elapsed() >= IDLE_TIMEOUT {
                    return Err("mirror peer timed out".into());
                }
                if self.last_ping.elapsed() >= PING_INTERVAL {
                    let ping = Endpoint::build_ping(self.primary.endpoint.take_counter());
                    self.primary
                        .send(&Endpoint::keepalive_envelope(&ping), now)?;
                    self.last_ping = Instant::now();
                }
                return Ok(());
            }
        }
        if self.primary.peer.is_some() && self.setup_started.elapsed() >= SETUP_TIMEOUT {
            return Err("mirror setup timed out".into());
        }
        Ok(())
    }

    fn handle(&mut self, msg: &Message, now: u32) -> Result<()> {
        self.last_seen = Instant::now();
        if matches!(self.stage, Stage::Hello) {
            self.setup_started = self.last_seen;
            self.last_ping = self.last_seen;
            self.hello.sent_at_ms = mc_daemon::now_millis();
            self.hello.message_id = self.hello.sent_at_ms & u64::from(u32::MAX);
            self.stage = Stage::Offer;
            return self.primary.send(&self.hello.to_bytes(), now);
        }
        if let Some(body) = msg.keepalive_body() {
            if let Some(counter) = keepalive_request_counter(&body) {
                let pong = Endpoint::build_pong_v5(self.primary.endpoint.take_counter(), counter);
                self.primary
                    .send(&Endpoint::keepalive_envelope(&pong), now)?;
            }
            return Ok(());
        }
        let ann = Announcement::parse(&msg.bytes)?;
        let tx = ann.sent_at;
        if !matches!(self.stage, Stage::Offer) && tx != self.transaction {
            return Ok(());
        }
        let reply = match &mut self.stage {
            Stage::Offer
                if ann.category == 5
                    && ann.sequence == 1
                    && ann.names() == [wire::SERVICE_MIRROR_CAST] =>
            {
                self.transaction = tx;
                self.stage = Stage::Status;
                announce::build_offer_ack(tx)
            }
            Stage::Status if matches!(ann.file_auth_request, Some(FileAuthRequest::Status)) => {
                self.stage = Stage::Key;
                announce::build_file_signed_out_response(tx)
            }
            Stage::Key => {
                let Some(FileAuthRequest::Key(peer)) = ann.file_auth_request else {
                    return Err("expected cast key exchange".into());
                };
                let (material, key) = RecordKey::respond(&peer)?;
                self.stage = Stage::Protected(Box::new(key), None);
                announce::build_file_key_response(&material.random, &material.point, tx)
            }
            Stage::Protected(key, port) => {
                let data = key.open(ann.protected_body.as_deref().ok_or("missing cast record")?)?;
                if let Some(request) = port {
                    if logical::response_ack_status(&data)? != 0 {
                        return Err("connection declined".into());
                    }
                    let (cast, response) = Cast::bind(request, key)?;
                    self.stage = Stage::Cast(Box::new(cast));
                    response
                } else {
                    let request = ConnectionRequest::decode(&data)?;
                    if request.service != wire::SERVICE_MIRROR_CAST {
                        return Err("unsupported service".into());
                    }
                    *port = Some(
                        PortRequest::from_user_info(&request.private_data)?
                            .ok_or("missing port request")?,
                    );
                    let response = key.seal(&logical::connection_response(0, &[]))?;
                    announce::wrap_protected(tx, &response)
                }
            }
            Stage::Cast(_) if ann.category == 4 => return Err("disconnected".into()),
            Stage::Cast(_) => return Ok(()),
            _ => return Err("unexpected cast handshake".into()),
        };
        self.primary.send(&reply, now)
    }
}

#[derive(Clone, Copy)]
struct Screen {
    session_id: u64,
    size: (u32, u32),
}

struct Cast {
    link: Link,
    key: RecordKey,
    fragments: FragmentReassembler,
    screen: Option<Screen>,
}

impl Cast {
    fn bind(request: &PortRequest, key: &RecordKey) -> Result<(Self, Vec<u8>)> {
        let link = Link::bind()?;
        let mut random = [0; 32];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| "channel random unavailable")?;
        let response = channel::port_response(
            request.peer_channel,
            CHANNEL,
            link.socket.local_addr()?.port(),
            &random,
        );
        let mut body = vec![1, 1];
        body.extend(key.seal(&response)?);
        Ok((
            Self {
                link,
                key: RecordKey::new(&request.transport_key),
                fragments: FragmentReassembler::new(),
                screen: None,
            },
            Envelope::new(KIND_ENCRYPTED, body).to_vec(),
        ))
    }

    fn poll(
        &mut self,
        wfd_port: u16,
        size: (u32, u32),
        now: u32,
        events: &mut Vec<Event>,
    ) -> Result<()> {
        let mut negotiating = self.link.peer.is_none();
        let incoming = self.link.receive(now, |raw| {
            SocketNegotiation::decode(raw).is_some_and(|n| n.target_channel == CHANNEL)
        })?;
        for msg in incoming {
            if negotiating {
                let response = SocketNegotiationResponse {
                    channel_id: CHANNEL,
                    mtu: DEFAULT_CHANNEL_MTU,
                };
                self.link.send(&response.encode(), now)?;
                negotiating = false;
                continue;
            }
            let data = if msg.bytes.starts_with(&[0x82, 0x58]) {
                let fragment = socket_crypto::open_channel_fragment(&self.key, &msg.bytes)?;
                let Some(bytes) = self.fragments.push(fragment)? else {
                    continue;
                };
                bytes
            } else {
                socket_crypto::open(&self.key, &msg.bytes)?
            };
            let Some(ChannelPayload::Bytes(bytes)) = ChannelPayload::decode(&data) else {
                continue;
            };
            let (kind, body) = wire::decode_envelope(&bytes)?;
            match kind {
                wire::MSG_SCREEN_ACTION => {
                    let action = ProtoScreenAction::decode(body)?;
                    if action.action == ScreenActionKind::OpenMirrorScreen as u32
                        && self.screen.is_none()
                    {
                        let screen = Screen {
                            session_id: action.session_id,
                            size,
                        };
                        self.configure(screen, ScreenConfiguration::OnCreate, wfd_port, now)?;
                        self.screen = Some(screen);
                        events.push(Event::Open);
                    } else if action.action == ScreenActionKind::CloseScreen as u32 {
                        return Err("screen closed".into());
                    }
                }
                wire::MSG_MOUSE | wire::MSG_FINGER | wire::MSG_KEYBOARD | wire::MSG_COMMAND
                    if self.screen.is_some() =>
                {
                    let fields = mc_proto::pb::decode(body)?;
                    let field = |tag| mc_proto::pb::varint(&fields, tag);
                    let matches_screen = if kind == wire::MSG_COMMAND {
                        field(1) == Some(1)
                    } else {
                        field(2) == Some(1) && field(1) == self.screen.map(|s| s.session_id)
                    };
                    if matches_screen {
                        events.push(Event::Input(kind, body.to_vec()));
                    }
                }
                _ => {}
            }
        }
        if let Some(mut screen) = self.screen
            && screen.size != size
        {
            screen.size = size;
            self.configure(screen, ScreenConfiguration::SizeChanged, wfd_port, now)?;
            self.screen = Some(screen);
        }
        Ok(())
    }

    fn configure(
        &mut self,
        screen: Screen,
        kind: ScreenConfiguration,
        port: u16,
        now: u32,
    ) -> Result<()> {
        let (width, height) = screen.size;
        let body = ProtoScreenConfigurationChanged {
            session_id: screen.session_id,
            screen_id: 1,
            configuration: kind as u32,
            width,
            height,
            port: u32::from(port),
            is_landscape: width > height,
            ..ProtoScreenConfigurationChanged::default()
        }
        .encode();
        let frame = ChannelPayload::Bytes(wire::encode_envelope(
            wire::MSG_SCREEN_CONFIG_CHANGED,
            &body,
        ));
        self.link
            .send(&socket_crypto::seal(&self.key, &frame.encode())?, now)
    }
}

#[cfg(test)]
mod tests;
