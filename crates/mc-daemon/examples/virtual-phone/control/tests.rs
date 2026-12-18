use super::*;
use mc_daemon::native_mirror::{MirrorController, MirrorOptions, MirrorStateEvent};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

fn server() -> Server {
    Server::bind(DidShort::parse("AABBCCDD").unwrap(), "Virtual Phone").unwrap()
}

fn start_client(phone: &mut Server) -> Result<Link> {
    let hello = Hello {
        role: 1,
        body_field: 3,
        device: DeviceInfo {
            device_id: "BBAA1122".into(),
            account_hash: "0000".into(),
            ..DeviceInfo::default()
        },
        ..Hello::default()
    };
    let mut client = Link::bind()?;
    client.peer = Some(phone.local_addr()?);
    client.send(&hello.to_bytes(), 0)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        phone.poll(9000, (360, 640))?;
        if matches!(phone.stage, Stage::Offer) {
            return Ok(client);
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn incomplete_setup_expires_and_releases_the_listener() -> Result<()> {
    let mut phone = server();
    let addr = phone.local_addr()?;
    assert!(addr.ip().is_loopback());
    let mut client = start_client(&mut phone)?;
    let _visitor = start_client(&mut phone)?;
    assert_eq!(phone.primary.peer, Some(client.socket.local_addr()?));
    client.send(&Endpoint::keepalive_envelope(&Endpoint::build_ping(23)), 1)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        phone.poll(9000, (360, 640))?;
        let received = client.receive(mc_daemon::link_tick(phone.started), |_| false)?;
        if let Some(reply) = received.iter().find_map(|m| {
            m.keepalive_body()
                .filter(|body| mc_transport::endpoint::keepalive_variant(body) == Some(5))
        }) {
            assert_eq!(reply, Endpoint::build_pong_v5(1, 23));
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    phone.setup_started -= SETUP_TIMEOUT;
    assert!(phone.poll(9000, (360, 640))?.is_empty());
    assert_eq!(phone.primary.peer, None);
    assert_eq!(phone.local_addr()?, addr);
    let mut next = start_client(&mut phone)?;
    assert_eq!(phone.primary.peer, Some(next.socket.local_addr()?));
    next.send(
        &announce::build_service_offer(wire::SERVICE_MIRROR_SYNERGY, 3),
        1,
    )?;
    while phone.primary.peer.is_some() {
        assert!(phone.poll(9000, (360, 640))?.is_empty());
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

#[test]
fn mirror_controller_tracks_rotation_and_expired_control_closes_once() -> Result<()> {
    let mut phone = server();
    let wfd = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = wfd.local_addr()?.port();
    let options = MirrorOptions {
        identity: DidShort::parse("BBAA1122")?,
        name: "Client".into(),
        peer: phone.local_addr()?,
        identity_bundle: None,
        width: 360,
        height: 640,
        duration: None,
        trust_rsa_pub_pkcs1: None,
        touch_id_available: false,
        inbox_dir: None,
        on_file_received: None,
    };
    let (tx, rx) = mpsc::channel();
    let mut client = MirrorController::start(
        options,
        |_| {},
        move |event| {
            if let MirrorStateEvent::Configured {
                width,
                height,
                mirror_port,
                is_landscape,
                ..
            } = event
            {
                let _ = tx.send(((width, height), mirror_port, is_landscape));
            }
        },
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut opens = 0;
    for size in [(360, 640), (640, 360)] {
        loop {
            for event in phone.poll(port, size)? {
                assert!(matches!(event, Event::Open));
                opens += 1;
            }
            if let Ok(config) = rx.try_recv() {
                assert_eq!(config, (size, u32::from(port), size.0 > size.1));
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
    }
    assert_eq!(opens, 1);
    assert!(
        client.send_input(mc_daemon::native_mirror::MirrorInputCommand::Command {
            command_type: wire::CommandType::Back,
            down: true,
        })
    );
    loop {
        if let [Event::Input(kind, payload)] = phone.poll(port, (640, 360))?.as_slice() {
            assert_eq!(*kind, wire::MSG_COMMAND);
            assert_eq!(
                mc_proto::pb::varint(&mc_proto::pb::decode(payload)?, 3),
                Some(1)
            );
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    phone.last_seen -= IDLE_TIMEOUT;
    assert!(matches!(
        phone.poll(port, (640, 360))?.as_slice(),
        [Event::Close]
    ));
    assert!(phone.poll(port, (640, 360))?.is_empty());
    client.stop();
    Ok(())
}
