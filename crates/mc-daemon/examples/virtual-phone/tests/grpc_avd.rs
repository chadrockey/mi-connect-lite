use super::*;
use mc_daemon::native_mirror::MirrorStateEvent;
use mc_mirror::audio::{AudioAccessUnit, AudioCodec};
use mc_mirror::ts_demux::split_annex_b_nalus;
use mc_mirror::wire::{FingerCoord, MouseAction, ProtoFinger, TouchAction};
use std::process::Command;

type Live = Phone<grpc::Device>;

struct Guest(String);

impl Guest {
    fn shell(&self, args: &[&str]) -> String {
        let output = Command::new("adb")
            .args(["-s", &self.0, "shell"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "adb shell failed: {args:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn start(&self, action: &str) {
        let result = self.shell(&["am", "start", "-W", "-a", action]);
        assert!(result.contains("Status: ok"), "cannot launch {action}");
    }

    fn active(&self, package: &str) -> bool {
        self.shell(&["dumpsys", "activity", "activities"])
            .lines()
            .any(|line| line.contains("topResumedActivity") && line.contains(package))
    }

    fn contacts(&self) -> usize {
        self.shell(&["dumpsys", "input"])
            .lines()
            .filter_map(|line| {
                if let Some((_, pointers)) = line.split_once("touchingPointers=[") {
                    return Some(pointers.split_once(']')?.0.matches("Pointer(id=").count());
                }
                line.trim()
                    .strip_prefix("Last Cooked Touch: pointerCount=")?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .max()
            .expect("Android did not report touch state")
    }

    fn preview(&self) {
        const PREFIX: &str = "content://media/internal/audio/media/";
        let uri = std::env::var("MCL_TEST_AUDIO_URI").unwrap_or_else(|_| {
            let tracks = self.shell(&[
                "content",
                "query",
                "--uri",
                "content://media/internal/audio/media",
                "--projection",
                "_id:_display_name",
            ]);
            let id = tracks
                .lines()
                .find(|row| row.contains("_display_name=CetiAlpha.ogg"))
                .and_then(|row| row.split_once("_id=")?.1.split_once(','))
                .expect("choose a bundled sound with MCL_TEST_AUDIO_URI")
                .0;
            format!("{PREFIX}{id}")
        });
        assert!(
            uri.strip_prefix(PREFIX)
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
        );
        let result = self.shell(&[
            "am",
            "start",
            "-W",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            &uri,
            "-t",
            "audio/ogg",
        ]);
        assert!(
            result.contains("Status: ok"),
            "no local Ogg preview activity"
        );
    }
}

struct Rotation<'a>(&'a Guest);

fn rotate(guest: &Guest) -> bool {
    let result = Command::new("adb")
        .args(["-s", &guest.0, "emu", "rotate"])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.starts_with(b"OK"));
    thread::sleep(Duration::from_millis(350));
    result
}

impl Drop for Rotation<'_> {
    fn drop(&mut self) {
        for _ in 0..3 {
            let _ = rotate(self.0);
        }
    }
}

fn observe<T: Send>(phone: &mut Live, action: impl FnOnce() -> T + Send) -> T {
    thread::scope(|scope| {
        let task = scope.spawn(action);
        pump(phone, |_| task.is_finished());
        task.join().unwrap()
    })
}

fn wait_for_guest(phone: &mut Live, check: impl Fn() -> bool + Send, message: &str) {
    observe(phone, move || {
        let limit = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(Instant::now() < limit, "{message}");
            thread::sleep(Duration::from_millis(100));
        }
    });
}

struct Session {
    client: MirrorController,
    video: mpsc::Receiver<Vec<u8>>,
    audio: mpsc::Receiver<AudioAccessUnit>,
    state: mpsc::Receiver<(u32, u32, bool)>,
}

