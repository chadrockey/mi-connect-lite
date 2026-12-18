mod annex_b;
mod gesture;
mod requests;

use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{Media, Source, input};
use annex_b::Frames;
use requests::{Pending, Requests, Signals};

type Size = (u32, u32);

pub(super) struct Device {
    serial: String,
    avd: String,
    size: Size,
    stream: Option<Stream>,
}

enum Video {
    Reset(Size),
    Data(Vec<u8>),
    Error(io::Error),
}

struct Stream {
    video: Receiver<Video>,
    requests: Requests,
    signals: Arc<Signals>,
    worker: JoinHandle<()>,
    frames: Frames,
    input: gesture::Input,
    last_data: Instant,
}

fn shell(serial: &str) -> Command {
    let mut cmd = Command::new("adb");
    cmd.args(["-s", serial, "shell", "-T", "-n"])
        .stdin(Stdio::null());
    cmd
}

fn query(serial: &str, args: &[&str]) -> io::Result<String> {
    let mut child = shell(serial).args(args).stdout(Stdio::piped()).spawn()?;
    let mut stdout = child.stdout.take().expect("piped command output");
    let reader = thread::spawn(move || {
        let mut result = String::new();
        stdout.read_to_string(&mut result)?;
        Ok::<_, io::Error>(result)
    });
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > Duration::from_secs(4) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "adb timed out"));
        }
        thread::sleep(Duration::from_millis(10));
    };
    let text = reader
        .join()
        .map_err(|_| io::Error::other("adb reader panicked"))??;
    if !status.success() {
        return Err(io::Error::other(format!(
            "adb {serial} exited with {status}"
        )));
    }
    Ok(text)
}

fn display_size(dump: &str) -> Option<Size> {
    let (width, height) = dump
        .split_whitespace()
        .find_map(|word| word.strip_prefix("cur="))?
        .split_once('x')?;
    let size: Size = (width.parse().ok()?, height.parse().ok()?);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

fn dimensions(serial: &str) -> io::Result<Size> {
    display_size(&query(serial, &["dumpsys", "window", "displays"])?)
        .ok_or_else(|| io::Error::other("missing emulator display dimensions"))
}

fn emulator_serial(serial: &str) -> bool {
    serial.strip_prefix("emulator-").is_some_and(|s| {
        s.bytes().all(|c| c.is_ascii_digit()) && s.parse::<u16>().is_ok_and(|port| port != 0)
    })
}

impl Device {
    pub(super) fn new(serial: &str) -> io::Result<Self> {
        if !emulator_serial(serial)
            || (query(serial, &["getprop", "ro.boot.qemu"])?.trim() != "1"
                && query(serial, &["getprop", "ro.kernel.qemu"])?.trim() != "1")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "select a running Android emulator (emulator-PORT)",
            ));
        }
        Ok(Self {
            serial: serial.to_owned(),
            avd: avd_name(serial)?,
            size: dimensions(serial)?,
            stream: None,
        })
    }

    pub(super) fn avd_name(&self) -> &str {
        &self.avd
    }
}

fn avd_name(serial: &str) -> io::Result<String> {
    let value = query(serial, &["getprop", "ro.boot.qemu.avd_name"])?;
    let name = value.trim();
    if name.is_empty() {
        return Err(io::Error::other("emulator did not report its AVD name"));
    }
    Ok(name.to_string())
}

fn require_same_avd(expected: &str, actual: &str) -> io::Result<()> {
    if actual != expected {
        return Err(io::Error::other(
            "a different AVD is now using this emulator port",
        ));
    }
    Ok(())
}

impl Source for Device {
    fn size(&self) -> Size {
        self.size
    }

