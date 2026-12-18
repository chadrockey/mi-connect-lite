//! Loopback virtual phone for testing the native casting client.
mod adb;
mod control;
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

trait Source {
    fn size(&self) -> (u32, u32);
    fn start(&mut self) -> io::Result<()>;
    fn poll(&mut self) -> io::Result<Option<Vec<u8>>>;
    fn keyframe(&mut self);
    fn input(&mut self, args: Vec<String>);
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

    fn start(&mut self) -> io::Result<()> {
        self.frame = 0;
        self.keyframe();
        Ok(())
    }

    fn poll(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.next.is_some_and(|next| next > Instant::now()) {
            return Ok(None);
        }
        let picture = FRAMES[self.frame].to_vec();
        self.frame = (self.frame + 1) % FRAMES.len();
        self.next = Some(Instant::now() + Duration::from_millis(500));
        Ok(Some(picture))
    }

    fn keyframe(&mut self) {
        self.next = None;
    }
    fn input(&mut self, _args: Vec<String>) {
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
    input: input::Input,
    opened: Option<Instant>,
    playing: Option<Instant>,
}

impl<S: Source> Phone<S> {
    fn bind(did: DidShort, name: &str, source: S) -> io::Result<Self> {
        Ok(Self {
            control: control::Server::bind(did, name)?,
            wfd: wfd::Server::bind()?,
            source,
            input: input::Input::default(),
            opened: None,
            playing: None,
        })
    }

    fn close(&mut self) {
        self.control.disconnect();
        self.wfd.disconnect();
        self.source.stop();
        self.opened = None;
        self.playing = None;
        self.input = input::Input::default();
    }

    fn tick(&mut self) -> io::Result<()> {
        let size = self.source.size();
        for event in self.control.poll(self.wfd.port(), size)? {
            match event {
                control::Event::Open => self.opened = Some(Instant::now()),
                control::Event::Input(kind, body) => {
                    if let Some(args) = self.input.decode(kind, &body, size) {
                        self.source.input(args);
                    }
                }
                control::Event::Close => self.close(),
            }
        }
        if let Some(opened) = self.opened {
            if self.playing.is_none() && opened.elapsed() >= Duration::from_secs(12) {
                self.close();
            } else if let Err(error) = self.video() {
                self.close();
                eprintln!("video session ended: {error}");
            }
        }
        Ok(())
    }

    fn video(&mut self) -> io::Result<()> {
        for event in self.wfd.poll()? {
            match event {
                wfd::Event::Play => {
                    self.source.start()?;
                    self.playing = Some(Instant::now());
                }
                wfd::Event::Keyframe => self.source.keyframe(),
                wfd::Event::Close => self.close(),
            }
        }
        if let Some(start) = self.playing {
            let size = self.source.size();
            let frame = self.source.poll()?;
            if size != self.source.size() {
                self.input = input::Input::default();
            }
            if let Some(frame) = frame {
                let pts = start.elapsed().as_micros() * 9 / 100;
                self.wfd
                    .send(&frame, u64::try_from(pts).unwrap_or(u64::MAX))?;
            }
        }
        Ok(())
    }
}

impl<S: Source> Drop for Phone<S> {
    fn drop(&mut self) {
        self.close();
    }
}

fn identity(id: &str) -> DidShort {
    let digest = Sha256::digest(format!("mi-connect-lite/virtual-phone/{id}"));
    DidShort::from_bytes([digest[0], digest[1], digest[2], digest[3]])
}

fn serve(source: impl Source, id: &str, name: &str) -> io::Result<()> {
    let stop = mc_daemon::install_signal_flag().map_err(io::Error::other)?;
    let did = identity(id);
    let mut phone = Phone::bind(did, name, source)?;
    let endpoint = phone.control.local_addr()?;
    println!("{} {name} {endpoint}", did.to_text());
    println!("mcl native-mirror --no-account --to {endpoint}");
    while !stop.load(Ordering::Relaxed) {
        phone.tick()?;
        thread::sleep(TICK);
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [arg] if arg == "--fixture" => serve(Fixture::default(), "fixture", "Test Phone"),
        [arg, serial] if arg == "--adb" => {
            let device = adb::Device::new(serial)?;
            let avd = device.avd_name()?;
            serve(device, &format!("avd/{avd}"), "Android Emulator")
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: virtual-phone --fixture | --adb emulator-PORT",
        )),
    }
}

#[cfg(test)]
mod tests;
