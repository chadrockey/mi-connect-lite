use mc_mirror::wire::{
    FingerCoord, MSG_COMMAND, MSG_FINGER, MSG_KEYBOARD, MSG_MOUSE, MouseAction, ProtoFinger,
};
use mc_proto::pb::{self, DecodedField, Field};

pub(super) type Point = (u32, u32);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    Touch(ProtoFinger),
    Cancel,
    Mouse {
        action: MouseAction,
        position: Point,
        delta: u32,
    },
    Key {
        code: u32,
        down: bool,
        meta: u32,
    },
    Text(String),
}

fn number(fields: &[DecodedField], tag: u32) -> Option<u32> {
    u32::try_from(pb::varint(fields, tag)?).ok()
}

fn point(fields: &[DecodedField], tag: u32, size: Point) -> Option<Point> {
    let (x, y) = (number(fields, tag)?, number(fields, tag + 1)?);
    (x < size.0 && y < size.1).then_some((x, y))
}

fn touch(fields: &[DecodedField], size: Point) -> Option<ProtoFinger> {
    let action = number(fields, 3)?;
    let count = usize::try_from(number(fields, 7)?).ok()?;
    if !(1..=10).contains(&count) {
        return None;
    }
    let mut coords = Vec::with_capacity(count);
    for field in fields.iter().filter(|f| f.number == 4) {
        let Field::Bytes(raw) = &field.value else {
            return None;
        };
        if coords.len() == count {
            return None;
        }
        let values = pb::decode(raw).ok()?;
        let (x, y) = point(&values, 1, size)?;
        coords.push(FingerCoord {
            x: x.try_into().ok()?,
            y: y.try_into().ok()?,
            pointer_id: number(&values, 3)?.try_into().ok()?,
        });
    }
    if coords.len() != count {
        return None;
    }
    ProtoFinger::from_pointers(action, &coords)
}

fn keyboard(fields: &[DecodedField]) -> Option<Event> {
    let event = pb::bytes(fields, 3).map(pb::decode).transpose().ok()?;
    if let Some(text) = pb::text(fields, 4).filter(|s| !s.is_empty()) {
        if text.len() > 4096
            || event
                .as_ref()
                .is_some_and(|key| pb::boolean(key, 3) != Some(true))
        {
            return None;
        }
        return Some(Event::Text(text));
    }
    let key = event?;
    let code = number(&key, 1)?;
    (pb::boolean(fields, 5)? && (1..=320).contains(&code)).then_some(Event::Key {
        code,
        down: pb::boolean(&key, 3)?,
        meta: number(&key, 2).unwrap_or(0),
    })
}

pub(super) fn decode(kind: u8, body: &[u8], size: Point) -> Option<Event> {
    let fields = pb::decode(body).ok()?;
    match kind {
        MSG_FINGER => Some(touch(&fields, size).map_or(Event::Cancel, Event::Touch)),
        MSG_COMMAND => Some(Event::Key {
            code: match number(&fields, 3)? {
                0 => 3,
                1 => 4,
                2 => 187,
                _ => return None,
            },
            down: pb::boolean(&fields, 2)?,
            meta: 0,
        }),
        MSG_KEYBOARD => keyboard(&fields),
        MSG_MOUSE => {
            use MouseAction::{
                LeftDoubleClick, LeftDown, LeftUp, Move, RightDown, RightUp, WheelBackward,
                WheelForward, WheelLeft, WheelRight,
            };
            let action = *[
                LeftDown,
                LeftUp,
                RightDown,
                RightUp,
                LeftDoubleClick,
                Move,
                WheelForward,
                WheelBackward,
                WheelLeft,
                WheelRight,
            ]
            .get(usize::try_from(number(&fields, 3)?).ok()?)?;
            let Some(position) = point(&fields, 5, size) else {
                return Some(Event::Cancel);
            };
            Some(Event::Mouse {
                action,
                position,
                delta: number(&fields, 7).unwrap_or(1),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retains_order_and_pointer_index_then_rejects_out_of_bounds() {
        let coords = [
            FingerCoord {
                x: 17,
                y: 30,
                pointer_id: 5,
            },
            FingerCoord {
                x: 41,
                y: 56,
                pointer_id: 2,
            },
        ];
        let finger = ProtoFinger::from_pointers(0x105, &coords).unwrap();
        let bytes = finger.encode();
        assert_eq!(
            decode(MSG_FINGER, &bytes, (100, 100)),
            Some(Event::Touch(finger))
        );
        assert_eq!(decode(MSG_FINGER, &bytes, (40, 100)), Some(Event::Cancel));
    }
}
