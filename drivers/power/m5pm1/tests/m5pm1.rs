use m5pm1::{KeyPresses, M5pm1, ModifyError, PowerSource, Switch, DEVICE_TYPE};
use testkit::{block_on, BusFault, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x6E;

fn chip() -> (RegI2c, M5pm1<RegI2c>) {
    let bus = RegI2c::with_device(ADDR);
    for (r, v) in [
        (0x00, 0x50),
        (0x01, 0x20),
        (0x02, 0x05),
        (0x03, 0x06),
        (0x06, 0x17),
        (0x13, 0x1F),
    ] {
        bus.set(ADDR, r, v);
    }
    let pm = M5pm1::new(bus.clone(), ADDR);
    (bus, pm)
}

#[test]
fn begin_reads_the_id_then_sleep_and_watchdog_off() {
    let (bus, mut pm) = chip();
    bus.set(ADDR, 0x09, 0x13);
    bus.set(ADDR, 0x0A, 30);
    assert_eq!(
        block_on(pm.begin()).unwrap(),
        [DEVICE_TYPE, 0x20, 0x05, 0x06]
    );
    assert_eq!(bus.writes_to(ADDR), vec![(0x09, 0x00), (0x0A, 0x00)]);
    assert_eq!(bus.0.borrow().transactions[0], (ADDR, vec![0x00], 4));
}

#[test]
fn begin_wakes_a_sleeping_chip_with_a_second_read() {
    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(0);
    bus.answer(&[0x50, 0x20, 0x05, 0x06]);
    let mut pm = M5pm1::new(bus.clone(), ADDR);
    assert_eq!(block_on(pm.begin()).unwrap()[0], 0x50);
    let bus = RegI2c::default();
    assert_eq!(block_on(M5pm1::new(bus, ADDR).begin()), Err(BusFault));
}

#[test]
fn switches_and_keep_on() {
    let (bus, pm) = chip();
    let mut pm = pm.with_keep_on(Switch::Dcdc.bit());
    block_on(pm.set_switch(Switch::Boost, true)).unwrap();
    assert_eq!(bus.get(ADDR, 0x06), 0x1F);
    block_on(pm.set_switch(Switch::Dcdc, false)).unwrap();
    block_on(pm.set_switch(Switch::Charge, false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x06), 0x1E, "the DC-DC stays on");
    assert_eq!(
        [
            Switch::Charge,
            Switch::Dcdc,
            Switch::Ldo,
            Switch::Boost,
            Switch::Led
        ]
        .map(Switch::bit),
        [1, 2, 4, 8, 16]
    );
}

/// The StickS3 (xiaozhi): G2 (LCD and audio supply) and G3 (amplifier) outputs; G0 (charger)
/// an input.
#[test]
fn init_pins_makes_push_pull_gpio_outputs() {
    let (bus, mut pm) = chip();
    bus.set(ADDR, 0x16, 0xFF); // every pin in a special function
    bus.set(ADDR, 0x17, 0x03);
    block_on(pm.init_pins(0b1100, 0b0100)).unwrap();
    assert_eq!(bus.get(ADDR, 0x11), 0b0100);
    assert_eq!(bus.get(ADDR, 0x13), 0x13, "G2, G3 push-pull");
    assert_eq!(bus.get(ADDR, 0x16), 0x0F, "G2, G3 plain GPIOs");
    assert_eq!(bus.get(ADDR, 0x17), 0x03, "G4 untouched");
    assert_eq!(bus.get(ADDR, 0x10), 0b1100);
    let regs: Vec<u8> = bus.writes_to(ADDR).iter().map(|w| w.0).collect();
    assert_eq!(regs, [0x11, 0x13, 0x16, 0x10], "latch first, mode last");
    block_on(pm.init_pins(0x10, 0x10)).unwrap();
    assert_eq!(bus.get(ADDR, 0x17), 0x00);
    block_on(pm.set_pin(3, true)).unwrap();
    assert_eq!(bus.get(ADDR, 0x11), 0b1_1100);
    bus.set(ADDR, 0x12, 0xEE);
    assert_eq!(block_on(pm.pins()).unwrap(), 0x0E);
    assert!(!block_on(pm.pin(0)).unwrap());
}

#[test]
fn voltages_and_source() {
    let (bus, mut pm) = chip();
    for (r, v) in [(0x22, 4100u16), (0x24, 5020)] {
        bus.set(ADDR, r, v as u8);
        bus.set(ADDR, r + 1, (v >> 8) as u8);
    }
    bus.set(ADDR, 0x04, 0x05);
    assert_eq!(block_on(pm.battery_mv()).unwrap(), 4100);
    assert_eq!(block_on(pm.vin_mv()).unwrap(), 5020);
    assert_eq!(
        block_on(pm.power_source()).unwrap(),
        PowerSource {
            vin: true,
            vinout: false,
            battery: true
        }
    );
}

#[test]
fn key_clicks_are_cleared_by_writing_zero_to_them() {
    let bus = ScriptI2c::default();
    let mut pm = M5pm1::new(bus.clone(), ADDR);
    bus.answer(&[0x03]); // a click and the wake-up flag
    assert_eq!(
        block_on(pm.take_key_presses()).unwrap(),
        KeyPresses {
            single: true,
            double: false
        }
    );
    assert_eq!(bus.ops()[2], I2cOp::Write(ADDR, vec![0x42, 0x06]));
    bus.answer(&[0x02]);
    assert_eq!(
        block_on(pm.take_key_presses()).unwrap(),
        KeyPresses::default()
    );
    assert_eq!(bus.ops().len(), 5, "nothing to clear");
}

#[test]
fn power_off_and_faults() {
    let (bus, mut pm) = chip();
    block_on(pm.power_off()).unwrap();
    assert_eq!(bus.writes_to(ADDR), vec![(0x0C, 0xA1)]);
    let mut pm = M5pm1::new(RegI2c::default(), ADDR);
    assert_eq!(
        block_on(pm.set_switch(Switch::Led, true)),
        Err(ModifyError::Read(BusFault))
    );
}