impl Session {
    fn start(phone: &Live) -> Self {
        let (video_tx, video) = mpsc::channel();
        let (audio_tx, audio) = mpsc::channel();
        let (state_tx, state) = mpsc::channel();
        let client = MirrorController::start_with_audio(
            client_options(phone.control.local_addr().unwrap()),
            move |au| {
                if au.is_keyframe {
                    let _ = video_tx.send(au.annex_b);
                }
            },
            move |au| {
                if au
                    .data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|&pair| i16::from_le_bytes(pair).unsigned_abs() > 32)
                {
                    let _ = audio_tx.send(au);
                }
            },
            move |event| {
                if let MirrorStateEvent::Configured {
                    width,
                    height,
                    is_landscape,
                    ..
                } = event
                {
                    let _ = state_tx.send((width, height, is_landscape));
                }
            },
        );
        Self {
            client,
            video,
            audio,
            state,
        }
    }

    fn video_mode(&self, phone: &mut Live, (w, h): (u32, u32), old_sps: &[u8]) -> Vec<u8> {
        let mut configured = false;
        let mut sps = Vec::new();
        pump(phone, |_| {
            configured |= self.state.try_iter().any(|mode| mode == (w, h, w > h));
            for frame in self.video.try_iter() {
                let nals = split_annex_b_nalus(&frame);
                let unit = |kind| *nals.iter().find(|n| n[0] & 31 == kind).unwrap();
                assert!(!unit(8).is_empty() && !unit(5).is_empty());
                if unit(7) != old_sps {
                    sps = unit(7).to_vec();
                }
            }
            configured && !sps.is_empty()
        });
        sps
    }

    fn command(&self, command_type: CommandType) {
        for down in [true, false] {
            assert!(
                self.client
                    .send_input(MirrorInputCommand::Command { command_type, down })
            );
        }
    }

    fn contacts(&self, phone: &mut Live, guest: &Guest) {
        let (w, h) = phone.source.size();
        let point = |index: u32| FingerCoord {
            x: i32::try_from((index + 1) * w / 3).unwrap(),
            y: i32::try_from(h / 10).unwrap(),
            pointer_id: i32::try_from(index).unwrap(),
        };
        let coords = [point(0), point(1)];
        let send = |action, count| {
            let event = ProtoFinger::from_pointers(action, &coords[..count]).unwrap();
            assert!(
                self.client
                    .send_input(MirrorInputCommand::TouchFrame(event))
            );
        };
        assert_eq!(guest.contacts(), 0);
        send(0, 1);
        send(0x105, 2);
        wait_for_guest(
            phone,
            || guest.contacts() == 2,
            "two contacts never arrived",
        );
        send(0x106, 2);
        wait_for_guest(
            phone,
            || guest.contacts() == 1,
            "second contact stayed down",
        );
        send(1, 1);
        wait_for_guest(phone, || guest.contacts() == 0, "contacts stayed down");
    }

    fn disconnect_with_contact(self, phone: &mut Live, guest: &Guest) {
        let (width, height) = phone.source.size();
        let x = i32::try_from(width / 2).unwrap();
        let y = i32::try_from(height / 3).unwrap();
        for action in [MouseAction::Move, MouseAction::WheelBackward] {
            assert!(self.client.send_input(MirrorInputCommand::Mouse {
                action,
                x,
                y,
                scroll_delta: 1,
            }));
        }
        assert!(self.client.send_input(MirrorInputCommand::Touch {
            action: TouchAction::Down,
            x,
            y,
        }));
        wait_for_guest(phone, || guest.contacts() == 1, "no held contact");
        self.stop(phone);
        wait_for_guest(
            phone,
            || guest.contacts() == 0,
            "disconnect left a contact down",
        );
    }

    fn typing(&self, phone: &mut Live, guest: &Guest) {
        observe(phone, || {
            guest.start("android.settings.APP_SEARCH_SETTINGS");
        });
        let edit = |text: &str| {
            guest
                .shell(&["uiautomator dump /dev/stdout | cat"])
                .split("<node ")
                .any(|node| {
                    node.contains("android.widget.EditText")
                        && node.contains("focused=\"true\"")
                        && node.contains(text)
                })
        };
        wait_for_guest(phone, || edit(""), "no focused Settings search field");
        for down in [true, false] {
            assert!(self.client.send_input(MirrorInputCommand::Key {
                code: 29,
                down,
                meta: 0,
                text: String::new(),
            }));
        }
        let query = format!("mcltest{}", mc_daemon::now_millis());
        assert!(self.client.send_input(MirrorInputCommand::Key {
            code: 0,
            down: true,
            meta: 0,
            text: query.clone(),
        }));
        let expected = format!("a{query}");
        wait_for_guest(phone, || edit(&expected), "missing typed key or text");
    }

    fn preview(&self, phone: &mut Live, guest: &Guest) {
        self.audio.try_iter().for_each(drop);
        observe(phone, || guest.preview());
        let mut frames = 0;
        let mut last = None;
        pump(phone, |_| {
            let Ok(au) = self.audio.try_recv() else {
                return false;
            };
            assert_eq!(au.codec, AudioCodec::PcmS16Le);
            assert_eq!((au.sample_rate, au.channels), (48_000, 2));
            assert_eq!(au.frame_count as usize * 4, au.data.len());
            assert!(au.pts_90khz > last);
            last = au.pts_90khz;
            frames += au.frame_count;
            frames >= 4_800
        });
    }

    fn home(&self, phone: &mut Live, guest: &Guest) {
        let launcher = guest.shell(&[
            "cmd",
            "package",
            "resolve-activity",
            "--brief",
            "-a",
            "android.intent.action.MAIN",
            "-c",
            "android.intent.category.HOME",
        ]);
        let package = launcher.lines().last().unwrap().split_once('/').unwrap().0;
        self.command(CommandType::Home);
        wait_for_guest(
            phone,
            || guest.active(package),
            "Home did not reach launcher",
        );
    }

    fn stop(mut self, phone: &mut Live) {
        self.client.stop();
        pump(phone, |p| p.opened.is_none());
        assert!(phone.playing.is_none());
    }
}

