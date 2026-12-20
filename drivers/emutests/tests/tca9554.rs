//! The tca9554 driver against m5emu's PCA953x model (TCA9554 and PCA9557 variants).
//!
//! Modelled: the four registers, outputs, inputs, polarity, INT. Not modelled: the PCA9557's
//! power-on output of 00h (the model starts every variant at FFh) and its open-drain IO0.
use chips::io_expander::tca9554::{Pca953x, Variant as ModelVariant};
use chips::io_expander::IoExpander;
use emutests::{shared, Bus, Shared};
use tca9554::{Tca9554, Variant};
use testkit::block_on;

fn expander(variant: Variant, addr: u8) -> (Shared<Pca953x>, Tca9554<Bus>) {
    let mv = match variant {
        Variant::Tca9554 => ModelVariant::Tca9554,
        Variant::Pca9557 => ModelVariant::Pca9557,
    };
    let m = shared(Pca953x::new(mv));
    let drv = Tca9554::new(Bus::default().with(addr, &m), addr, variant);
    (m, drv)
}

#[test]
fn init_makes_outputs_at_their_levels_on_both_parts() {
    for (variant, addr) in [(Variant::Tca9554, 0x20), (Variant::Pca9557, 0x19)] {
        let (m, mut x) = expander(variant, addr);
        block_on(x.init(0x83, 0x01)).unwrap();
        let m = m.lock().unwrap();
        assert_eq!(
            (m.output(0), m.output(1), m.output(2), m.output(7)),
            (Some(true), Some(false), None, Some(false)),
            "{variant:?}"
        );
    }
}

/// The Waveshare ESP32-S3-Touch-LCD-3.5 (xiaozhi): EXIO0 and EXIO1 low for a reset, then EXIO1
/// (the panel) and EXIO7 (the amplifier) high.
#[test]
fn waveshare_lcd_3_5_reset_and_amplifier() {
    let (m, mut x) = expander(Variant::Tca9554, 0x20);
    block_on(x.init(0x83, 0x00)).unwrap();
    assert_eq!(m.lock().unwrap().output(1), Some(false), "panel in reset");
    block_on(x.set_pin(1, true)).unwrap();
    block_on(x.set_pin(7, true)).unwrap();
    let m = m.lock().unwrap();
    assert_eq!(
        (m.output(0), m.output(1), m.output(7)),
        (Some(false), Some(true), Some(true))
    );
}

/// The PCA9557 reads IO4..7 inverted until its polarity register is cleared, which `init` does.
#[test]
fn pca9557_inputs_read_true_after_init() {
    let (m, mut x) = expander(Variant::Pca9557, 0x19);
    m.lock().unwrap().set_input(5, true);
    assert!(!block_on(x.pin(5)).unwrap(), "inverted at power-on");
    block_on(x.init(0x07, 0x03)).unwrap(); // the szpi-esp32s3's outputs (xiaozhi)
    assert!(block_on(x.pin(5)).unwrap());
    m.lock().unwrap().set_input(5, false);
    assert!(!block_on(x.pin(5)).unwrap());
    assert!(block_on(x.pin(0)).unwrap(), "an output reads as driven");
}

#[test]
fn tca9554_int_is_released_by_reading_the_pins() {
    let (m, mut x) = expander(Variant::Tca9554, 0x20);
    block_on(x.init(0x01, 0x00)).unwrap();
    block_on(x.pins()).unwrap();
    m.lock().unwrap().set_input(4, false);
    assert!(m.lock().unwrap().int_low());
    assert!(!block_on(x.pin(4)).unwrap());
    assert!(!m.lock().unwrap().int_low());
}

#[test]
fn absent_expander_is_an_error() {
    let (_, x) = expander(Variant::Tca9554, 0x20);
    let mut x = Tca9554::new(x.release(), 0x21, Variant::Tca9554);
    assert!(block_on(x.init(0x01, 0x00)).is_err());
    assert!(block_on(x.set_pin(0, true)).is_err());
}
