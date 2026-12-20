//! The m5pm1 driver against m5emu's M5PM1 stub (the StickS3's wiring).
//!
//! The stub has the ID, the power configuration as a register, the five GPIOs, the battery and
//! input voltages. Not modelled: the power key and its interrupt flags, sleep, the watchdog,
//! power-off (SYS_CMD is stored only), the open-drain default of the GPIOs (the stub starts
//! push-pull).
use chips::io_expander::IoExpander;
use chips::power::m5pm1::{M5pm1 as Model, ADDRESS};
use emutests::{shared, Bus, Shared};
use m5pm1::{M5pm1, PowerSource, Switch, CMD_POWER_OFF, DEVICE_TYPE};
use testkit::block_on;

const CHARGING: u8 = 0;
const POWER: u8 = 2;
const PA: u8 = 3;

fn pmic() -> (Shared<Model>, M5pm1<Bus>) {
    let m = shared(Model::new());
    let drv = M5pm1::new(Bus::default().with(ADDRESS, &m), ADDRESS);
    (m, drv)
}

#[test]
fn begin_finds_the_chip_and_stops_sleep_and_watchdog() {
    let (m, mut pm) = pmic();
    m.lock().unwrap().regs[0x09] = 0x05;
    m.lock().unwrap().regs[0x0A] = 10;
    assert_eq!(block_on(pm.begin()).unwrap()[..2], [DEVICE_TYPE, 0x20]);
    let m = m.lock().unwrap();
    assert_eq!((m.regs[0x09], m.regs[0x0A]), (0, 0));
}

/// xiaozhi's StickS3: G2 (the LCD and audio supply) and G3 (the amplifier) driven high, G0
/// (the charger's status) read.
#[test]
fn sticks3_gpios() {
    let (m, mut pm) = pmic();
    block_on(pm.init_pins(1 << POWER | 1 << PA, 1 << POWER)).unwrap();
    assert_eq!(m.lock().unwrap().output(POWER), Some(true));
    assert_eq!(m.lock().unwrap().output(PA), Some(false));
    block_on(pm.set_pin(PA, true)).unwrap();
    assert_eq!(m.lock().unwrap().output(PA), Some(true));
    assert_eq!(m.lock().unwrap().output(CHARGING), None);
    assert!(block_on(pm.pin(CHARGING)).unwrap(), "not charging");
    m.lock().unwrap().set_input(CHARGING, false);
    assert!(!block_on(pm.pin(CHARGING)).unwrap());
    assert_eq!(block_on(pm.pins()).unwrap() & 0b1100, 0b1100);
}

#[test]
fn voltages_and_source() {
    let (m, mut pm) = pmic();
    assert_eq!(block_on(pm.battery_mv()).unwrap(), 4100);
    assert_eq!(block_on(pm.vin_mv()).unwrap(), 5000);
    m.lock().unwrap().set_vbat_mv(3700);
    assert_eq!(block_on(pm.battery_mv()).unwrap(), 3700);
    assert_eq!(
        block_on(pm.power_source()).unwrap(),
        PowerSource {
            vin: true,
            vinout: false,
            battery: false
        }
    );
}

#[test]
fn switches_keep_on_and_power_off() {
    let (m, pm) = pmic();
    let mut pm = pm.with_keep_on(Switch::Dcdc.bit());
    block_on(pm.set_switch(Switch::Boost, true)).unwrap();
    block_on(pm.set_switch(Switch::Dcdc, false)).unwrap();
    assert_eq!(m.lock().unwrap().regs[0x06], 0x0E, "boost on, DC-DC kept");
    block_on(pm.power_off()).unwrap();
    assert_eq!(m.lock().unwrap().regs[0x0C], CMD_POWER_OFF);
}
