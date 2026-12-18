use std::time::Instant;

use mc_mirror::wire::{MSG_COMMAND, MSG_FINGER, MSG_KEYBOARD, MSG_MOUSE};
use mc_proto::pb::{self, DecodedField};

type Point = (u32, u32);

#[derive(Default)]
pub(super) struct Input {
    pressed: Option<(u8, Point, Instant)>,
}

impl Input {
    pub(super) fn decode(
        &mut self,
        kind: u8,
        body: &[u8],
        size: Point,
    ) -> Option<(Vec<String>, bool)> {
        let fields = pb::decode(body).ok()?;
        let action = pb::varint(&fields, 3);
        let wheel = kind == MSG_MOUSE && matches!(action, Some(6..=9));
        let args = match kind {
            MSG_COMMAND if pb::boolean(&fields, 2)? => {
                let code = match action? {
                    0 => 3,
                    1 => 4,
                    2 => 187,
                    _ => return None,
                };
                Some(key(code))
            }
            MSG_KEYBOARD => keyboard(&fields),
            MSG_FINGER => {
                if pb::varint(&fields, 7) != Some(1)
                    || fields.iter().filter(|f| f.number == 4).count() != 1
                    || !matches!(action, Some(0..=2))
                {
                    self.pressed = None;
                    return None;
                }
                let pointer = pb::decode(pb::bytes(&fields, 4)?).ok()?;
                self.pointer(kind, action?, point(&pointer, 1, size))
            }
            MSG_MOUSE => match action? {
                a @ (0 | 1 | 5) => self.pointer(kind, a, point(&fields, 5, size)),
                2 => Some(key(4)),
                a @ 6..=9 => {
                    let (x, y) = point(&fields, 5, size)?;
                    let length = pb::varint(&fields, 7).unwrap_or(1).clamp(1, 12) * 32;
                    let delta = u32::try_from(length).ok()?;
                    let end = match a {
                        6 => (x, y.saturating_add(delta).min(size.1 - 1)),
                        7 => (x, y.saturating_sub(delta)),
                        8 => (x.saturating_add(delta).min(size.0 - 1), y),
                        _ => (x.saturating_sub(delta), y),
                    };
                    Some(swipe((x, y), end, 150))
                }
                _ => None,
            },
            _ => None,
        }?;
        Some((args, wheel))
    }

    fn pointer(&mut self, kind: u8, action: u64, position: Option<Point>) -> Option<Vec<String>> {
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

fn point(fields: &[DecodedField], tag: u32, size: Point) -> Option<Point> {
    let x = u32::try_from(pb::varint(fields, tag)?).ok()?;
    let y = u32::try_from(pb::varint(fields, tag + 1)?).ok()?;
    (x < size.0 && y < size.1).then_some((x, y))
}

fn key(code: u64) -> Vec<String> {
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

fn keyboard(fields: &[DecodedField]) -> Option<Vec<String>> {
    let event = pb::bytes(fields, 3).map(pb::decode).transpose().ok()?;
    if let Some(ev) = &event
        && !pb::boolean(ev, 3)?
    {
        return None;
    }
    if let Some(text) = pb::text(fields, 4).filter(|s| !s.is_empty()) {
        if text.len() <= 256
            && text
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b" ._@-".contains(&c))
        {
            return Some(vec!["input".into(), "text".into(), text.replace(' ', "%s")]);
        }
        return None;
    }
    let code = pb::varint(&event?, 1)?;
    (pb::boolean(fields, 5)? && (1..=320).contains(&code)).then(|| key(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_mirror::wire::{ProtoFinger, ProtoKeyboard, TouchAction};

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
