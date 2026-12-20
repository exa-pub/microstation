//! The ch32v003-io driver against m5emu's model of Waveshare's expander firmware.
//!
//! Modelled: direction, outputs, pin levels, PWM, ADC. Not modelled: what the firmware does
//! with an output level for a pin that is still an input, or a read of 02h/03h (the driver
//! does neither).
use ch32v003_io::Ch32v003Io;
use chips::io_expander::ch32v003::Ch32v003;
use chips::io_expander::IoExpander;
use emutests::{shared, Bus, Shared};
use testkit::block_on;

const ADDR: u8 = 0x24;

fn expander() -> (Shared<Ch32v003>, Ch32v003Io<Bus>) {
    let m = shared(Ch32v003::new());
    let drv = Ch32v003Io::new(Bus::default().with(ADDR, &m), ADDR);
    (m, drv)
}

/// The Waveshare ESP32-S3-CAM (xiaozhi): P0 and P1 (touch and LCD reset) pulsed, P4 (the
/// amplifier) and P6 (the LED) high; the PWM is the backlight.
#[test]
fn waveshare_s3_cam_resets_amplifier_and_backlight() {
    let (m, mut x) = expander();
    block_on(x.init(0x5b, 0x00)).unwrap();
    {
        let m = m.lock().unwrap();
        assert_eq!(
            (m.output(0), m.output(1), m.output(2)),
            (Some(false), Some(false), None)
        );
    }
    for pin in [0, 1, 4, 6] {
        block_on(x.set_pin(pin, true)).unwrap();
    }
    block_on(x.set_pwm(255)).unwrap();
    let m = m.lock().unwrap();
    assert_eq!(
        (
            m.output(0),
            m.output(1),
            m.output(3),
            m.output(4),
            m.output(6)
        ),
        (Some(true), Some(true), Some(false), Some(true), Some(true))
    );
    assert!((m.duty() - 1.0).abs() < 1e-9);
}

#[test]
fn inputs_and_adc() {
    let (m, mut x) = expander();
    block_on(x.init(0x23, 0x03)).unwrap();
    m.lock().unwrap().set_input(6, false); // a key on EXIO6
    assert!(!block_on(x.pin(6)).unwrap());
    assert!(block_on(x.pin(0)).unwrap(), "an output reads as driven");
    assert!(block_on(x.pin(7)).unwrap(), "an undriven input reads high");
    m.lock().unwrap().adc = 0x2a5;
    assert_eq!(block_on(x.adc()).unwrap(), 0x2a5);
}

#[test]
fn a_new_driver_goes_on_from_the_copy() {
    let (m, mut x) = expander();
    block_on(x.init(0xff, 0x10)).unwrap();
    let regs = x.regs();
    let mut y = Ch32v003Io::with_regs(x.release(), ADDR, regs);
    block_on(y.set_pin(0, true)).unwrap();
    let m = m.lock().unwrap();
    assert_eq!((m.output(0), m.output(4)), (Some(true), Some(true)));
}
