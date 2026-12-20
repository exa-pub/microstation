use cst816::{reset, Cst816, Error, Gesture, Info, Point, Variant, ADDR};
use std::cell::RefCell;
use std::rc::Rc;
use testkit::{block_on, BusFault, CountDelay, I2cOp, ScriptI2c};

#[test]
fn probe_reads_id_project_and_version_in_one_burst() {
    let bus = ScriptI2c::default();
    bus.answer(&[0xB5, 0x00, 0x02]);
    let mut t = Cst816::new(bus.clone(), ADDR);
    assert_eq!(
        block_on(t.probe()),
        Ok(Info {
            variant: Variant::Cst816t,
            project: 0,
            firmware: 2
        })
    );
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(ADDR, vec![0xA7]), I2cOp::Read(ADDR, 3)]
    );
}

#[test]
fn every_variant_is_known_by_its_id() {
    for (id, v) in [
        (0xB4, Variant::Cst816s),
        (0xB6, Variant::Cst816d),
        (0xB7, Variant::Cst820),
        (0x20, Variant::Cst716),
    ] {
        let bus = ScriptI2c::default();
        bus.answer(&[id, 0, 1]);
        assert_eq!(block_on(Cst816::new(bus, ADDR).probe()).unwrap().variant, v);
    }
}

#[test]
fn a_foreign_or_sleeping_id_is_refused() {
    for b in [[0xFF, 0xFF, 0xFF], [0x20, 0x00, 0x00], [0x00, 0x00, 0x00]] {
        let bus = ScriptI2c::default();
        bus.answer(&b);
        assert_eq!(
            block_on(Cst816::new(bus, ADDR).probe()),
            Err(Error::WrongChip(b[0]))
        );
    }
}

#[test]
fn probe_on_a_silent_bus_is_an_error() {
    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(
        block_on(Cst816::new(bus, ADDR).probe()),
        Err(Error::I2c(BusFault))
    );
}

#[test]
fn auto_sleep_off_and_deep_sleep_are_single_writes() {
    let bus = ScriptI2c::default();
    let mut t = Cst816::new(bus.clone(), ADDR);
    block_on(t.disable_auto_sleep()).unwrap();
    block_on(t.sleep()).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0xFE, 0x01]),
            I2cOp::Write(ADDR, vec![0xE5, 0x03])
        ]
    );
}

#[test]
fn read_is_one_burst_from_the_gesture_register() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x00, 0x01, 0x81, 0x23, 0x40, 0xE7]);
    let mut t = Cst816::new(bus.clone(), ADDR);
    let r = block_on(t.read()).unwrap().unwrap();
    assert_eq!(
        r.touches.points(),
        &[Point {
            id: 0,
            x: 0x123,
            y: 0x0E7
        }]
    );
    assert_eq!(r.gesture, Gesture::None);
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(ADDR, vec![0x01]), I2cOp::Read(ADDR, 6)]
    );
}

#[test]
fn a_lift_keeps_the_gesture() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x01, 0x00, 0x00, 0x64, 0x00, 0x78]);
    let r = block_on(Cst816::new(bus, ADDR).read()).unwrap().unwrap();
    assert!(!r.touches.pressed());
    assert_eq!(r.gesture, Gesture::SwipeUp);
}

#[test]
fn all_ones_after_auto_sleep_off_is_no_touch() {
    let bus = ScriptI2c::default();
    bus.answer(&[0xFF; 6]);
    let r = block_on(Cst816::new(bus, ADDR).read()).unwrap().unwrap();
    assert!(!r.touches.pressed());
}

#[test]
fn a_nack_while_reading_means_asleep() {
    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(0); // BusFault is an address NACK
    assert_eq!(block_on(Cst816::new(bus, ADDR).read()), Ok(None));
}

#[derive(Clone, Default)]
struct Pin(Rc<RefCell<Vec<bool>>>);
impl embedded_hal::digital::ErrorType for Pin {
    type Error = core::convert::Infallible;
}
impl embedded_hal::digital::OutputPin for Pin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().push(false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().push(true);
        Ok(())
    }
}

#[test]
fn reset_pulses_rstn_low_and_waits_for_the_chip() {
    let mut rst = Pin::default();
    let delay = CountDelay::default();
    block_on(reset(&mut rst, &mut delay.clone())).unwrap();
    assert_eq!(*rst.0.borrow(), vec![false, true]);
    assert_eq!(delay.total_ms(), 60);
}
