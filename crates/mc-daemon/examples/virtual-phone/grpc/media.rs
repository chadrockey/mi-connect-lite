use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, mpsc, watch};

use super::{
    Output, Screen,
    encoder::Encoder,
    proto::{Image, STEREO},
    rpc::{Client, status},
};
use crate::Media;

const FRAME_PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 30);

#[derive(Clone, Copy)]
pub(super) struct Clock {
    epoch_us: u64,
    start: Instant,
}

impl Clock {
    pub(super) fn new() -> io::Result<Self> {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        Ok(Self {
            epoch_us: epoch.as_micros().try_into().map_err(io::Error::other)?,
            start: Instant::now(),
        })
    }

    fn micros(self, capture: u64) -> u64 {
        let now = u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX);
        capture
            .checked_sub(self.epoch_us)
            .filter(|relative| now.abs_diff(*relative) <= 2_000_000)
            .unwrap_or(now)
    }
}

fn pts(micros: u64) -> u64 {
    micros.saturating_mul(9) / 100
}

impl Screen {
    pub(super) fn from_image(image: &Image) -> io::Result<Option<Self>> {
        let format = image
            .format
            .ok_or_else(|| io::Error::other("emulator omitted display format"))?;
        let (width, height) = (format.width, format.height);
        if (width, height) == (0, 0) && image.pixels.is_empty() {
            return Ok(None);
        }
        let bytes = u64::from(width) * u64::from(height);
        let rotation = format.rotation.unwrap_or_default().value;
        if format.format != 1
            || width == 0
            || height == 0
            || (width | height) & 1 != 0
            || bytes.checked_mul(4) != Some(image.pixels.len() as u64)
            || !(0..=3).contains(&rotation)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected an even-sized RGBA8888 emulator display",
            ));
        }
        Ok(Some(Self {
            size: (width, height),
            rotation,
        }))
    }
}

pub(super) async fn receive(
    mut client: Client,
    frames: watch::Sender<Option<Image>>,
) -> io::Result<()> {
    let mut stream = client.video().await?;
    while let Some(frame) = stream
        .message()
        .await
        .map_err(|e| status("streamScreenshot", &e))?
    {
        frames.send_replace(Some(frame));
    }
    Err(io::Error::other("emulator video stream closed"))
}

pub(super) async fn audio(
    mut client: Client,
    clock: Clock,
    packets: mpsc::Sender<Output>,
) -> io::Result<()> {
    let mut stream = client.audio().await?;
    let mut expected = None;
    while let Some(packet) = stream
        .message()
        .await
        .map_err(|e| status("streamAudio", &e))?
    {
        if packet.format != Some(STEREO) || packet.samples.len() % 4 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected 48 kHz stereo PCM from emulator",
            ));
        }
        if packet.samples.is_empty() {
            continue;
        }
        let captured = pts(clock.micros(packet.timestamp_us));
        let first = audio_start(captured, expected);
        let frames = u64::try_from(packet.samples.len() / 4).map_err(io::Error::other)?;
        expected = Some(first + frames * 90_000 / 48_000);
        let packet = Output::Packet(Media::Audio {
            pcm: packet.samples,
            pts: first,
        });
        if let Err(mpsc::error::TrySendError::Closed(_)) = packets.try_send(packet) {
            return Ok(());
        }
    }
    Err(io::Error::other("emulator audio stream closed"))
}

fn audio_start(captured: u64, expected: Option<u64>) -> u64 {
    expected
        .filter(|t| captured <= t.saturating_add(3600))
        .unwrap_or(captured)
}

