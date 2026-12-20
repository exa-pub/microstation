use axp2101::{Axp2101, KeyPresses, ModifyError, PowerStatus, Rail, CHIP_ID};
use testkit::{block_on, BusFault, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x34;

fn reg_bus() -> (RegI2c, Axp2101<RegI2c>) {
    let bus = RegI2c::with_device(ADDR);
    (bus.clone(), Axp2101::new(bus, ADDR))
}

const ALL: [Rail; 14] = [
    Rail::Dcdc1,
    Rail::Dcdc2,
    Rail::Dcdc3,
    Rail::Dcdc4,
    Rail::Dcdc5,
    Rail::Aldo1,
    Rail::Aldo2,
    Rail::Aldo3,
    Rail::Aldo4,
    Rail::Bldo1,
    Rail::Bldo2,
    Rail::Cpusldo,
    Rail::Dldo1,
    Rail::Dldo2,
];

#[test]
fn write_and_read_framing() {
    let bus = ScriptI2c::default();
    let mut a = Axp2101::new(bus.clone(), ADDR);
    block_on(a.write(0x27, 0x00)).unwrap();
    bus.answer(&[0x4a]);
    assert_eq!(block_on(a.chip_id()).unwrap(), CHIP_ID);
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x27, 0x00]),
            I2cOp::Write(ADDR, vec![0x03]),
            I2cOp::Read(ADDR, 1),
        ]
    );
}

#[test]
fn rail_enables_are_bits_of_0x80_0x90_0x91() {
    let enables: Vec<_> = ALL.iter().map(|r| r.enable()).collect();
    assert_eq!(
        enables,
        vec![
            (0x80, 0x01),
            (0x80, 0x02),
            (0x80, 0x04),
            (0x80, 0x08),
            (0x80, 0x10),
            (0x90, 0x01),
            (0x90, 0x02),
            (0x90, 0x04),
            (0x90, 0x08),
            (0x90, 0x10),
            (0x90, 0x20),
            (0x90, 0x40),
            (0x90, 0x80),
            (0x91, 0x01),
        ]
    );
    let regs: Vec<_> = ALL.iter().map(|r| r.voltage().0).collect();
    assert_eq!(
        regs,
        vec![0x82, 0x83, 0x84, 0x85, 0x86, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a]
    );
}

#[test]
fn voltage_codes_per_rail() {
    // DCDC1: 1.5..3.4 V in 100 mV
    assert_eq!(Rail::Dcdc1.code(3300), 18);
    assert_eq!(Rail::Dcdc1.code(1000), 0);
    assert_eq!(Rail::Dcdc1.code(3900), 19);
    // DCDC2..4: 10 mV to 1.2 V, then 20 mV; DCDC3 on in 100 mV to 3.4 V
    assert_eq!(Rail::Dcdc2.code(500), 0);
    assert_eq!(Rail::Dcdc2.code(1200), 70);
    assert_eq!(Rail::Dcdc2.code(1210), 70, "in the gap: the step below");
    assert_eq!(Rail::Dcdc2.code(1220), 71);
    assert_eq!(Rail::Dcdc2.code(1540), 87);
    assert_eq!(Rail::Dcdc2.code(3300), 87);
    assert_eq!(Rail::Dcdc3.code(1600), 88);
    assert_eq!(Rail::Dcdc3.code(3300), 105);
    assert_eq!(Rail::Dcdc3.code(3400), 106);
    assert_eq!(Rail::Dcdc4.code(1840), 102);
    // DCDC5: 1.4..3.7 V
    assert_eq!(Rail::Dcdc5.code(3300), 19);
    // LDOs: 0.5 V + 100 mV (DLDO1 to 3.4 V), CPUSLDO and DLDO2 in 50 mV to 1.4 V
    assert_eq!(Rail::Aldo1.code(3300), 28);
    assert_eq!(Rail::Bldo1.code(2550), 20, "rounded down");
    assert_eq!(Rail::Bldo2.code(3500), 30);
    assert_eq!(Rail::Dldo1.code(3500), 29);
    assert_eq!(Rail::Cpusldo.code(1000), 10);
    assert_eq!(Rail::Dldo2.code(3300), 18);
    assert_eq!(Rail::Aldo4.code(100), 0);
}

#[test]
fn rails_switch_their_bit_and_keep_the_rest() {
    let (bus, mut a) = reg_bus();
    bus.set(ADDR, 0x90, 0x01);
    block_on(a.set_rail(Rail::Bldo1, true)).unwrap();
    block_on(a.set_rail(Rail::Aldo4, true)).unwrap();
    assert_eq!(bus.get(ADDR, 0x90), 0x19);
    block_on(a.set_rail(Rail::Aldo1, false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x90), 0x18);
    block_on(a.set_rail(Rail::Dldo2, true)).unwrap();
    assert_eq!(bus.get(ADDR, 0x91), 0x01);
    block_on(a.set_rail(Rail::Dcdc3, true)).unwrap();
    assert_eq!(bus.get(ADDR, 0x80), 0x04);
}

#[test]
fn rail_voltage_keeps_the_dvm_bit() {
    let (bus, mut a) = reg_bus();
    bus.set(ADDR, 0x84, 0x80 | 50);
    block_on(a.set_rail_mv(Rail::Dcdc3, 3300)).unwrap();
    assert_eq!(bus.get(ADDR, 0x84), 0x80 | 105);
    bus.set(ADDR, 0x96, 0xe0 | 13);
    block_on(a.set_rail_mv(Rail::Bldo1, 3300)).unwrap();
    assert_eq!(bus.get(ADDR, 0x96), 0xe0 | 28);
}

