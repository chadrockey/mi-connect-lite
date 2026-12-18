use super::Size;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct Signals {
    pub(super) stopped: AtomicBool,
    pub(super) refresh: AtomicBool,
}

pub(super) type Pending = Arc<Mutex<Option<(Size, Vec<String>)>>>;

pub(super) struct Requests {
    sender: SyncSender<Pending>,
    wheel: Option<Pending>,
}

impl Requests {
    pub(super) fn channel() -> (Self, Receiver<Pending>) {
        let (sender, receiver) = mpsc::sync_channel(16);
        (
            Self {
                sender,
                wheel: None,
            },
            receiver,
        )
    }

    pub(super) fn push(&mut self, size: Size, args: Vec<String>, wheel: bool) {
        if wheel
            && let Some(previous) = &self.wheel
            && let Some(entry) = previous.lock().unwrap().as_mut()
        {
            *entry = (size, args);
            return;
        }
        let pending = Arc::new(Mutex::new(Some((size, args))));
        self.wheel = wheel.then(|| Arc::clone(&pending));
        if self.sender.try_send(pending).is_err() {
            self.wheel = None;
        }
    }
}

impl Signals {
    pub(super) fn take(&self, pending: &Pending, size: Size) -> Option<Vec<String>> {
        let (target, args) = pending.lock().unwrap().take()?;
        (target == size && !self.stopped.load(Ordering::Relaxed)).then_some(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_wheel_bursts_without_reordering_other_input() {
        let (mut requests, receiver) = Requests::channel();
        let size = (1080, 2400);
        for n in 0..100 {
            requests.push(size, vec![n.to_string()], true);
        }
        requests.push(size, vec!["home".into()], false);
        requests.push(size, vec!["after".into()], true);
        let signals = Signals::default();
        for expected in ["99", "home", "after"] {
            let pending = receiver.try_recv().unwrap();
            assert_eq!(signals.take(&pending, size).unwrap(), [expected]);
        }
        requests.push(size, vec!["next".into()], true);
        assert_eq!(
            signals.take(&receiver.try_recv().unwrap(), size).unwrap(),
            ["next"]
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn ignores_input_after_rotation_or_stop() {
        let (mut requests, receiver) = Requests::channel();
        let size = (1080, 2400);
        requests.push(size, vec!["swipe".into()], true);
        requests.push(size, vec!["tap".into()], false);
        let signals = Signals::default();
        assert!(
            signals
                .take(&receiver.try_recv().unwrap(), (2400, 1080))
                .is_none()
        );
        signals.stopped.store(true, Ordering::Relaxed);
        assert!(signals.take(&receiver.try_recv().unwrap(), size).is_none());
    }
}
