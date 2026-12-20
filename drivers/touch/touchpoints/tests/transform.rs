use touchpoints::{Point, Touches, Transform};

fn t(mirror_x: bool, mirror_y: bool, swap_xy: bool) -> Transform {
    Transform {
        raw: (240, 320),
        mirror_x,
        mirror_y,
        swap_xy,
        size: (240, 320),
    }
}

#[test]
fn identity_keeps_points_and_clamps_to_the_panel() {
    let id = Transform::identity(320, 240);
    assert_eq!(id.apply(10, 20), (10, 20));
    assert_eq!(id.apply(400, 300), (319, 239));
}

#[test]
fn mirrors_work_in_the_chips_axes() {
    assert_eq!(t(true, false, false).apply(0, 5), (239, 5));
    assert_eq!(t(false, true, false).apply(5, 0), (5, 319));
    assert_eq!(t(true, true, false).apply(239, 319), (0, 0));
}

#[test]
fn swap_comes_after_mirroring_as_in_esp_lcd_touch() {
    // a portrait chip (240 x 320) on a landscape panel (320 x 240)
    let r = Transform {
        raw: (240, 320),
        mirror_x: true,
        mirror_y: false,
        swap_xy: true,
        size: (320, 240),
    };
    // chip (0, 10): mirrored x = 239, then swapped: (10, 239)
    assert_eq!(r.apply(0, 10), (10, 239));
    assert_eq!(r.apply(239, 319), (319, 0));
}

#[test]
fn a_chip_configured_for_another_resolution_is_scaled() {
    let r = Transform {
        raw: (1024, 600),
        mirror_x: false,
        mirror_y: false,
        swap_xy: false,
        size: (800, 480),
    };
    assert_eq!(r.apply(0, 0), (0, 0));
    assert_eq!(r.apply(1023, 599), (799, 479));
    assert_eq!(r.apply(512, 300), (399, 239));
}

#[test]
fn touches_hold_up_to_n_points() {
    let mut s = Touches::<2>::RELEASED;
    assert!(!s.pressed());
    assert_eq!(s.first(), None);
    assert!(s.push(Point { id: 3, x: 1, y: 2 }));
    assert!(s.push(Point { id: 4, x: 3, y: 4 }));
    assert!(!s.push(Point { id: 5, x: 5, y: 6 }), "full");
    assert!(s.pressed());
    assert_eq!(s.points().len(), 2);
    s.transform(&t(true, false, false));
    assert_eq!(
        s.first(),
        Some(Point {
            id: 3,
            x: 238,
            y: 2
        })
    );
}
