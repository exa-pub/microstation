use axp192::{dcdc_code, Axp192, Dcdc, ModifyError, Output, PowerStatus};
use testkit::{block_on, BusFault, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x34;

fn reg_bus() -> (RegI2c, Axp192<RegI2c>) {
    let bus = RegI2c::with_device(ADDR);
    (bus.clone(), Axp192::new(bus, ADDR))
}

#[test]
fn write_is_one_two_byte_write() {
    let bus = ScriptI2c::default();
    let mut a = Axp192::new(bus.clone(), ADDR);
    block_on(a.write(0x35, 0xa2)).unwrap();
    assert_eq!(bus.ops(), vec![I2cOp::Write(ADDR, vec![0x35, 0xa2])]);
}

#[test]
fn read_is_one_write_read() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x12, 0x34, 0x56]);
    let mut a = Axp192::new(bus.clone(), ADDR);
    let mut b = [0u8; 3];
    block_on(a.read(0x78, &mut b)).unwrap();
    assert_eq!(b, [0x12, 0x34, 0x56]);
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(ADDR, vec![0x78]), I2cOp::Read(ADDR, 3)]
    );
}

#[test]
fn modify_reads_then_writes_old_and_not_clear_or_set() {
    let bus = ScriptI2c::default();
    bus.answer(&[0b1010_1100]);
    let mut a = Axp192::new(bus.clone(), ADDR);
    block_on(a.modify(0x95, 0x8c, 0x84)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x95]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x95, 0b1010_0100]),
        ]
    );
}

#[test]
fn modify_retries_a_failed_read_once() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x0f]);
    bus.0.borrow_mut().fail_at = Some(0);
    let mut a = Axp192::new(bus.clone(), ADDR);
    block_on(a.modify(0x31, 0x07, 0x04)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x31]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x31, 0x0c]),
        ]
    );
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
fn modify_writes_nothing_when_both_reads_fail() {
    let bus = ScriptI2c::default();
    let mut a = Axp192::new(Failing(bus.clone(), 2), ADDR).with_keep_on(0x01);
    assert_eq!(
        block_on(a.modify(0x12, 0x02, 0x00)),
        Err(ModifyError::Read(BusFault))
    );
    // no third read, no write (a 0 taken for 0x12 would switch every output off)
    bus.answer(&[0x4f]);
    block_on(a.modify(0x12, 0x02, 0x00)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x12]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x12, 0x4d]),
        ]
    );
}

#[test]
fn modify_reports_a_failed_write() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x00]);
    bus.0.borrow_mut().fail_at = Some(1);
    let mut a = Axp192::new(bus.clone(), ADDR);
    assert_eq!(
        block_on(a.modify(0x30, 0xff, 0x80)),
        Err(ModifyError::Write(BusFault))
    );
}

#[test]
fn keep_on_bits_are_set_in_register_0x12_only() {
    let (bus, a) = reg_bus();
    let mut a = a.with_keep_on(0x01);
    bus.set(ADDR, 0x12, 0x00); // a register read as 0 (or a caller clearing DCDC1)
    block_on(a.modify(0x12, 0xff, 0x00)).unwrap();
    assert_eq!(bus.get(ADDR, 0x12), 0x01);
    block_on(a.set_output(Output::Dcdc1, false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x12), 0x01);
    // other registers are not touched by the mask
    bus.set(ADDR, 0x94, 0x07);
    block_on(a.modify(0x94, 0x01, 0x00)).unwrap();
    assert_eq!(bus.get(ADDR, 0x94), 0x06);
}

#[test]
fn without_keep_on_0x12_is_plain() {
    let (bus, mut a) = reg_bus();
    bus.set(ADDR, 0x12, 0x4f);
    block_on(a.modify(0x12, 0x4f, 0x46)).unwrap();
    assert_eq!(bus.writes_to(ADDR), vec![(0x12, 0x46)]);
}

#[test]
fn outputs_are_the_bits_of_0x12() {
    let (bus, a) = reg_bus();
    let mut a = a.with_keep_on(0x01);
    bus.set(ADDR, 0x12, 0x47);
    block_on(a.set_output(Output::Dcdc3, false)).unwrap(); // backlight off
    assert_eq!(bus.get(ADDR, 0x12), 0x45);
    block_on(a.set_output(Output::Ldo3, true)).unwrap(); // motor on
    assert_eq!(bus.get(ADDR, 0x12), 0x4d);
    block_on(a.set_output(Output::Ldo3, false)).unwrap();
    block_on(a.set_output(Output::Dcdc2, true)).unwrap();
    block_on(a.set_output(Output::Exten, false)).unwrap();
    block_on(a.set_output(Output::Ldo2, false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x12), 0x11);
    assert_eq!(
        [
            Output::Dcdc1,
            Output::Dcdc3,
            Output::Ldo2,
            Output::Ldo3,
            Output::Dcdc2,
            Output::Exten
        ]
        .map(|o| o as u8),
        [0x01, 0x02, 0x04, 0x08, 0x10, 0x40]
    );
}

