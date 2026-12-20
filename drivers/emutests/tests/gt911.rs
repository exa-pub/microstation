//! The gt911 driver against m5emu's Goodix model: GT911 and GT1151, both addresses.
use chips::touch::gt911::{Gt911 as Model, Gt911At, Variant as ModelVariant};
use emutests::{block_on, shared, Bus, Line, NoDelay, Shared};
use gt911::{reset_select_address, Gt911, Point, Variant, ADDR, ADDR_BACKUP};

/// The chip on the bus at both of its addresses, as a board wires it.
fn bus(chip: &Shared<Model>) -> Bus {
    Bus::default().with(ADDR, &shared(Gt911At::new(chip, ADDR))).with(ADDR_BACKUP, &shared(Gt911At::new(chip, ADDR_BACKUP)))
}

/// The driver's reset sequence on the model's RST and INT lines.
fn strap(chip: &Shared<Model>, addr: u8) {
    let (c1, c2) = (chip.clone(), chip.clone());
    let mut rst = Line(move |l| c1.lock().unwrap().set_reset(!l));
    let mut int = Line(move |l| c2.lock().unwrap().int_driven(Some(l)));
    block_on(reset_select_address(&mut rst, &mut int, addr, &mut NoDelay)).unwrap();
    chip.lock().unwrap().int_driven(None); // INT becomes an input
}

#[test]
fn int_at_reset_selects_the_address() {
    let chip = shared(Model::new(ModelVariant::Gt911, 320, 240));
    for addr in [ADDR_BACKUP, ADDR, ADDR_BACKUP] {
        strap(&chip, addr);
        assert_eq!(chip.lock().unwrap().addr, addr);
        let other = if addr == ADDR { ADDR_BACKUP } else { ADDR };
        assert!(block_on(Gt911::new(bus(&chip), other, Variant::Gt911).probe()).is_err(), "0x{other:02x} silent");
        let info = block_on(Gt911::new(bus(&chip), addr, Variant::Gt911).probe()).unwrap();
        assert_eq!((&info.product_id, info.x_max, info.y_max), (b"911\0", 320, 240));
    }
}

#[test]
fn gt911_touches_and_lift() {
    let chip = shared(Model::new(ModelVariant::Gt911, 800, 480));
    strap(&chip, ADDR_BACKUP);
    let mut drv = Gt911::new(bus(&chip), ADDR_BACKUP, Variant::Gt911);
    chip.lock().unwrap().advance(0);
    assert_eq!(block_on(drv.read::<5>()), Ok(None));
    chip.lock().unwrap().touch(0, 400, 240, true);
    chip.lock().unwrap().touch(1, 10, 470, true);
    // the first report (one finger) was made before the second finger landed
    let r = block_on(drv.read::<5>()).unwrap().unwrap();
    assert_eq!(r.points(), &[Point { id: 0, x: 400, y: 240 }]);
    let r = block_on(drv.read::<5>()).unwrap().unwrap();
    assert_eq!(r.points(), &[Point { id: 0, x: 400, y: 240 }, Point { id: 1, x: 10, y: 470 }]);
    assert_eq!(block_on(drv.read::<5>()), Ok(None), "acknowledged; nothing new");
    chip.lock().unwrap().touch(0, 0, 0, false);
    let r = block_on(drv.read::<5>()).unwrap().unwrap();
    assert_eq!(r.points(), &[Point { id: 1, x: 10, y: 470 }], "one lifted");
    chip.lock().unwrap().touch(1, 0, 0, false);
    let r = block_on(drv.read::<5>()).unwrap().unwrap();
    assert!(!r.pressed(), "the lift");
}

#[test]
fn gt911_touch_key() {
    let chip = shared(Model::new(ModelVariant::Gt911, 320, 240));
    let mut drv = Gt911::new(bus(&chip), ADDR, Variant::Gt911);
    chip.lock().unwrap().key(0, true);
    assert_eq!(block_on(drv.read::<5>()).unwrap().unwrap().keys, 1);
    chip.lock().unwrap().key(0, false);
    assert_eq!(block_on(drv.read::<5>()).unwrap().unwrap().keys, 0);
}

#[test]
fn gt911_configuration_with_checksum_is_taken() {
    let chip = shared(Model::new(ModelVariant::Gt911, 480, 272));
    let mut drv = Gt911::new(bus(&chip), ADDR, Variant::Gt911);
    let mut cfg = [0u8; 186];
    block_on(drv.read_config(&mut cfg)).unwrap();
    cfg[6] = (cfg[6] & !3) | 2; // INT: low level while a report waits
    block_on(drv.write_config(&mut cfg)).unwrap();
    let mut fresh = [0u8; 1];
    block_on(drv.read_regs(0x8100, &mut fresh)).unwrap();
    assert_eq!(fresh, [0], "the model took it");
    chip.lock().unwrap().touch(0, 5, 5, true);
    assert!(chip.lock().unwrap().int_low());
    block_on(drv.read::<1>()).unwrap();
    assert!(!chip.lock().unwrap().int_low(), "level mode: released by the acknowledge");
}

#[test]
fn gt1151_report_checksum_and_configuration() {
    let chip = shared(Model::new(ModelVariant::Gt1151, 1024, 600));
    strap(&chip, ADDR_BACKUP);
    let mut drv = Gt911::new(bus(&chip), ADDR_BACKUP, Variant::Gt1151);
    let info = block_on(drv.probe()).unwrap();
    assert_eq!((&info.product_id, info.x_max, info.y_max), (b"1151", 1024, 600));
    chip.lock().unwrap().touch(3, 1000, 590, true);
    let r = block_on(drv.read::<10>()).unwrap().unwrap();
    assert_eq!(r.points(), &[Point { id: 3, x: 1000, y: 590 }]);

    let mut cfg = [0u8; 240];
    block_on(drv.read_config(&mut cfg)).unwrap();
    cfg[6] = (cfg[6] & !3) | 2;
    block_on(drv.write_config(&mut cfg)).unwrap();
    let mut fresh = [0u8; 1];
    block_on(drv.read_regs(0x813F, &mut fresh)).unwrap();
    assert_eq!(fresh, [0], "the 16-bit checksum passed");
}
