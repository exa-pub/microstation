//! The axp2101 driver against m5emu's AXP2101 model (which also stands in for the TG28).
//!
//! Modelled: the rail enables and LDO voltages, status, the battery ADC and gauge, the power
//! key's interrupts, power-off. Not modelled: DC-DC voltages (registers only), CPUSLDO's and
//! DLDO2's 50 mV steps, ADC and gauge enables (always on), and parts behind a rail still ACK
//! while it is off (only m5emu's board wiring gates panels and amplifiers, not this test).
use axp2101::{Axp2101, KeyPresses, Rail, CHIP_ID};
use chips::power::axp2101::{Axp2101 as Model, Ldo};
use chips::power::PowerChip;
use emutests::{shared, Bus, Shared};
use testkit::block_on;

const ADDR: u8 = 0x34;

fn pmic() -> (Shared<Model>, Axp2101<Bus>) {
    let m = shared(Model::new());
    let drv = Axp2101::new(Bus::default().with(ADDR, &m), ADDR).with_keep_on(0x01);
    (m, drv)
}

#[test]
fn identifies_itself() {
    let (_, mut a) = pmic();
    assert_eq!(block_on(a.chip_id()).unwrap(), CHIP_ID);
}

#[test]
fn absent_chip_is_an_error() {
    let m = shared(Model::new());
    let mut a = Axp2101::new(Bus::default().with(0x35, &m), ADDR);
    assert!(block_on(a.chip_id()).is_err());
    assert!(block_on(a.set_rail(Rail::Aldo1, true)).is_err());
}

#[test]
fn ldos_switch_at_their_voltage() {
    let (m, mut a) = pmic();
    for (rail, ldo) in [
        (Rail::Aldo1, Ldo::Aldo1),
        (Rail::Aldo2, Ldo::Aldo2),
        (Rail::Aldo3, Ldo::Aldo3),
        (Rail::Aldo4, Ldo::Aldo4),
        (Rail::Bldo1, Ldo::Bldo1),
        (Rail::Bldo2, Ldo::Bldo2),
        (Rail::Dldo1, Ldo::Dldo1),
    ] {
        assert_eq!(m.lock().unwrap().ldo_mv(ldo), 0, "{rail:?} starts off");
        block_on(a.set_rail_mv(rail, 2800)).unwrap();
        block_on(a.set_rail(rail, true)).unwrap();
        assert_eq!(m.lock().unwrap().ldo_mv(ldo), 2800, "{rail:?}");
    }
    block_on(a.set_rail_mv(Rail::Bldo1, 3300)).unwrap();
    assert_eq!(m.lock().unwrap().ldo_mv(Ldo::Bldo1), 3300);
    block_on(a.set_rail(Rail::Aldo3, false)).unwrap();
    let m = m.lock().unwrap();
    assert_eq!(m.ldo_mv(Ldo::Aldo3), 0);
    assert_eq!(m.ldo_mv(Ldo::Aldo4), 2800, "the others stay on");
}

#[test]
fn dcdcs_switch_and_dcdc1_is_kept_on() {
    let (m, mut a) = pmic();
    assert!(m.lock().unwrap().dcdc_on(1));
    block_on(a.set_rail(Rail::Dcdc1, false)).unwrap();
    block_on(a.modify(0x80, 0xff, 0x00)).unwrap();
    assert!(m.lock().unwrap().dcdc_on(1), "the SoC's own supply");
    block_on(a.set_rail(Rail::Dcdc3, true)).unwrap();
    block_on(a.set_rail_mv(Rail::Dcdc3, 3300)).unwrap();
    let m = m.lock().unwrap();
    assert!(m.dcdc_on(3) && !m.dcdc_on(2));
    assert_eq!(m.regs[0x84] & 0x7f, 105);
}

#[test]
fn dldo2_is_its_own_register() {
    let (m, mut a) = pmic();
    block_on(a.set_rail(Rail::Dldo2, true)).unwrap();
    assert_eq!(m.lock().unwrap().regs[0x91] & 0x01, 0x01);
    assert_eq!(m.lock().unwrap().regs[0x90], 0x00);
}

/// The M5Stack Core2 v1.1 as m5emu wires it: ALDO4 the LCD's supply, ALDO2 its reset (off =
/// in reset), BLDO1 the backlight, ALDO3 the amplifier's enable. The rails as lines.
#[test]
fn core2_v1_1_lines_on_rails() {
    let (m, mut a) = pmic();
    block_on(a.set_rail_mv(Rail::Aldo4, 3300)).unwrap();
    block_on(a.set_rail(Rail::Aldo4, true)).unwrap(); // lcd_supply on
    block_on(a.set_rail(Rail::Aldo2, true)).unwrap(); // lcd_reset (active low) off
    block_on(a.set_rail_mv(Rail::Bldo1, 2500 + 800 * 50 / 100)).unwrap(); // backlight 50 %
    block_on(a.set_rail(Rail::Bldo1, true)).unwrap();
    {
        let m = m.lock().unwrap();
        assert!(m.ldo_mv(Ldo::Aldo4) >= 2500 && m.ldo_on(Ldo::Aldo2));
        assert_eq!(m.ldo_mv(Ldo::Bldo1), 2900);
        assert!(!m.ldo_on(Ldo::Aldo3), "speaker off");
    }
    block_on(a.set_rail(Rail::Aldo3, true)).unwrap();
    assert!(m.lock().unwrap().ldo_on(Ldo::Aldo3));
}

#[test]
fn status_battery_and_gauge() {
    let (m, mut a) = pmic();
    let st = block_on(a.power_status()).unwrap();
    assert!(st.vbus && st.battery && st.charging, "{st:?}");
    let mv = block_on(a.battery_mv()).unwrap();
    assert!((3900..4250).contains(&mv), "{mv}");
    assert_eq!(block_on(a.battery_percent()).unwrap(), 80);
    m.lock().unwrap().set_usb(false);
    let st = block_on(a.power_status()).unwrap();
    assert!(!st.vbus && st.battery && !st.charging, "{st:?}");
    m.lock().unwrap().set_battery_present(false);
    assert!(!block_on(a.power_status()).unwrap().battery);
}

#[test]
fn power_key_presses_are_taken_once() {
    let (m, mut a) = pmic();
    {
        let mut m = m.lock().unwrap();
        m.key(true);
        m.advance(100_000_000, 80.0);
        m.key(false);
    }
    assert_eq!(
        block_on(a.take_key_presses()).unwrap(),
        KeyPresses {
            short: true,
            long: false
        }
    );
    assert_eq!(
        block_on(a.take_key_presses()).unwrap(),
        KeyPresses::default()
    );
    {
        let mut m = m.lock().unwrap();
        m.key(true);
        m.advance(2_200_000_000, 80.0);
    }
    assert!(block_on(a.take_key_presses()).unwrap().long);
}

#[test]
fn charger_and_power_off() {
    let (m, mut a) = pmic();
    block_on(a.set_charging(false)).unwrap();
    assert!(!m.lock().unwrap().charging());
    block_on(a.set_charging(true)).unwrap();
    assert!(m.lock().unwrap().charging());
    block_on(a.power_off()).unwrap();
    assert!(!m.lock().unwrap().powered);
}