#[test]
fn dcdc_voltages() {
    assert_eq!(dcdc_code(3350), 106);
    assert_eq!(dcdc_code(2800), 84);
    assert_eq!(dcdc_code(700), 0);
    assert_eq!(dcdc_code(2500 + 8 * 37), 83); // a backlight step: 2796 mV rounds down
    let (bus, mut a) = reg_bus();
    block_on(a.set_dcdc_mv(Dcdc::Dcdc1, 3350)).unwrap();
    block_on(a.set_dcdc_mv(Dcdc::Dcdc2, 1250)).unwrap();
    block_on(a.set_dcdc_mv(Dcdc::Dcdc3, 3300)).unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        vec![(0x26, 106), (0x23, 22), (0x27, 104)]
    );
}

#[test]
fn gpio_levels_are_bits_of_0x94() {
    let bus = ScriptI2c::default();
    let mut a = Axp192::new(bus.clone(), ADDR).with_keep_on(0x01);
    bus.answer(&[0xf9]);
    block_on(a.set_gpio_level(2, true)).unwrap();
    bus.answer(&[0x04]);
    block_on(a.set_gpio_level(2, false)).unwrap();
    bus.answer(&[0x00]);
    block_on(a.set_gpio_level(0, true)).unwrap();
    let writes: Vec<_> = bus
        .ops()
        .into_iter()
        .filter(|o| matches!(o, I2cOp::Write(_, b) if b.len() == 2))
        .collect();
    assert_eq!(
        writes,
        vec![
            I2cOp::Write(ADDR, vec![0x94, 0xfd]),
            I2cOp::Write(ADDR, vec![0x94, 0x00]),
            I2cOp::Write(ADDR, vec![0x94, 0x01]),
        ]
    );
}

#[test]
fn pwm1_duty_is_a_write_of_0x9a() {
    let bus = ScriptI2c::default();
    let mut a = Axp192::new(bus.clone(), ADDR);
    block_on(a.set_pwm1_duty(0xff)).unwrap();
    block_on(a.set_pwm1_duty(0)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x9a, 0xff]),
            I2cOp::Write(ADDR, vec![0x9a, 0x00])
        ]
    );
}

#[test]
fn power_status_bits() {
    let bus = ScriptI2c::default();
    let mut a = Axp192::new(bus.clone(), ADDR);
    bus.answer(&[0x80, 0x20]);
    assert_eq!(
        block_on(a.power_status()).unwrap(),
        PowerStatus {
            acin: true,
            vbus: false,
            battery: true
        }
    );
    bus.answer(&[0x7f & !0x20, 0xdf]);
    assert_eq!(
        block_on(a.power_status()).unwrap(),
        PowerStatus {
            acin: false,
            vbus: false,
            battery: false
        }
    );
    bus.answer(&[0x20, 0x00]);
    assert_eq!(
        block_on(a.power_status()).unwrap(),
        PowerStatus {
            acin: false,
            vbus: true,
            battery: false
        }
    );
    assert_eq!(
        bus.ops()[..2],
        [I2cOp::Write(ADDR, vec![0x00]), I2cOp::Read(ADDR, 2)]
    );
}

#[test]
fn battery_voltage() {
    let bus = ScriptI2c::default();
    let mut a = Axp192::new(bus.clone(), ADDR);
    // 0xE9 << 4 | 0x3 = 3731 steps of 1.1 mV = 4104 mV; the high nibble of 0x79 is ignored
    bus.answer(&[0xE9, 0xF3]);
    assert_eq!(block_on(a.battery_mv()).unwrap(), 4104);
    bus.answer(&[0xFF, 0x0F]);
    assert_eq!(block_on(a.battery_mv()).unwrap(), 4504);
    assert_eq!(
        bus.ops()[..2],
        [I2cOp::Write(ADDR, vec![0x78]), I2cOp::Read(ADDR, 2)]
    );
}

#[test]
fn read_errors_are_returned() {
    let bus = ScriptI2c::default();
    let mut a = Axp192::new(bus.clone(), ADDR);
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(block_on(a.battery_mv()), Err(BusFault));
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(block_on(a.power_status()), Err(BusFault));
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(block_on(a.write(0x82, 0xff)), Err(BusFault));
    assert_eq!(bus.ops(), vec![]);
}

#[test]
fn gpio3_and_gpio4_are_bits_of_0x96() {
    // the Core2's panel reset: GPIO4 low, then high, the other bits kept
    let bus = ScriptI2c::default();
    let mut a = Axp192::new(bus.clone(), ADDR);
    bus.answer(&[0x07]);
    block_on(a.set_gpio_level(4, false)).unwrap();
    bus.answer(&[0x05]);
    block_on(a.set_gpio_level(4, true)).unwrap();
    bus.answer(&[0x00]);
    block_on(a.set_gpio_level(3, true)).unwrap();
    let writes: Vec<_> = bus
        .ops()
        .into_iter()
        .filter(|o| matches!(o, I2cOp::Write(_, b) if b.len() == 2))
        .collect();
    assert_eq!(
        writes,
        vec![
            I2cOp::Write(ADDR, vec![0x96, 0x05]),
            I2cOp::Write(ADDR, vec![0x96, 0x07]),
            I2cOp::Write(ADDR, vec![0x96, 0x01]),
        ]
    );
}
