use super::*;
use mc_mirror::ts_demux::{MediaAccessUnit, TsDemuxer, VideoCodec, parse_rtp_packet};
use mc_mirror::wfd_rtsp::{RtpTransport, WfdConfig, WfdEvent, run_wfd_client_with_refresh};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

#[test]
fn packets_preserve_pts_and_flush_the_last_large_picture() {
    let mut muxer = rtp::Packetizer::default();
    let mut receiver = TsDemuxer::new();
    let mut sequence = 0_u16;
    for size in [6, 162, 163, 345, 346, 65_527, 65_528, 100_000] {
        let mut frame = vec![0, 0, 0, 1, 0x41];
        frame.resize(size, 0xaa);
        let pts = 0x1_ffff_ffff + u64::try_from(size).unwrap() - 10;
        let mut media = Vec::new();
        muxer
            .send(&frame, pts, |packet| {
                let parsed = parse_rtp_packet(packet).unwrap();
                assert_eq!(parsed.payload_type, 33);
                assert_eq!(parsed.sequence, sequence);
                sequence = sequence.wrapping_add(1);
                assert!(parsed.payload.len().is_multiple_of(188));
                assert!(packet.len() < 1400);
                media.extend(receiver.push_media_packet(packet));
                Ok(())
            })
            .unwrap();
        let [MediaAccessUnit::Video(video)] = media.as_slice() else {
            panic!("expected one complete picture");
        };
        assert_eq!(video.codec, VideoCodec::H264);
        assert_eq!(video.annex_b, frame);
        assert_eq!(video.pts_90khz, Some(pts & 0x1_ffff_ffff));
        assert!(receiver.flush().is_none());
    }
}

#[test]
fn renegotiates_udp_and_interleaved_tcp_and_handles_refresh() {
    const FIRST: &[u8] = include_bytes!("../fixture/a.h264");
    const SECOND: &[u8] = include_bytes!("../fixture/b.h264");
    let mut server = Server::bind().unwrap();
    for tcp in [false, true] {
        let config = WfdConfig {
            server: (Ipv4Addr::LOCALHOST, server.port()).into(),
            connect_timeout: Duration::from_secs(2),
            prefer_tcp_interleaved: tcp,
            auth_key: None,
            preferred_video_size: None,
            emit_raw_ts: false,
        };
        let stop = AtomicBool::new(false);
        let refresh = AtomicBool::new(false);
        let mut received = Vec::new();
        server = thread::scope(|scope| {
            let client = scope.spawn(|| {
                run_wfd_client_with_refresh(&config, &stop, &refresh, |ev| match ev {
                    WfdEvent::Playing { transport, .. } => {
                        assert_eq!(transport == RtpTransport::TcpInterleaved, tcp);
                    }
                    WfdEvent::Video(video) => {
                        assert!(video.is_keyframe);
                        assert_eq!(
                            video.annex_b,
                            if received.is_empty() { FIRST } else { SECOND }
                        );
                        received.push(video.pts_90khz.unwrap());
                        if received.len() == 1 {
                            refresh.store(true, Ordering::Relaxed);
                        } else {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                })
            });
            let deadline = Instant::now() + Duration::from_secs(4);
            let mut requests = Vec::new();
            while Instant::now() < deadline && !requests.contains(&Event::Close) {
                for event in server.poll().unwrap() {
                    match event {
                        Event::Play => server.send(FIRST, 90_000).unwrap(),
                        Event::Keyframe => server.send(SECOND, 91_500).unwrap(),
                        Event::Close => {}
                    }
                    requests.push(event);
                }
                thread::sleep(Duration::from_millis(1));
            }
            stop.store(true, Ordering::Relaxed);
            server.disconnect();
            client.join().unwrap().unwrap();
            assert_eq!(requests, [Event::Play, Event::Keyframe, Event::Close]);
            server
        });
        assert_eq!(received, [90_000, 91_500]);
    }
}

#[test]
fn partial_messages_do_not_block_server_teardown() {
    let mut server = Server::bind().unwrap();
    let mut tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port())).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    tcp.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\nRTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Length: 4\r\n\r\nxy").unwrap();
    assert_eq!(server.poll().unwrap(), []);
    tcp.write_all(b"zwSETUP * RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\nPLAY * RTSP/1.0\r\nCSeq: 3\r\n\r\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.poll().unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    server.disconnect();
    let mut response = String::new();
    tcp.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("wfd_trigger_method: TEARDOWN\r\n"));
}
