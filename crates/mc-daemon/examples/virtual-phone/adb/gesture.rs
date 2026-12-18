use crate::input::{Event, Point};
use mc_mirror::wire::MouseAction;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Input {
    pressed: Option<(bool, Point, Instant)>,
}

impl Input {
    pub(super) fn command(&mut self, event: Event, size: Point) -> Option<(Vec<String>, bool)> {
        let mut wheel = false;
        let args = match event {
            Event::Key {
                code, down: true, ..
            } => Some(key(code)),
            Event::Key { .. } => None,
            Event::Text(text) => {
                if text.len() > 256
                    || !text
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" ._@-".contains(&b))
                {
                    return None;
                }
                Some(vec!["input".into(), "text".into(), text.replace(' ', "%s")])
            }
            Event::Touch(frame) if frame.coords.len() == 1 && frame.action <= 2 => {
                let finger = &frame.coords[0];
                self.pointer(
                    false,
                    frame.action,
                    Some((finger.x.try_into().ok()?, finger.y.try_into().ok()?)),
                )
            }
            Event::Touch(_) | Event::Cancel => {
                self.pressed = None;
                None
            }
            Event::Mouse {
                action,
                position: (x, y),
                delta,
            } => match action {
                MouseAction::LeftDown | MouseAction::LeftUp | MouseAction::Move => {
                    self.pointer(true, action as u32, Some((x, y)))
                }
                MouseAction::RightDown => Some(key(4)),
                MouseAction::RightUp | MouseAction::LeftDoubleClick => None,
                _ => {
                    wheel = true;
                    let distance = delta.clamp(1, 12) * 32;
                    let end = match action {
                        MouseAction::WheelForward => {
                            (x, y.saturating_add(distance).min(size.1 - 1))
                        }
                        MouseAction::WheelBackward => (x, y.saturating_sub(distance)),
                        MouseAction::WheelLeft => (x.saturating_add(distance).min(size.0 - 1), y),
                        _ => (x.saturating_sub(distance), y),
                    };
                    Some(swipe((x, y), end, 150))
                }
            },
        }?;
        Some((args, wheel))
    }

    #[cfg(test)]
    fn decode(&mut self, kind: u8, body: &[u8], size: Point) -> Option<(Vec<String>, bool)> {
        self.command(crate::input::decode(kind, body, size)?, size)
    }

    fn pointer(&mut self, kind: bool, action: u32, position: Option<Point>) -> Option<Vec<String>> {
        let Some(end) = position else {
            self.pressed = None;
            return None;
        };
        match action {
            0 => self.pressed = Some((kind, end, Instant::now())),
            1 => {
                let (source, start, time) = self.pressed.take()?;
                if source != kind {
                    return None;
                }
                let millis = time.elapsed().as_millis();
                if start == end && millis < 400 {
                    return Some(vec![
                        "input".into(),
                        "tap".into(),
                        end.0.to_string(),
                        end.1.to_string(),
                    ]);
                }
                return Some(swipe(start, end, millis.clamp(50, 2_000)));
            }
            _ => {}
        }
        None
    }
}

fn key(code: u32) -> Vec<String> {
    vec!["input".into(), "keyevent".into(), code.to_string()]
}

fn swipe(start: Point, end: Point, millis: u128) -> Vec<String> {
    vec![
        "input".into(),
        "swipe".into(),
        start.0.to_string(),
        start.1.to_string(),
        end.0.to_string(),
        end.1.to_string(),
        millis.to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_mirror::wire::{
        MSG_COMMAND, MSG_FINGER, MSG_KEYBOARD, MSG_MOUSE, ProtoFinger, ProtoKeyboard, TouchAction,
    };

    #[test]
    fn gestures_commit_on_release_and_invalid_touches_cancel() {
        let mut input = Input::default();
        let mut send = |action, x| {
            input
                .decode(
                    MSG_FINGER,
                    &ProtoFinger::single(1, 1, action, x, 25).encode(),
                    (100, 200),
                )
                .map(|(args, _)| args)
        };
        assert_eq!(send(TouchAction::Down, 10), None);
        assert_eq!(
            send(TouchAction::Up, 10).unwrap(),
            ["input", "tap", "10", "25"]
        );
        assert_eq!(send(TouchAction::Down, 10), None);
        assert_eq!(send(TouchAction::Move, 20), None);
        assert_eq!(
            &send(TouchAction::Up, 30).unwrap()[..6],
            ["input", "swipe", "10", "25", "30", "25"]
        );
        for (action, x) in [
            (TouchAction::Cancel, 10),
            (TouchAction::Move, -1),
            (TouchAction::Move, 100),
        ] {
            assert_eq!(send(TouchAction::Down, 10), None);
            assert_eq!(send(action, x), None);
            assert_eq!(send(TouchAction::Up, 10), None);
        }
    }

    #[test]
    fn text_only_forwards_safe_ascii() {
        let send = |text: &str| {
            Input::default()
                .decode(
                    MSG_KEYBOARD,
                    &ProtoKeyboard {
                        session_id: 1,
                        screen_id: 1,
                        key_event: None,
                        text: text.into(),
                        is_android_key: false,
                    }
                    .encode(),
                    (100, 200),
                )
                .map(|(args, _)| args)
        };
        assert_eq!(
            send("hello world").unwrap(),
            ["input", "text", "hello%sworld"]
        );
        for raw in ["", "你好", "a;b", "%s", "a\nb", "$HOME", "&", "'"] {
            assert_eq!(send(raw), None);
        }
    }

    #[test]
    fn mouse_wheel_and_navigation_use_screen_coordinates() {
        use mc_mirror::wire::{CommandType, MouseAction, ProtoCommand, ProtoMouse};
        let mut input = Input::default();
        let wheel = ProtoMouse {
            session_id: 1,
            screen_id: 1,
            action: MouseAction::WheelBackward,
            state: 0,
            x: 123,
            y: 250,
            scroll_delta: -2,
            event_time: 0,
        }
        .encode();
        let (swipe, is_wheel) = input.decode(MSG_MOUSE, &wheel, (240, 432)).unwrap();
        assert!(is_wheel);
        assert_eq!(swipe, ["input", "swipe", "123", "250", "123", "186", "150"]);
        for (command_type, code) in [
            (CommandType::Home, "3"),
            (CommandType::Back, "4"),
            (CommandType::Menu, "187"),
        ] {
            let nav = |down| {
                ProtoCommand {
                    screen_id: 1,
                    command_type,
                    down,
                }
                .encode()
            };
            assert_eq!(
                input.decode(MSG_COMMAND, &nav(true), (240, 432)).unwrap().0,
                ["input", "keyevent", code]
            );
            assert_eq!(input.decode(MSG_COMMAND, &nav(false), (240, 432)), None);
        }
    }
}
