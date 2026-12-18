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

#[test]
fn negotiates_only_the_stereo_48khz_mode() {
    assert!(supports_lpcm(
        "wfd_audio_codecs: AAC 00000001 00, LPCM 00000003 00\r\n"
    ));
    for declined in [
        "wfd_audio_codecs: AAC 00000002 00",
        "wfd_audio_codecs: LPCM 00000001 00",
        "wfd_audio_codecs_v2: 0 2 0 0 0",
        "wfd_audio_codecs: none",
        "",
    ] {
        assert!(!supports_lpcm(declined));
    }
    let mut muxer = rtp::Packetizer::default();
    muxer
        .send_audio(&[0; 1920], 0, |_| panic!("audio disabled"))
        .unwrap();
    muxer.enable_audio();
    let error = muxer
        .send_audio(&[0; 3], 0, |_| panic!("unaligned"))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
}

#[test]
fn declined_audio_stays_video_only_and_late_first_idr_is_honored() {
    let mut server = Server::bind_with_audio(true).unwrap();
    let mut tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port())).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let audio = "wfd_audio_codecs: AAC 00000001 00\r\n";
    write!(
        tcp,
        "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\nRTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Length: {}\r\n\r\n{audio}SETUP * RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\nPLAY * RTSP/1.0\r\nCSeq: 3\r\n\r\n",
        audio.len()
    ).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.poll().unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!server.audio_enabled());
    server.send_audio(&[0; 1920], 0).unwrap();
    let peer = server.peer.as_mut().unwrap();
    peer.startup_idr.as_mut().unwrap().1 -= Duration::from_secs(1);
    let mut events = Vec::new();
    let mut raw =
        b"SET_PARAMETER * RTSP/1.0\r\nCSeq: 4\r\nContent-Length: 17\r\n\r\nwfd_idr_request\r\n"
            .to_vec();
    peer.handle(&Message::read(&mut raw).unwrap().unwrap(), &mut events)
        .unwrap();
    assert_eq!(events, [Event::Keyframe]);
    server.disconnect();
    let mut response = String::new();
    tcp.read_to_string(&mut response).unwrap();
    assert!(response.contains("wfd_audio_codecs\r\n"));
    assert!(!response.contains("wfd_audio_codecs:"));
    assert!(!response.contains('$'));
}

#[test]
fn audio_and_video_share_the_rtp_clock_and_preserve_pid_continuity() {
    const WRAP: u64 = 1 << 33;
    let mut muxer = rtp::Packetizer::default();
    muxer.enable_audio();
    let mut packets = Vec::new();
    let mut emit = |packet: &[u8]| {
        packets.push(packet.to_vec());
        Ok(())
    };
    let frame = [0, 0, 0, 1, 0x65, 0xab];
    muxer.send(&frame, WRAP - 900, &mut emit).unwrap();
    muxer
        .send_audio(&[0; 1920 * 3], WRAP - 1800, &mut emit)
        .unwrap();
    muxer.send(&frame, WRAP + 375, &mut emit).unwrap();
    let mut counters = std::collections::BTreeMap::new();
    let mut clocks = Vec::new();
    for (index, packet) in packets.iter().enumerate() {
        let rtp = parse_rtp_packet(packet).unwrap();
        assert_eq!(usize::from(rtp.sequence), index);
        assert!(rtp.payload.len().is_multiple_of(188));
        assert!(rtp.payload.len() <= 7 * 188);
        for ts in rtp.payload.as_chunks::<188>().0 {
            let pid = u16::from_be_bytes([ts[1], ts[2]]) & 0x1fff;
            let counter = counters.entry(pid).or_insert(15_u8);
            if ts[3] & 0x10 != 0 {
                *counter = (*counter + 1) & 15;
            }
            assert_eq!(*counter, ts[3] & 15);
            if pid == 0x101 && ts[3] & 0x20 != 0 && ts[5] & 0x10 != 0 {
                let base = ts[6..12]
                    .iter()
                    .fold(0_u64, |n, b| (n << 8) | u64::from(*b))
                    >> 15;
                clocks.push(base);
            }
            if matches!(pid, 0 | 0x1000) {
                let len = usize::from(ts[7]);
                let mut crc = u32::MAX;
                for byte in &ts[5..8 + len] {
                    crc ^= u32::from(*byte) << 24;
                    for _ in 0..8 {
                        crc = (crc << 1) ^ if crc >> 31 != 0 { 0x04c1_1db7 } else { 0 };
                    }
                }
                assert_eq!(crc, 0);
            }
        }
        assert_eq!(
            rtp.timestamp,
            u32::try_from(clocks.last().unwrap() & 0xffff_ffff).unwrap()
        );
    }
    assert_eq!(clocks, [WRAP - 900, WRAP - 900, WRAP - 900, 0, 375]);
    assert!(counters.contains_key(&0x110));
}