#[test]
#[ignore = "requires MCL_TEST_AVD, unlocked disposable portrait emulator, local audio preview and media volume"]
fn live_grpc_video_audio_and_input_across_reconnect() {
    let serial = std::env::var("MCL_TEST_AVD").expect("set MCL_TEST_AVD to emulator-PORT");
    let device = grpc::Device::new(&serial).unwrap();
    let guest = Guest(serial);
    assert_eq!(guest.shell(&["wm", "user-rotation"]).trim(), "free");
    guest.start("android.settings.SETTINGS");
    let (w, h) = device.size();
    assert!(w < h);
    let mut phone = Phone::bind(identity("grpc-avd"), "Test", device).unwrap();
    let first = Session::start(&phone);
    let portrait = first.video_mode(&mut phone, (w, h), &[]);
    assert!(observe(&mut phone, || rotate(&guest)));
    let rotation = Rotation(&guest);
    let landscape = first.video_mode(&mut phone, (h, w), &portrait);
    observe(&mut phone, || drop(rotation));
    wait_for_guest(
        &mut phone,
        || {
            guest
                .shell(&["dumpsys", "display"])
                .contains("mCurrentOrientation=0")
        },
        "emulator did not return to portrait",
    );
    first.video_mode(&mut phone, (w, h), &landscape);
    assert!(guest.active("com.android.settings/"));
    first.contacts(&mut phone, &guest);
    assert!(guest.active("com.android.settings/"));
    first.home(&mut phone, &guest);
    first.stop(&mut phone);

    let second = Session::start(&phone);
    second.video_mode(&mut phone, (w, h), &[]);
    second.preview(&mut phone, &guest);
    second.home(&mut phone, &guest);
    second.typing(&mut phone, &guest);
    second.home(&mut phone, &guest);
    second.disconnect_with_contact(&mut phone, &guest);
}
