//! The tt21100 driver against m5emu's TT21100 model.
use chips::touch::tt21100::{Tt21100 as Model, ADDRESS};
use emutests::{block_on, shared, Bus, Line, NoDelay};
use tt21100::{reset, Point, Tt21100};

#[test]
fn touches_are_reported_until_the_lift() {
    let chip = shared(Model::new());
    let c = chip.clone();
    block_on(reset(&mut Line(move |l| c.lock().unwrap().set_reset(!l)), &mut NoDelay)).unwrap();
    let mut drv = Tt21100::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
    block_on(drv.probe()).unwrap();
    assert_eq!(block_on(drv.read::<2>()), Ok(None));

    chip.lock().unwrap().touch(0, 200, 120, true);
    assert!(chip.lock().unwrap().int_low());
    let r = block_on(drv.read::<2>()).unwrap().unwrap();
    assert_eq!(r.points(), &[Point { id: 0, x: 200, y: 120 }]);
    assert!(!chip.lock().unwrap().int_low(), "read out");

    chip.lock().unwrap().advance(20_000_000);
    chip.lock().unwrap().touch(1, 30, 40, true);
    let r = block_on(drv.read::<2>()).unwrap().unwrap();
    assert_eq!(r.points(), &[Point { id: 0, x: 200, y: 120 }, Point { id: 1, x: 30, y: 40 }]);

    chip.lock().unwrap().touch(0, 0, 0, false);
    chip.lock().unwrap().touch(1, 0, 0, false);
    let r = block_on(drv.read::<2>()).unwrap().unwrap();
    assert!(!r.pressed());
    assert!(!chip.lock().unwrap().int_low());
}

#[test]
fn the_button_and_power_save() {
    let chip = shared(Model::new());
    let mut drv = Tt21100::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
    chip.lock().unwrap().key(0, true);
    assert_eq!(block_on(drv.read::<2>()).unwrap().unwrap().keys, 1);
    chip.lock().unwrap().key(0, false);
    assert_eq!(block_on(drv.read::<2>()).unwrap().unwrap().keys, 0);

    block_on(drv.power_save(true)).unwrap();
    chip.lock().unwrap().touch(0, 1, 1, true);
    assert_eq!(block_on(drv.read::<2>()), Ok(None), "power save: no reports");
    block_on(drv.power_save(false)).unwrap();
    chip.lock().unwrap().advance(10_000_000);
    assert!(block_on(drv.read::<2>()).unwrap().unwrap().pressed());
}