pub(super) async fn encode(
    mut frames: watch::Receiver<Option<Image>>,
    display: watch::Sender<Option<Screen>>,
    refresh: &Notify,
    clock: Clock,
    packets: &mpsc::Sender<Output>,
) -> io::Result<()> {
    let mut encoder = None;
    let mut next = tokio::time::Instant::now();
    let mut last = 0;
    loop {
        let forced = tokio::select! {
            changed = frames.changed() => {
                changed.map_err(io::Error::other)?;
                false
            }
            () = refresh.notified() => true,
        };
        tokio::time::sleep_until(next).await;
        let Some(image) = frames.borrow_and_update().clone() else {
            continue;
        };
        let Some(screen) = Screen::from_image(&image)? else {
            if display.borrow().is_some() {
                display.send_replace(None);
            }
            encoder = None;
            continue;
        };
        let resize = Some(screen) != *display.borrow();
        if resize {
            display.send_replace(Some(screen));
            packets
                .send(Output::Screen(screen))
                .await
                .map_err(io::Error::other)?;
            encoder = None;
        }
        if encoder.is_none() {
            encoder = Some(Encoder::new(screen.size.0, screen.size.1)?);
        }
        let encoder = encoder.as_mut().expect("initialized encoder");
        next = tokio::time::Instant::now() + FRAME_PERIOD;
        let at = clock
            .micros(if forced { 0 } else { image.timestamp_us })
            .max(last + 12);
        last = at;
        for picture in encoder.encode(&image.pixels, at, forced)? {
            let packet = Media::Video {
                annex_b: picture.data,
                pts: pts(picture.pts_us),
            };
            packets
                .send(Output::Packet(packet))
                .await
                .map_err(io::Error::other)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grpc::proto::ImageFormat;

    #[test]
    fn capture_times_share_a_clock_even_after_silence() {
        let clock = Clock::new().unwrap();
        assert_eq!(pts(clock.micros(clock.epoch_us + 750_000)), 67_500);
        let mut later = clock;
        later.start -= Duration::from_secs(1);
        assert!(later.micros(1) >= 1_000_000);
        assert_eq!(audio_start(67_504, Some(67_500)), 67_500);
        assert_eq!(audio_start(120_000, Some(67_500)), 120_000);
    }

    #[test]
    fn inactive_display_and_invalid_sizes_are_distinct() {
        let mut image = Image {
            format: Some(ImageFormat::rgba()),
            ..Image::default()
        };
        assert_eq!(Screen::from_image(&image).unwrap(), None);
        image.format.as_mut().unwrap().height = 4;
        assert!(Screen::from_image(&image).is_err());
        image.format.as_mut().unwrap().width = 2;
        image.pixels = vec![0; 32].into();
        assert_eq!(Screen::from_image(&image).unwrap().unwrap().size, (2, 4));
    }

    #[tokio::test]
    async fn static_screen_can_refresh_then_sleep_and_rotate() {
        fn frame((width, height): (u32, u32)) -> Image {
            Image {
                format: Some(ImageFormat {
                    width,
                    height,
                    ..ImageFormat::rgba()
                }),
                pixels: vec![128; (width * height * 4) as usize].into(),
                ..Image::default()
            }
        }
        fn check_idr(output: Output) -> u64 {
            let Output::Packet(Media::Video { annex_b, pts }) = output else {
                panic!("expected a video access unit");
            };
            let nals = mc_mirror::ts_demux::split_annex_b_nalus(&annex_b);
            for kind in [7, 8, 5] {
                assert!(nals.iter().any(|n| n[0] & 31 == kind));
            }
            pts
        }

        let portrait = (240, 320);
        let landscape = (320, 240);
        let (tx, rx) = watch::channel(None);
        let (display, mut screen) = watch::channel(Screen::from_image(&frame(portrait)).unwrap());
        let refresh = Notify::new();
        let (packets, mut output) = mpsc::channel(3);
        let encoder = encode(rx, display, &refresh, Clock::new().unwrap(), &packets);
        let sequence = async {
            tx.send_replace(Some(frame(portrait)));
            let initial = check_idr(output.recv().await.unwrap());
            refresh.notify_one();
            assert!(check_idr(output.recv().await.unwrap()) > initial);
            tx.send_replace(Some(frame((0, 0))));
            screen.changed().await.unwrap();
            assert!(screen.borrow().is_none());
            tx.send_replace(Some(frame(landscape)));
            let Some(Output::Screen(update)) = output.recv().await else {
                panic!("new display must precede the first landscape frame");
            };
            assert_eq!(update.size, landscape);
            check_idr(output.recv().await.unwrap());
        };
        tokio::select! {
            result = encoder => panic!("encoder exited: {result:?}"),
            () = sequence => (),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("missing frame"),
        }
    }
}
