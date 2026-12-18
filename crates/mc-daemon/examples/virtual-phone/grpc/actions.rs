use std::io;

use mc_mirror::wire::{MouseAction, ProtoFinger};

use super::{Screen, proto, rpc::Client};
use crate::input::{Event, Point};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Actions {
    touches: Vec<proto::Touch>,
    mouse: proto::Mouse,
    keys: Vec<(u32, Vec<i32>)>,
}

impl Actions {
    pub(super) async fn apply(
        &mut self,
        client: &mut Client,
        event: Event,
        screen: Screen,
    ) -> io::Result<()> {
        match event {
            Event::Cancel => return self.release(client).await,
            Event::Touch(frame) => {
                let Some(touches) = touch_frame(&self.touches, &frame, screen) else {
                    return self.release(client).await;
                };
                self.touches.clone_from(&touches);
                client
                    .send("sendTouch", proto::TouchEvent { touches })
                    .await?;
                self.touches.retain(|touch| touch.pressure > 0);
            }
            Event::Mouse {
                action,
                position,
                delta,
            } => {
                let Some((x, y)) = panel(screen, position) else {
                    return self.release(client).await;
                };
                let (buttons, wheel) = mouse_steps(self.mouse.buttons, action, delta);
                for buttons in buttons {
                    self.mouse = proto::Mouse {
                        x,
                        y,
                        buttons: self.mouse.buttons | buttons,
                    };
                    client
                        .send("sendMouse", proto::Mouse { x, y, buttons })
                        .await?;
                    self.mouse.buttons = buttons;
                }
                if let Some(wheel) = wheel {
                    client.send("injectWheel", wheel).await?;
                }
            }
            Event::Key { code, down, meta } => {
                for key in self.key_changes(code, down, meta) {
                    client.send("sendKey", key).await?;
                }
                if !down {
                    self.keys.retain(|(key, _)| *key != code);
                }
            }
            Event::Text(text) => {
                // sendKey expands text into individual events in a bounded guest queue.
                // Pace larger commits without splitting a UTF-8 character.
                let mut chars = text.chars().peekable();
                while chars.peek().is_some() {
                    let chunk = chars.by_ref().take(6).collect();
                    client
                        .send(
                            "sendKey",
                            proto::Key {
                                text: chunk,
                                ..Default::default()
                            },
                        )
                        .await?;
                    if chars.peek().is_some() {
                        tokio::time::sleep(std::time::Duration::from_millis(16)).await;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn release(&mut self, client: &mut Client) -> io::Result<()> {
        let (touches, mouse, keys) = self.releases();
        let mut result = Ok(());
        if let Some(event) = touches {
            result = client.send("sendTouch", event).await;
            if result.is_ok() {
                self.touches.clear();
            }
        }
        if let Some(event) = mouse {
            let sent = client.send("sendMouse", event).await;
            if sent.is_ok() {
                self.mouse = event;
            }
            result = result.and(sent);
        }
        let mut released = Ok(());
        for key in keys {
            released = released.and(client.send("sendKey", key).await);
        }
        if released.is_ok() {
            self.keys.clear();
        }
        result.and(released)
    }

    fn releases(
        &self,
    ) -> (
        Option<proto::TouchEvent>,
        Option<proto::Mouse>,
        Vec<proto::Key>,
    ) {
        let touch = (!self.touches.is_empty()).then(|| proto::TouchEvent {
            touches: self
                .touches
                .iter()
                .map(|&t| proto::Touch { pressure: 0, ..t })
                .collect(),
        });
        let mouse = (self.mouse.buttons != 0).then_some(proto::Mouse {
            buttons: 0,
            ..self.mouse
        });
        let mut pending = Self {
            keys: self.keys.clone(),
            ..Self::default()
        };
        let mut keys = Vec::new();
        while let Some(&(code, _)) = pending.keys.last() {
            keys.extend(pending.key_changes(code, false, 0));
            pending.keys.pop();
        }
        (touch, mouse, keys)
    }

    fn key_changes(&mut self, code: u32, down: bool, meta: u32) -> Vec<proto::Key> {
        let held = self.keys.iter().find(|(key, _)| *key == code);
        let mut chord = match (held, down) {
            (None, true) => {
                let Some(key) = evdev(code) else {
                    return Vec::new();
                };
                let chord = with_modifiers(key, meta);
                self.keys.push((code, chord.clone()));
                chord
            }
            (Some((_, keys)), false) => keys.iter().rev().copied().collect(),
            _ => return Vec::new(),
        };
        chord.retain(|key| {
            !self
                .keys
                .iter()
                .any(|(other, keys)| *other != code && keys.contains(key))
        });
        chord
            .into_iter()
            .map(|code| proto::Key {
                code_type: 1,
                code,
                action: i32::from(!down),
                ..Default::default()
            })
            .collect()
    }
}

fn panel(screen: Screen, (x, y): Point) -> Option<(i32, i32)> {
    let (width, height) = screen.size;
    if x >= width || y >= height {
        return None;
    }
    let (x, y) = match screen.rotation {
        0 => (x, y),
        1 => (height - 1 - y, x),
        2 => (width - 1 - x, height - 1 - y),
        3 => (y, width - 1 - x),
        _ => return None,
    };
    Some((x.try_into().ok()?, y.try_into().ok()?))
}

fn touch_frame(
    active: &[proto::Touch],
    frame: &ProtoFinger,
    screen: Screen,
) -> Option<Vec<proto::Touch>> {
    let index = (frame.action >> 8) as usize;
    let count = frame.coords.len();
    let (adding, lifting) = match frame.action & 0xff {
        0 | 5 => (true, false),
        1 | 6 => (false, true),
        2 => (false, false),
        _ => return None,
    };
    if count != active.len() + usize::from(adding) || count > 10 || index >= count {
        return None;
    }
    let mut touches = Vec::with_capacity(count);
    for (i, point) in frame.coords.iter().enumerate() {
        let id = point.pointer_id;
        let held = active.iter().any(|touch| touch.id == id);
        if held == (adding && i == index) {
            return None;
        }
        let (x, y) = panel(screen, (point.x.try_into().ok()?, point.y.try_into().ok()?))?;
        let pressure = if lifting && i == index { 0 } else { 0x400 };
        touches.push(proto::Touch { x, y, id, pressure });
    }
    Some(touches)
}

fn mouse_steps(buttons: i32, action: MouseAction, delta: u32) -> (Vec<i32>, Option<proto::Wheel>) {
    let ticks = i32::try_from(delta.saturating_mul(120)).unwrap_or(i32::MAX);
    let (dx, dy) = match action {
        MouseAction::LeftDown => return (vec![buttons | 1], None),
        MouseAction::LeftUp => return (vec![buttons & !1], None),
        MouseAction::RightDown => return (vec![buttons | 2], None),
        MouseAction::RightUp => return (vec![buttons & !2], None),
        MouseAction::Move => return (vec![buttons], None),
        MouseAction::LeftDoubleClick => {
            let up = buttons & !1;
            return (vec![up | 1, up, up | 1, up], None);
        }
        MouseAction::WheelLeft => (ticks, 0),
        MouseAction::WheelRight => (-ticks, 0),
        MouseAction::WheelForward => (0, ticks),
        MouseAction::WheelBackward => (0, -ticks),
    };
    (vec![buttons], Some(proto::Wheel { dx, dy }))
}

fn with_modifiers(key: i32, meta: u32) -> Vec<i32> {
    let mut chord = Vec::new();
    for (mask, left, right, left_code, right_code) in [
        (0x1000, 0x2000, 0x4000, 29, 97),
        (0x2, 0x10, 0x20, 56, 100),
        (0x1, 0x40, 0x80, 42, 54),
        (0x1_0000, 0x2_0000, 0x4_0000, 125, 126),
    ] {
        if key == left_code || key == right_code {
            continue;
        }
        if meta & left != 0 || (meta & mask != 0 && meta & right == 0) {
            chord.push(left_code);
        }
        if meta & right != 0 {
            chord.push(right_code);
        }
    }
    chord.push(key);
    chord
}

fn evdev(android: u32) -> Option<i32> {
    let key = usize::try_from(android).ok()?;
    let code = match key {
        // The emulator's qwerty2 keyboard uses 102 for Android HOME.
        3 => 102,
        4 => 158,
        7..=16 => [11, 2, 3, 4, 5, 6, 7, 8, 9, 10][key - 7],
        19..=26 => [103, 108, 105, 106, 232, 115, 114, 116][key - 19],
        29..=54 => [
            30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47,
            17, 45, 21, 44,
        ][key - 29],
        55..=62 => [51, 52, 56, 100, 42, 54, 15, 57][key - 55],
        66..=76 => [28, 14, 41, 12, 13, 26, 27, 43, 39, 40, 53][key - 66],
        82 => 139,
        84..=90 => [217, 164, 166, 163, 165, 168, 208][key - 84],
        92 => 104,
        93 => 109,
        111..=118 => [1, 111, 29, 97, 58, 70, 125, 126][key - 111],
        120 => 99,
        121 => 119,
        123..=127 => [107, 110, 159, 207, 201][key - 123],
        131..=142 => [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88][key - 131],
        143..=163 => [
            69, 82, 79, 80, 81, 75, 76, 77, 71, 72, 73, 98, 55, 74, 78, 83, 121, 96, 117, 179, 180,
        ][key - 143],
        164 => 113,
        187 => 580,
        277..=279 => [137, 133, 135][key - 277],
        _ => return None,
    };
    Some(code)
}
