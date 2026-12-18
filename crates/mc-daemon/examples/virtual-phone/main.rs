//! Loopback virtual phone for testing the native casting client.
mod adb;
#[cfg(target_os = "macos")]
mod bonjour;
mod control;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod grpc;
mod input;
mod wfd;

use std::io;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use mc_proto::did::DidShort;
use sha2::{Digest, Sha256};

const TICK: Duration = Duration::from_millis(3);
const FRAMES: [&[u8]; 2] = [
    include_bytes!("fixture/a.h264"),
    include_bytes!("fixture/b.h264"),
];

enum Media {
    Video {
        annex_b: Vec<u8>,
        pts: u64,
    },
    #[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
    Audio {
        pcm: Vec<u8>,
        pts: u64,
    },
}

trait Source {
    fn audio(&self) -> bool {
        false
    }

    fn size(&self) -> (u32, u32);
    fn start(&mut self, audio: bool) -> io::Result<()>;
    fn poll(&mut self, pts: u64) -> io::Result<Option<Media>>;
    fn keyframe(&mut self);
    fn input(&mut self, event: input::Event);
    fn stop(&mut self);
}

#[derive(Default)]
struct Fixture {
    frame: usize,
    next: Option<Instant>,
    events: usize,
}

impl Source for Fixture {
    fn size(&self) -> (u32, u32) {
        (240, 432)
    }

    fn start(&mut self, _audio: bool) -> io::Result<()> {
        self.frame = 0;
        self.keyframe();
        Ok(())
    }

    fn poll(&mut self, pts: u64) -> io::Result<Option<Media>> {
        if self.next.is_some_and(|next| next > Instant::now()) {
            return Ok(None);
        }
        let picture = FRAMES[self.frame].to_vec();
        self.frame = (self.frame + 1) % FRAMES.len();
        self.next = Some(Instant::now() + Duration::from_millis(500));
        Ok(Some(Media::Video {
            annex_b: picture,
            pts,
        }))
    }

    fn keyframe(&mut self) {
        self.next = None;
    }
    fn input(&mut self, _event: input::Event) {
        self.events += 1;
        self.keyframe();
    }
    fn stop(&mut self) {
        self.next = None;
    }
}

struct Phone<S: Source> {
    control: control::Server,
    wfd: wfd::Server,
    source: S,
    opened: Option<Instant>,
    playing: Option<Instant>,
}

impl<S: Source> Phone<S> {
    fn bind(did: DidShort, name: &str, source: S) -> io::Result<Self> {
        Ok(Self {
            control: control::Server::bind(did, name)?,
            wfd: Self::listener(source.audio())?,
            source,
            opened: None,
            playing: None,
        })
    }

    fn listener(audio: bool) -> io::Result<wfd::Server> {
        if audio {
            wfd::Server::bind_with_audio(true)
        } else {
            wfd::Server::bind()
        }
    }

    fn shutdown(&mut self) {
        self.control.disconnect();
        self.wfd.disconnect();
        self.source.stop();
        self.opened = None;
        self.playing = None;
    }

    fn close(&mut self) -> io::Result<()> {
        self.shutdown();
        self.wfd = Self::listener(self.source.audio())?;
        Ok(())
    }

    fn tick(&mut self) -> io::Result<()> {
        let size = self.source.size();
        for event in self.control.poll(self.wfd.port(), size)? {
            match event {
                control::Event::Open => self.opened = Some(Instant::now()),
                control::Event::Input(kind, body) => {
                    if let Some(input) = input::decode(kind, &body, size) {
                        self.source.input(input);
                    }
                }
                control::Event::Close => self.close()?,
            }
        }
        if let Some(opened) = self.opened {
            if self.playing.is_none() && opened.elapsed() >= Duration::from_secs(12) {
                self.close()?;
            } else if let Err(error) = self.video() {
                self.close()?;
                eprintln!("mirror session ended: {error}");
            }
        }
        Ok(())
    }

    fn video(&mut self) -> io::Result<()> {
        for event in self.wfd.poll()? {
            match event {
                wfd::Event::Play => {
                    self.source.start(self.wfd.audio_enabled())?;
                    self.playing = Some(Instant::now());
                }
                wfd::Event::Keyframe => self.source.keyframe(),
                wfd::Event::Close => self.close()?,
            }
        }
        if let Some(start) = self.playing {
            let pts = u64::try_from(start.elapsed().as_micros() * 9 / 100).unwrap_or(u64::MAX);
            match self.source.poll(pts)? {
                Some(Media::Video { annex_b, pts }) => self.wfd.send(&annex_b, pts)?,
                Some(Media::Audio { pcm, pts }) => self.wfd.send_audio(&pcm, pts)?,
                None => {}
            }
        }
        Ok(())
    }
}

impl<S: Source> Drop for Phone<S> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn identity(id: &str) -> DidShort {
    let digest = Sha256::digest(format!("mi-connect-lite/virtual-phone/{id}"));
    DidShort::from_bytes([digest[0], digest[1], digest[2], digest[3]])
}

fn display(did: DidShort, name: &str, port: u16) {
    let endpoint = format!("127.0.0.1:{port}");
    println!("{} {name} {endpoint}", did.to_text());
    println!("mcl native-mirror --no-account --to {endpoint}");
    #[cfg(target_os = "macos")]
    println!("MiConnectMirror --no-account --target {endpoint}");
}

fn serve(source: impl Source, id: &str, name: &str, publish: bool) -> io::Result<()> {
    let stop = mc_daemon::install_signal_flag().map_err(io::Error::other)?;
    let did = identity(id);
    let mut phone = Phone::bind(did, name, source)?;
    let port = phone.control.local_addr()?.port();
    #[cfg(target_os = "macos")]
    let _registration = publish
        .then(|| bonjour::Registration::start(did, name, port))
        .transpose()?;
    #[cfg(not(target_os = "macos"))]
    if publish {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Bonjour requires macOS",
        ));
    }
    display(did, name, port);
    while !stop.load(Ordering::Relaxed) {
        phone.tick()?;
        thread::sleep(TICK);
    }
    Ok(())
}

const USAGE: &str = "usage: virtual-phone (--fixture | --grpc emulator-PORT | --adb emulator-PORT) [--bonjour]\n       virtual-phone --discover (macOS only)\n       --grpc requires macOS or Windows and an authorized running AVD";

fn main() -> io::Result<()> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    let publish = args.last().is_some_and(|arg| arg == "--bonjour");
    if publish {
        args.pop();
    }
    match args.as_slice() {
        [arg] if arg == "--fixture" => serve(Fixture::default(), "fixture", "Test Phone", publish),
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        [arg, serial] if arg == "--grpc" => {
            let device = grpc::Device::new(serial)?;
            let id = format!("avd/{}", device.avd_name());
            serve(device, &id, "Android Emulator", publish)
        }
        [arg, serial] if arg == "--adb" => {
            let device = adb::Device::new(serial)?;
            let id = format!("avd/{}", device.avd_name());
            serve(device, &id, "Android Emulator", publish)
        }
        #[cfg(target_os = "macos")]
        [arg] if arg == "--discover" && !publish => {
            for (did, name, port) in bonjour::discover()? {
                display(did, &name, port);
            }
            Ok(())
        }
        [arg] if arg == "--help" || arg == "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    }
}

#[cfg(test)]
mod tests;