    fn start(&mut self, _audio: bool) -> io::Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }
        let (output, video) = mpsc::sync_channel(8);
        let (requests, commands) = Requests::channel();
        let signals = Arc::new(Signals::default());
        let worker_signals = Arc::clone(&signals);
        let avd = self.avd.clone();
        let serial = self.serial.clone();
        let worker = thread::Builder::new().spawn(move || {
            if let Err(err) = record(&serial, &avd, &commands, &output, &worker_signals) {
                let _ = output.send(Video::Error(err));
            }
        })?;
        self.stream = Some(Stream {
            video,
            requests,
            signals,
            worker,
            frames: Frames::default(),
            input: gesture::Input::default(),
            last_data: Instant::now(),
        });
        Ok(())
    }

    fn input(&mut self, event: input::Event) {
        if let Some(stream) = &mut self.stream
            && let Some((args, wheel)) = stream.input.command(event, self.size)
        {
            stream.requests.push(self.size, args, wheel);
        }
    }

    fn keyframe(&mut self) {
        if let Some(stream) = &self.stream {
            stream.signals.refresh.store(true, Ordering::Relaxed);
        }
    }

    fn poll(&mut self, pts: u64) -> io::Result<Option<Media>> {
        let Some(stream) = &mut self.stream else {
            return Ok(None);
        };
        for _ in 0..16 {
            if let Some(frame) = stream.frames.next(false) {
                return Ok(Some(Media::Video {
                    annex_b: frame,
                    pts,
                }));
            }
            match stream.video.try_recv() {
                Ok(Video::Reset(size)) => {
                    self.size = size;
                    stream.frames = Frames::default();
                    stream.input = gesture::Input::default();
                }
                Ok(Video::Data(bytes)) => {
                    stream.frames.push(&bytes)?;
                    stream.last_data = Instant::now();
                }
                Ok(Video::Error(err)) => return Err(err),
                Err(TryRecvError::Empty) => {
                    return Ok(stream
                        .frames
                        .next(stream.last_data.elapsed() >= Duration::from_millis(100))
                        .map(|annex_b| Media::Video { annex_b, pts }));
                }
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::other("adb capture stopped"));
                }
            }
        }
        Ok(None)
    }

    fn stop(&mut self) {
        if let Some(stream) = self.stream.take() {
            stream.signals.stopped.store(true, Ordering::Relaxed);
            drop(stream.video);
            drop(stream.requests);
            let _ = stream.worker.join();
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.stop();
    }
}

fn record(
    serial: &str,
    avd: &str,
    requests: &Receiver<Pending>,
    video: &SyncSender<Video>,
    signals: &Signals,
) -> io::Result<()> {
    let stop = &signals.stopped;
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    let mut size = dimensions(serial)?;
    while !stop.load(Ordering::Relaxed) {
        require_same_avd(avd, &avd_name(serial)?)?;
        if stop.load(Ordering::Relaxed) || video.send(Video::Reset(size)).is_err() {
            break;
        }
        signals.refresh.store(false, Ordering::Relaxed);
        let mut recorder = shell(serial)
            .args([
                "exec",
                "screenrecord",
                "--output-format=h264",
                "--bit-rate",
                "6000000",
                "--size",
                &format!("{}x{}", size.0, size.1),
                "-",
            ])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdout = recorder.stdout.take().expect("piped screenrecord output");
        let sender = video.clone();
        let reader = thread::spawn(move || {
            let mut buf = [0; 16 * 1024];
            loop {
                let count = stdout.read(&mut buf)?;
                if count == 0 || sender.send(Video::Data(buf[..count].to_vec())).is_err() {
                    return Ok::<_, io::Error>(());
                }
            }
        });
        let started = Instant::now();
        let mut checked = started;
        while !stop.load(Ordering::Relaxed) && !reader.is_finished() {
            if signals.refresh.load(Ordering::Relaxed)
                && started.elapsed() >= Duration::from_secs(1)
            {
                break;
            }
            if checked.elapsed() >= Duration::from_millis(500) {
                checked = Instant::now();
                if let Ok(current) = dimensions(serial)
                    && size != current
                {
                    size = current;
                    break;
                }
            }
            if stop.load(Ordering::Relaxed) || reader.is_finished() {
                break;
            }
            match requests.recv_timeout(Duration::from_millis(40)) {
                Ok(pending) => {
                    let Some(args) = signals.take(&pending, size) else {
                        continue;
                    };
                    let words: Vec<_> = args.iter().map(String::as_str).collect();
                    if let Err(error) = query(serial, &words) {
                        eprintln!("adb input failed for {serial}: {error}");
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
                _ => {}
            }
        }
        let ended = reader.is_finished() && !stop.load(Ordering::Relaxed);
        if !ended {
            let _ = recorder.kill();
        }
        let status = recorder.wait()?;
        reader
            .join()
            .map_err(|_| io::Error::other("adb reader panicked"))??;
        if ended && (!status.success() || started.elapsed() < Duration::from_secs(1)) {
            return Err(io::Error::other(format!(
                "screenrecord exited early ({status})"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_an_avd_reusing_the_original_emulator_port() {
        assert!(require_same_avd("Test", "Test").is_ok());
        assert!(require_same_avd("Test", "Other").is_err());
    }

    #[test]
    fn rejects_unqualified_serials_and_network_targets() {
        assert!(emulator_serial("emulator-5554"));
        for serial in [
            "",
            "ABCD123",
            "127.0.0.1:5555",
            "emulator-",
            "emulator-0",
            "emulator-65536",
            "emulator-5554\n",
        ] {
            assert!(!emulator_serial(serial));
        }
    }

    #[test]
    fn uses_current_logical_display_after_rotation() {
        assert_eq!(
            display_size("init=1080x2400 420dpi cur=2400x1080 app=2400x922"),
            Some((2400, 1080))
        );
        assert_eq!(display_size("init=1080x2400"), None);
        assert_eq!(display_size("cur=0x1080"), None);
    }
}
