mod actions;
mod encoder;
mod endpoint;
mod media;
mod proto;
mod rpc;

use std::io;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::runtime::{Builder, Runtime};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::{Media, Source, input};
use actions::Actions;
use endpoint::Target;
use rpc::Client;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Screen {
    size: (u32, u32),
    rotation: i32,
}

enum Output {
    Screen(Screen),
    Packet(Media),
}

struct Session {
    worker: JoinHandle<io::Result<()>>,
    inputs: mpsc::Sender<(Screen, input::Event)>,
    output: mpsc::Receiver<Output>,
    refresh: Arc<Notify>,
    stop: oneshot::Sender<()>,
    overloaded: bool,
    first_frame_due: Option<Instant>,
}

pub(super) struct Device {
    target: Target,
    runtime: Runtime,
    screen: Screen,
    session: Option<Session>,
}

impl Device {
    pub(super) fn new(serial: &str) -> io::Result<Self> {
        let target = Target::select(serial)?;
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let image = runtime.block_on(async { Client::connect(&target).await?.screen().await })?;
        let screen = Screen::from_image(&image)?.ok_or_else(|| {
            io::Error::other("wake the selected emulator display before connecting")
        })?;
        Ok(Self {
            target,
            runtime,
            screen,
            session: None,
        })
    }

    pub(super) fn avd_name(&self) -> &str {
        &self.target.avd
    }
}

impl Source for Device {
    fn audio(&self) -> bool {
        true
    }
    fn size(&self) -> (u32, u32) {
        self.screen.size
    }
    fn start(&mut self, audio: bool) -> io::Result<()> {
        self.stop();
        self.target.verify()?;
        let (stop, shutdown) = oneshot::channel();
        let (inputs, events) = mpsc::channel(128);
        let (packets, output) = mpsc::channel(12);
        let refresh = Arc::new(Notify::new());
        let worker = Worker {
            target: self.target.clone(),
            screen: self.screen,
            events,
            packets,
            refresh: refresh.clone(),
            audio,
        };
        let handle = self.runtime.handle().clone();
        let worker = thread::Builder::new()
            .name("avd-encode".into())
            .spawn(move || handle.block_on(worker.run(shutdown)))?;
        self.session = Some(Session {
            worker,
            inputs,
            output,
            refresh,
            stop,
            overloaded: false,
            first_frame_due: Some(Instant::now() + Duration::from_secs(8)),
        });
        Ok(())
    }

    fn poll(&mut self, _pts: u64) -> io::Result<Option<Media>> {
        let Some(session) = self.session.as_mut() else {
            return Ok(None);
        };
        if session.overloaded {
            return Err(io::Error::other("emulator input queue overloaded"));
        }
        if session
            .first_frame_due
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no encoded frame from emulator",
            ));
        }
        match session.output.try_recv() {
            Ok(Output::Screen(screen)) => {
                self.screen = screen;
                Ok(None)
            }
            Ok(Output::Packet(packet)) => {
                if matches!(packet, Media::Video { .. }) {
                    session.first_frame_due = None;
                }
                Ok(Some(packet))
            }
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => {
                let session = self.session.take().expect("active session");
                session
                    .worker
                    .join()
                    .map_err(|_| io::Error::other("emulator worker panicked"))??;
                Err(io::Error::other("emulator session ended"))
            }
        }
    }

    fn keyframe(&mut self) {
        if let Some(session) = &self.session {
            session.refresh.notify_one();
        }
    }

    fn input(&mut self, event: input::Event) {
        if let Some(session) = &mut self.session
            && let Err(mpsc::error::TrySendError::Full(_)) =
                session.inputs.try_send((self.screen, event))
        {
            session.overloaded = true;
        }
    }

    fn stop(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = session.stop.send(());
            drop(session.output);
            let _ = session.worker.join();
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Worker {
    target: Target,
    screen: Screen,
    events: mpsc::Receiver<(Screen, input::Event)>,
    packets: mpsc::Sender<Output>,
    refresh: Arc<Notify>,
    audio: bool,
}

impl Worker {
    async fn run(mut self, mut stop: oneshot::Receiver<()>) -> io::Result<()> {
        let mut client = tokio::select! {
            _ = &mut stop => return Ok(()),
            result = Client::connect(&self.target) => result?,
        };
        let clock = media::Clock::new()?;
        let (frames, latest) = watch::channel(None);
        let (display, mut screen) = watch::channel(Some(self.screen));
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(media::receive(client.clone(), frames));
        if self.audio {
            let audio = media::audio(client.clone(), clock, self.packets.clone());
            tasks.spawn(async move {
                // Some AVDs allow screenshots but do not offer audio capture.
                if let Err(error) = audio.await {
                    eprintln!("emulator audio unavailable, continuing video: {error}");
                }
                Ok(())
            });
        }
        let mut actions = Actions::default();
        let result = tokio::select! {
            _ = stop => Ok(()),
            result = async {
                while let Some(result) = tasks.join_next().await {
                    result.map_err(io::Error::other)??;
                }
                Ok(())
            } => result,
            result = media::encode(latest, display, &self.refresh, clock, &self.packets) => result,
            result = control(&mut client, &mut self.events, &mut screen, &mut actions, &self.target) => result,
        };
        tasks.abort_all();
        let _ =
            tokio::time::timeout(Duration::from_millis(750), actions.release(&mut client)).await;
        result
    }
}

async fn control(
    client: &mut Client,
    events: &mut mpsc::Receiver<(Screen, input::Event)>,
    screen: &mut watch::Receiver<Option<Screen>>,
    actions: &mut Actions,
    target: &Target,
) -> io::Result<()> {
    let mut verify = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            biased;
            changed = screen.changed() => {
                changed.map_err(io::Error::other)?;
                actions.release(client).await?;
            }
            _ = verify.tick() => target.verify()?,
            event = events.recv() => {
                let Some((sent, event)) = event else { return Ok(()) };
                if Some(sent) == *screen.borrow() {
                    actions.apply(client, event, sent).await?;
                }
            }
        }
    }
}