#[test]
fn lpcm_and_silence_continue_during_video_pauses_over_udp_and_tcp() {
    use mc_mirror::audio::AudioCodec;

    let mut server = Server::bind_with_audio(true).unwrap();
    let mut first = include_bytes!("../fixture/a.h264").to_vec();
    first.resize(1_200_000, 0xaa);
    let second = include_bytes!("../fixture/b.h264");
    let mut samples = [0x34, 0x12, 0x67, 0x89].repeat(960);
    samples.resize(5760 * 4, 0);
    for tcp in [false, true] {
        assert!(!server.audio_enabled());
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
        let mut video = Vec::new();
        let mut audio = Vec::new();
        thread::scope(|scope| {
            let client = scope.spawn(|| {
                run_wfd_client_with_refresh(&config, &stop, &refresh, |ev| match ev {
                    WfdEvent::Playing { transport, .. } => {
                        assert_eq!(transport == RtpTransport::TcpInterleaved, tcp);
                    }
                    WfdEvent::Audio(unit) => {
                        audio.push(unit);
                        if audio.len() == 12 {
                            refresh.store(true, Ordering::Relaxed);
                        }
                    }
                    WfdEvent::Video(unit) => {
                        video.push(unit);
                        if video.len() == 2 {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                })
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            'session: while Instant::now() < deadline && !client.is_finished() {
                for event in server.poll().unwrap() {
                    match event {
                        Event::Play => {
                            assert!(server.audio_enabled());
                            server.send(&first, 90_000).unwrap();
                            let mut start = 0;
                            for count in [1007, 1153, 1200, 1200, 1200] {
                                let pts = 90_000 + u64::try_from(start).unwrap() * 15 / 8;
                                server
                                    .send_audio(&samples[start * 4..(start + count) * 4], pts)
                                    .unwrap();
                                start += count;
                            }
                        }
                        Event::Keyframe => server.send(second, 100_800).unwrap(),
                        Event::Close => break 'session,
                    }
                }
                thread::sleep(Duration::from_millis(1));
            }
            stop.store(true, Ordering::Relaxed);
            server.disconnect();
            client.join().unwrap().unwrap();
        });
        assert_eq!(audio.len(), 12);
        for (index, unit) in audio.iter().enumerate() {
            assert_eq!(
                unit.pts_90khz,
                Some(90_000 + 900 * u64::try_from(index).unwrap())
            );
            assert_eq!(unit.codec, AudioCodec::PcmS16Le);
            assert_eq!(
                (unit.sample_rate, unit.channels, unit.frame_count),
                (48_000, 2, 480)
            );
            assert_eq!(unit.data, samples[index * 1920..(index + 1) * 1920]);
        }
        assert_eq!(video.len(), 2);
        assert_eq!(video[0].pts_90khz, audio[0].pts_90khz);
        assert_eq!(video[1].pts_90khz, Some(100_800));
        assert_eq!(video[0].annex_b.len(), first.len());
        assert!(video[0].annex_b == first);
        assert_eq!(video[1].annex_b, second);
    }
}
