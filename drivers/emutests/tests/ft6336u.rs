//! The ft6336u driver against m5emu's FocalTech model: FT6336U, FT5x06, FT3168, FT6146.
use chips::touch::ft6336u::{Ft6336u as Model, Variant, ADDRESS};
use emutests::{block_on, shared, Bus};
use ft6336u::{Ft6336u, Point};

#[test]
fn every_variant_reports_its_id_and_points() {
    for (v, id) in [(Variant::Ft6336u, 0x64), (Variant::Ft5x06, 0x14), (Variant::Ft3168, 0x03), (Variant::Ft6146, 0x46)] {
        let chip = shared(Model::with_variant(v));
        let mut drv = Ft6336u::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
        assert_eq!(block_on(drv.chip_id()), Ok(id), "{v:?}");
        chip.lock().unwrap().touch(0, 300, 250, true);
        chip.lock().unwrap().touch(1, 10, 20, true);
        let r = block_on(drv.touches::<5>()).unwrap();
        assert_eq!(r.points(), &[Point { id: 0, x: 300, y: 250 }, Point { id: 1, x: 10, y: 20 }], "{v:?}");
        chip.lock().unwrap().touch(0, 0, 0, false);
        chip.lock().unwrap().touch(1, 0, 0, false);
        assert!(chip.lock().unwrap().int_low(), "the lift is still to be read");
        assert!(!block_on(drv.touches::<5>()).unwrap().pressed());
        assert!(!chip.lock().unwrap().int_low(), "{v:?}: read, INT rises");
    }
}

#[test]
fn ft5x06_has_five_points() {
    let chip = shared(Model::with_variant(Variant::Ft5x06));
    let mut drv = Ft6336u::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
    for i in 0..5u16 {
        chip.lock().unwrap().touch(i as usize, 10 * i, 20 * i, true);
    }
    let r = block_on(drv.touches::<5>()).unwrap();
    assert_eq!(r.points().len(), 5);
    assert_eq!(r.points()[4], Point { id: 4, x: 40, y: 80 });
}

#[test]
fn the_first_point_read_still_works() {
    let chip = shared(Model::new());
    let mut drv = Ft6336u::new(Bus::default().with(ADDRESS, &chip), ADDRESS);
    chip.lock().unwrap().touch(0, 123, 45, true);
    let r = block_on(drv.read()).unwrap();
    assert_eq!((r.count, r.x, r.y), (1, 123, 45));
}
