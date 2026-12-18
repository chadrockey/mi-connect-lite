use super::*;
use mc_mirror::wire::FingerCoord;

const SCREEN: Screen = Screen {
    size: (200, 100),
    rotation: 0,
};

fn frame(action: u32, ids: &[i32]) -> ProtoFinger {
    let coords: Vec<_> = ids
        .iter()
        .map(|&pointer_id| FingerCoord {
            x: pointer_id + 10,
            y: 20,
            pointer_id,
        })
        .collect();
    ProtoFinger::from_pointers(action, &coords).unwrap()
}

#[test]
fn rotated_panel_keeps_edges_in_bounds() {
    for (rotation, corner, inner) in [
        (0, (199, 99), (25, 8)),
        (1, (0, 199), (91, 25)),
        (2, (0, 0), (174, 91)),
        (3, (99, 0), (8, 174)),
    ] {
        let screen = Screen { rotation, ..SCREEN };
        assert_eq!(panel(screen, (199, 99)), Some(corner));
        assert_eq!(panel(screen, (25, 8)), Some(inner));
        assert_eq!(panel(screen, (200, 0)), None);
        assert_eq!(panel(screen, (0, 100)), None);
    }
}

#[test]
fn tracks_ids_across_reordering_and_releases_only_the_indexed_pointer() {
    let screen = Screen {
        rotation: 1,
        ..SCREEN
    };
    let first = touch_frame(&[], &frame(0, &[7]), screen).unwrap();
    assert_eq!((first[0].x, first[0].y), (79, 17));
    let both = touch_frame(&first, &frame(0x105, &[7, 1]), screen).unwrap();
    let moved = touch_frame(&both, &frame(2, &[1, 7]), screen).unwrap();
    assert!(moved.iter().all(|touch| touch.pressure > 0));
    let lifted = touch_frame(&moved, &frame(0x106, &[1, 7]), screen).unwrap();
    assert_eq!((lifted[1].id, lifted[1].pressure), (7, 0));
    assert_eq!(lifted[0].id, 1);
    assert!(lifted[0].pressure > 0);
    let last = touch_frame(&lifted[..1], &frame(1, &[1]), screen).unwrap();
    assert_eq!(last[0].pressure, 0);
}

#[test]
fn rejects_orphaned_mismatched_and_cancelled_gestures() {
    let first = touch_frame(&[], &frame(0, &[1]), SCREEN).unwrap();
    assert!(touch_frame(&[], &frame(2, &[1]), SCREEN).is_none());
    assert!(touch_frame(&[], &frame(1, &[1]), SCREEN).is_none());
    assert!(touch_frame(&first, &frame(0, &[1]), SCREEN).is_none());
    assert!(touch_frame(&first, &frame(2, &[2]), SCREEN).is_none());
    assert!(touch_frame(&first, &frame(0x105, &[2, 1]), SCREEN).is_none());
    assert!(touch_frame(&first, &frame(3, &[2]), SCREEN).is_none());
}

#[test]
fn cancellation_releases_all_retained_contacts_buttons_and_chords() {
    let mut actions = Actions::default();
    assert_eq!(actions.releases(), (None, None, Vec::new()));
    actions.touches = touch_frame(&[], &frame(0, &[2]), SCREEN).unwrap();
    actions.touches = touch_frame(&actions.touches, &frame(5, &[4, 2]), SCREEN).unwrap();
    actions.mouse = proto::Mouse {
        x: 12,
        y: 42,
        buttons: 3,
    };
    actions.key_changes(29, true, 0x1000);
    actions.key_changes(31, true, 0x1000);
    let (touch, mouse, keys) = actions.releases();
    let touches = touch.unwrap().touches;
    assert_eq!(touches.len(), 2);
    assert_eq!((touches[0].id, touches[1].id), (4, 2));
    assert!(touches.iter().all(|touch| touch.pressure == 0));
    assert_eq!(
        mouse,
        Some(proto::Mouse {
            x: 12,
            y: 42,
            buttons: 0
        })
    );
    assert!(keys.iter().all(|key| key.action == 1));
    assert_eq!(
        keys.iter().map(|key| key.code).collect::<Vec<_>>(),
        [46, 30, 29]
    );
}

#[test]
fn mouse_drag_clicks_and_wheel_keep_other_buttons_down() {
    use MouseAction::{LeftDoubleClick, LeftUp, Move, RightDown, WheelBackward, WheelLeft};
    assert_eq!(mouse_steps(1, RightDown, 0).0, [3]);
    assert_eq!(mouse_steps(3, Move, 0).0, [3]);
    assert_eq!(mouse_steps(3, LeftUp, 0).0, [2]);
    assert_eq!(mouse_steps(2, LeftDoubleClick, 0).0, [3, 2, 3, 2]);
    assert_eq!(
        mouse_steps(2, WheelBackward, 3),
        (vec![2], Some(proto::Wheel { dx: 0, dy: -360 }))
    );
    assert_eq!(
        mouse_steps(0, WheelLeft, 1).1,
        Some(proto::Wheel { dx: 120, dy: 0 })
    );
}

#[test]
fn navigation_and_keyboard_have_distinct_evdev_codes() {
    for (key, expected) in [(3, 102), (4, 158), (187, 580), (66, 28), (67, 14)] {
        let mut actions = Actions::default();
        let down = actions.key_changes(key, true, 0);
        let up = actions.key_changes(key, false, 0);
        assert_eq!(
            (down[0].code_type, down[0].code, down[0].action),
            (1, expected, 0)
        );
        assert_eq!((up[0].code, up[0].action), (expected, 1));
    }
    assert_eq!(Actions::default().key_changes(122, true, 0), []);
    assert_eq!(Actions::default().key_changes(320, true, 0), []);
}

#[test]
fn shortcut_modifiers_are_held_until_the_last_dependent_key_up() {
    let mut actions = Actions::default();
    let mut codes = |key, down, meta| {
        let changes = actions.key_changes(key, down, meta);
        if !down {
            actions.keys.retain(|(held, _)| *held != key);
        }
        changes.into_iter().map(|key| key.code).collect::<Vec<_>>()
    };
    assert_eq!(codes(31, true, 0x3001), [29, 42, 46]);
    assert_eq!(codes(29, true, 0x3000), [30]);
    assert_eq!(codes(31, false, 0), [46, 42]);
    assert_eq!(codes(29, false, 0), [30, 29]);
    assert_eq!(codes(29, false, 0), Vec::<i32>::new());
    assert_eq!(codes(21, true, 0x81), [54, 105]);
}
