use super::*;
use mc_daemon::native_mirror::MirrorStateEvent;
use std::process::Command;

struct Avd(String);

impl Avd {
    fn shell(&self, args: &[&str]) -> String {
        let output = Command::new("adb")
            .args(["-s", &self.0, "shell"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "adb shell failed: {args:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn settings_open(&self) -> bool {
        self.shell(&["dumpsys", "activity", "activities"])
            .lines()
            .any(|line| {
                line.contains("topResumedActivity") && line.contains("com.android.settings/")
            })
    }
}

struct Rotation<'a>(&'a Avd);
impl Drop for Rotation<'_> {
    fn drop(&mut self) {
        let _ = Command::new("adb")
            .args(["-s", &self.0.0, "shell", "wm", "user-rotation", "free"])
            .status();
    }
}

#[test]
#[ignore = "requires MCL_TEST_AVD pointing at an unlocked disposable portrait emulator"]
fn live_video_rotation_and_home() {
    let serial = std::env::var("MCL_TEST_AVD").expect("set MCL_TEST_AVD to emulator-PORT");
    let device = adb::Device::new(&serial).unwrap();
    let avd = Avd(serial);
    assert_eq!(avd.shell(&["wm", "user-rotation"]).trim(), "free");
    avd.shell(&["am", "start", "-W", "-a", "android.settings.SETTINGS"]);
    assert!(avd.settings_open());
    let (width, height) = device.size();
    assert!(width < height);
    let mut phone = Phone::bind(identity("test-avd"), "Test", device).unwrap();
    let (video_tx, video) = mpsc::channel();
    let (state_tx, state) = mpsc::channel();
    let mut client = MirrorController::start(
        client_options(phone.control.local_addr().unwrap()),
        move |au| {
            if au.is_keyframe {
                let _ = video_tx.send(au.annex_b);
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
    let keyframe = |p: &mut Phone<adb::Device>| {
        let mut picture = Vec::new();
        pump(p, |_| {
            if let Ok(bytes) = video.try_recv() {
                picture = bytes;
                return true;
            }
            false
        });
        let nals = mc_mirror::ts_demux::split_annex_b_nalus(&picture);
        for kind in [7, 8, 5] {
            assert!(nals.iter().any(|nal| nal[0] & 31 == kind));
        }
        picture
    };
    let portrait = keyframe(&mut phone);
    assert_eq!(state.try_recv().unwrap(), (width, height, false));
    let rotation = Rotation(&avd);
    avd.shell(&["wm", "user-rotation", "lock", "1"]);
    pump(&mut phone, |_| {
        state.try_recv().ok() == Some((height, width, true))
    });
    assert_ne!(portrait, keyframe(&mut phone));
    drop(rotation);
    pump(&mut phone, |_| {
        state.try_recv().ok() == Some((width, height, false))
    });
    keyframe(&mut phone);
    assert!(avd.settings_open());
    assert!(client.send_input(MirrorInputCommand::Command {
        command_type: CommandType::Home,
        down: true
    }));
    let mut checked = Instant::now();
    pump(&mut phone, |_| {
        if checked.elapsed() < Duration::from_millis(200) {
            return false;
        }
        checked = Instant::now();
        !avd.settings_open()
    });
    client.stop();
    pump(&mut phone, |p| p.opened.is_none());
}