#[test]
fn keep_on_bits_are_set_in_0x80_only() {
    let (bus, a) = reg_bus();
    let mut a = a.with_keep_on(0x01);
    bus.set(ADDR, 0x80, 0x00); // read as 0, or a caller clearing DCDC1
    block_on(a.modify(0x80, 0xff, 0x00)).unwrap();
    assert_eq!(bus.get(ADDR, 0x80), 0x01);
    block_on(a.set_rail(Rail::Dcdc1, false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x80), 0x01);
    bus.set(ADDR, 0x90, 0x01);
    block_on(a.set_rail(Rail::Aldo1, false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x90), 0x00);
}

/// A bus whose next `fails` transactions fail, then passes on to a script.
struct Failing(ScriptI2c, u8);

impl embedded_hal_async::i2c::ErrorType for Failing {
    type Error = BusFault;
}

impl embedded_hal_async::i2c::I2c for Failing {
    async fn transaction(
        &mut self,
        address: u8,
        ops: &mut [embedded_hal::i2c::Operation<'_>],
    ) -> Result<(), BusFault> {
        if self.1 > 0 {
            self.1 -= 1;
            return Err(BusFault);
        }
        self.0.transaction(address, ops).await
    }
}

#[test]
fn modify_retries_once_and_writes_nothing_when_both_reads_fail() {
    let bus = ScriptI2c::default();
    let mut a = Axp2101::new(Failing(bus.clone(), 2), ADDR).with_keep_on(0x01);
    assert_eq!(
        block_on(a.set_rail(Rail::Dcdc2, false)),
        Err(ModifyError::Read(BusFault))
    );
    assert_eq!(bus.ops(), vec![]);
    let mut a = Axp2101::new(Failing(bus.clone(), 1), ADDR);
    bus.answer(&[0x1f]);
    block_on(a.set_rail(Rail::Dcdc2, false)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x80]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x80, 0x1d]),
        ]
    );
}

#[test]
fn power_status_bits() {
    let bus = ScriptI2c::default();
    let mut a = Axp2101::new(bus.clone(), ADDR);
    bus.answer(&[0x38, 0x3a]); // VBUS, battery; direction 01 = charging
    assert_eq!(
        block_on(a.power_status()).unwrap(),
        PowerStatus {
            vbus: true,
            battery: true,
            charging: true
        }
    );
    bus.answer(&[0x18, 0x55]); // battery only, discharging
    assert_eq!(
        block_on(a.power_status()).unwrap(),
        PowerStatus {
            vbus: false,
            battery: true,
            charging: false
        }
    );
    assert_eq!(
        bus.ops()[..2],
        [I2cOp::Write(ADDR, vec![0x00]), I2cOp::Read(ADDR, 2)]
    );
}

#[test]
fn battery_voltage_and_percent() {
    let bus = ScriptI2c::default();
    let mut a = Axp2101::new(bus.clone(), ADDR);
    bus.answer(&[0xd0, 0x08]); // the top two bits are not part of the value
    assert_eq!(block_on(a.battery_mv()).unwrap(), 0x1008);
    bus.answer(&[77]);
    assert_eq!(block_on(a.battery_percent()).unwrap(), 77);
    bus.answer(&[0xff]);
    assert_eq!(block_on(a.battery_percent()).unwrap(), 100);
    assert_eq!(
        bus.ops()[..4],
        [
            I2cOp::Write(ADDR, vec![0x34]),
            I2cOp::Read(ADDR, 2),
            I2cOp::Write(ADDR, vec![0xa4]),
            I2cOp::Read(ADDR, 1),
        ]
    );
}

#[test]
fn key_presses_are_taken_and_cleared() {
    let bus = ScriptI2c::default();
    let mut a = Axp2101::new(bus.clone(), ADDR);
    bus.answer(&[0x8b]); // short press, plus flags that are not the key's
    assert_eq!(
        block_on(a.take_key_presses()).unwrap(),
        KeyPresses {
            short: true,
            long: false
        }
    );
    bus.answer(&[0x00]);
    assert_eq!(
        block_on(a.take_key_presses()).unwrap(),
        KeyPresses::default()
    );
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x49]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x49, 0x08]),
            I2cOp::Write(ADDR, vec![0x49]),
            I2cOp::Read(ADDR, 1),
        ]
    );
}

#[test]
fn charger_and_power_off() {
    let (bus, mut a) = reg_bus();
    bus.set(ADDR, 0x18, 0x0d);
    block_on(a.set_charging(true)).unwrap();
    assert_eq!(bus.get(ADDR, 0x18), 0x0f);
    block_on(a.set_charging(false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x18), 0x0d);
    bus.set(ADDR, 0x10, 0x30);
    block_on(a.power_off()).unwrap();
    assert_eq!(bus.get(ADDR, 0x10), 0x31);
}

#[test]
fn read_errors_are_returned() {
    let bus = ScriptI2c::default();
    let mut a = Axp2101::new(bus.clone(), ADDR);
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(block_on(a.battery_mv()), Err(BusFault));
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(block_on(a.take_key_presses()), Err(BusFault));
    assert_eq!(bus.ops(), vec![]);
}
