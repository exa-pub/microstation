//! The wave-3 touch drivers against m5emu's models: CST9217/CST9220 (`touch::cst9220`), and
//! the touch sides of SPD2010, AXS15231B and ST77922. A finger the host puts down must come
//! out of the driver where it was, and go when it is lifted.
use chips::touch::{axs15231b as axs_model, cst9220, spd2010 as spd_model, st77922 as st_model};
use chips::TouchPanel;
use cst92xx::Point;
use emutests::{shared, Bus};
use testkit::{block_on, CountDelay};

#[test]
fn cst9217_and_cst9220_probe_report_and_lift() {
    for (variant, want) in [
        (cst9220::Variant::Cst9217, cst92xx::Variant::Cst9217),
        (cst9220::Variant::Cst9220, cst92xx::Variant::Cst9220),
    ] {
        let m = shared(cst9220::Hynitron::new(variant, 466, 466));
        let mut t = cst92xx::Cst92xx::new(Bus::default().with(cst92xx::ADDR, &m), cst92xx::ADDR);
        let info = block_on(t.probe(&mut CountDelay::default())).unwrap();
        assert_eq!((info.variant, info.resolution), (want, (466, 466)));
        assert_eq!(m.lock().unwrap().mode, 0x01, "left in debug-info mode");
        assert!(!block_on(t.read()).unwrap().unwrap().pressed());
        m.lock().unwrap().touch(0, 300, 77, true);
        m.lock().unwrap().touch(1, 12, 465, true);
        let got = block_on(t.read()).unwrap().unwrap();
        assert_eq!(
            got.points(),
            [
                Point {
                    id: 0,
                    x: 300,
                    y: 77
                },
                Point {
                    id: 1,
                    x: 12,
                    y: 465
                }
            ]
        );
        m.lock().unwrap().touch(0, 0, 0, false);
        m.lock().unwrap().touch(1, 0, 0, false);
        assert!(
            !block_on(t.read()).unwrap().unwrap().pressed(),
            "the lift report"
        );
        // acknowledged: the next report is empty
        assert!(!block_on(t.read()).unwrap().unwrap().pressed());
        block_on(t.sleep()).unwrap();
        assert!(m.lock().unwrap().asleep);
    }
}

#[test]
fn spd2010_walks_to_point_mode_and_reports() {
    let m = shared(spd_model::Spd2010Touch::new());
    let mut t = spd2010::Spd2010::new(Bus::default().with(spd2010::ADDR, &m), spd2010::ADDR);
    let mut d = CountDelay::default();
    // boot code, then CPU: one step per INT
    for _ in 0..2 {
        assert!(m.lock().unwrap().int_low());
        assert_eq!(block_on(t.read(&mut d)), Ok(None));
    }
    assert_eq!(m.lock().unwrap().state, spd_model::State::Running);
    assert!(!m.lock().unwrap().int_low());
    m.lock().unwrap().touch(0, 0x19B, 0x0C8, true);
    m.lock().unwrap().touch(1, 10, 400, true);
    assert!(m.lock().unwrap().int_low());
    let got = block_on(t.read(&mut d)).unwrap().unwrap();
    assert_eq!(
        got.points(),
        [
            Point {
                id: 0,
                x: 0x19B,
                y: 0x0C8
            },
            Point {
                id: 1,
                x: 10,
                y: 400
            }
        ]
    );
    assert!(!m.lock().unwrap().int_low(), "INT cleared");
    // one lifted: it comes with weight 0 and is left out
    m.lock().unwrap().touch(1, 0, 0, false);
    let got = block_on(t.read(&mut d)).unwrap().unwrap();
    assert_eq!(
        got.points(),
        [Point {
            id: 0,
            x: 0x19B,
            y: 0x0C8
        }]
    );
    m.lock().unwrap().touch(0, 0, 0, false);
    assert!(!block_on(t.read(&mut d)).unwrap().unwrap().pressed());
}

#[test]
fn axs15231b_one_point() {
    let m = shared(axs_model::Axs15231bTouch::new());
    let mut t =
        axs15231b::Axs15231b::new(Bus::default().with(axs15231b::ADDR, &m), axs15231b::ADDR);
    assert!(!block_on(t.read()).unwrap().pressed());
    m.lock().unwrap().touch(0, 171, 639, true);
    assert_eq!(
        block_on(t.read()).unwrap().points(),
        [Point {
            id: 0,
            x: 171,
            y: 639
        }]
    );
    assert_eq!(
        block_on(t.read()).unwrap().points(),
        [Point {
            id: 0,
            x: 171,
            y: 639
        }],
        "held"
    );
    m.lock().unwrap().touch(0, 0, 0, false);
    assert!(!block_on(t.read()).unwrap().pressed());
    assert_eq!(m.lock().unwrap().commands, 4);
}

#[test]
fn st77922_points() {
    let m = shared(st_model::St77922Touch::new());
    let mut t = st77922::St77922::new(Bus::default().with(st77922::ADDR, &m), st77922::ADDR);
    assert_eq!(block_on(t.probe()), Ok(5));
    assert!(!block_on(t.read()).unwrap().pressed());
    TouchPanel::touch(&mut *m.lock().unwrap(), 0, 300, 470, true);
    TouchPanel::touch(&mut *m.lock().unwrap(), 2, 5, 6, true);
    assert_eq!(
        block_on(t.read()).unwrap().points(),
        [
            Point {
                id: 0,
                x: 300,
                y: 470
            },
            Point { id: 2, x: 5, y: 6 }
        ]
    );
    TouchPanel::touch(&mut *m.lock().unwrap(), 0, 0, 0, false);
    TouchPanel::touch(&mut *m.lock().unwrap(), 2, 0, 0, false);
    assert!(!block_on(t.read()).unwrap().pressed());
}
