use super::*;
use mc_daemon::native_mirror::{MirrorController, MirrorInputCommand, MirrorOptions};
use mc_mirror::wire::CommandType;
use std::sync::mpsc;

fn client_options(peer: std::net::SocketAddr) -> MirrorOptions {
    MirrorOptions {
        identity: identity("client"),
        name: "Loopback".into(),
        peer,
        identity_bundle: None,
        width: 240,
        height: 432,
        duration: None,
        trust_rsa_pub_pkcs1: None,
        touch_id_available: false,
        inbox_dir: None,
        on_file_received: None,
    }
}

fn pump<S: Source>(phone: &mut Phone<S>, mut ready: impl FnMut(&Phone<S>) -> bool) {
    let until = Instant::now() + Duration::from_secs(8);
    while !ready(phone) {
        assert!(Instant::now() < until, "virtual phone timed out");
        phone.tick().unwrap();
        thread::sleep(TICK);
    }
}

#[test]
fn native_client_streams_controls_and_reconnects_without_an_account() {
    let mut phone = Phone::bind(identity("fixture"), "Test Phone", Fixture::default()).unwrap();
    let addr = phone.control.local_addr().unwrap();
    let old_port = phone.wfd.port();
    drop(std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, old_port)).unwrap());
    phone.close().unwrap();
    assert_ne!(old_port, phone.wfd.port());
    for session in 1..=2 {
        let (tx, rx) = mpsc::channel();
        let mut client = MirrorController::start(
            client_options(addr),
            move |au| {
                let _ = tx.send(au);
            },
            |_| {},
        );
        let mut previous = None;
        for frame in FRAMES {
            pump(&mut phone, |_| {
                let Ok(video) = rx.try_recv() else {
                    return false;
                };
                assert!(video.is_keyframe);
                assert_eq!(video.annex_b.as_slice(), frame);
                assert!(video.pts_90khz > previous);
                previous = video.pts_90khz;
                true
            });
        }
        assert!(client.send_input(MirrorInputCommand::Command {
            command_type: CommandType::Home,
            down: true
        }));
        pump(&mut phone, |p| p.source.events == session);
        client.stop();
        pump(&mut phone, |p| p.opened.is_none());
        assert_eq!(phone.playing, None);
        assert_eq!(phone.control.local_addr().unwrap(), addr);
    }
}

mod avd;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod grpc_avd;
