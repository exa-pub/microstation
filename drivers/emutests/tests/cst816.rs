//! The cst816 driver against m5emu's CST816 model (CST816S/T/D and CST820 variants).
use chips::touch::cst816::{Cst816 as Model, Variant as ModelVariant, ADDRESS};
use chips::TouchPanel;
use cst816::{reset, Cst816, Gesture, Point, Variant};
use emutests::{block_on, shared, Bus, Line, NoDelay};

const MS: u64 = 1_000_000;

#[test]
fn every_variant_probes_after_reset() {
    for (m, v) in [(ModelVariant::Cst816s, Variant::Cst816s), (ModelVariant::Cst816t, Variant::Cst816t),
                   (ModelVariant::Cst816d, Variant::Cst816d), (ModelVariant::Cst820, Variant::Cst820)] {
        let chip = shared(Model::new(m));
        let c = chip.clone();
        block_on(reset(&mut Line(move |l| c.lock().unwrap().set_reset(!l)), &mut NoDelay)).unwrap();
        let mut drv = Cst816::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
        assert_eq!(block_on(drv.probe()).unwrap().variant, v);
    }
}

#[test]
fn a_touch_and_a_swipe_up_come_back() {
    let chip = shared(Model::new(ModelVariant::Cst816d));
    let mut drv = Cst816::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
    block_on(drv.disable_auto_sleep()).unwrap();
    assert_eq!(chip.lock().unwrap().regs[0xFE], 1);
    let r = block_on(drv.read()).unwrap().unwrap();
    assert!(!r.touches.pressed());

    chip.lock().unwrap().advance(0);
    chip.lock().unwrap().touch(0, 100, 200, true);
    assert!(chip.lock().unwrap().int_low(), "a press pulses INT");
    let r = block_on(drv.read()).unwrap().unwrap();
    assert_eq!(r.touches.points(), &[Point { id: 0, x: 100, y: 200 }]);

    chip.lock().unwrap().advance(50 * MS);
    chip.lock().unwrap().touch(0, 100, 120, true);
    chip.lock().unwrap().touch(0, 100, 120, false);
    let r = block_on(drv.read()).unwrap().unwrap();
    assert!(!r.touches.pressed(), "released");
    assert_eq!(r.gesture, Gesture::SwipeUp);
}

#[test]
fn a_sleeping_chip_reads_as_nothing_new_until_reset() {
    let chip = shared(Model::new(ModelVariant::Cst820));
    let mut drv = Cst816::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
    block_on(drv.sleep()).unwrap();
    assert_eq!(block_on(drv.read()), Ok(None), "no acknowledge: asleep");
    assert!(block_on(drv.probe()).is_err(), "probe is strict");
    let c = chip.clone();
    block_on(reset(&mut Line(move |l| c.lock().unwrap().set_reset(!l)), &mut NoDelay)).unwrap();
    assert_eq!(block_on(drv.probe()).unwrap().variant, Variant::Cst820);
}

#[test]
fn a_key_area_beyond_the_glass_is_a_point_there() {
    // Nologo Xingzhi Metal 1.54: three keys reported at (20, 600), (40, 600), (60, 600)
    let chip = shared(Model::new(ModelVariant::Cst816d).with_key_points(&[(20, 600), (40, 600), (60, 600)]));
    let mut drv = Cst816::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
    chip.lock().unwrap().key(2, true);
    assert_eq!(block_on(drv.read()).unwrap().unwrap().touches.first(), Some(Point { id: 0, x: 60, y: 600 }));
}
