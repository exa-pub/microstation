//! The tca9555 driver against m5emu's PCA953x model in its 16-pin variants (TCA9555, XL9555,
//! XL9535): register pairs, outputs on both ports, inputs, INT.
use chips::io_expander::tca9554::{Pca953x, Variant};
use chips::io_expander::IoExpander;
use emutests::{shared, Bus, Shared};
use tca9555::Tca9555;
use testkit::block_on;

const VARIANTS: [Variant; 3] = [Variant::Tca9555, Variant::Xl9555, Variant::Xl9535];

fn expander(variant: Variant, addr: u8) -> (Shared<Pca953x>, Tca9555<Bus>) {
    let m = shared(Pca953x::new(variant));
    let drv = Tca9555::new(Bus::default().with(addr, &m), addr);
    (m, drv)
}

#[test]
fn init_makes_outputs_at_their_levels_on_both_ports() {
    for v in VARIANTS {
        let (m, mut x) = expander(v, 0x20);
        block_on(x.init(0x8101, 0x0100)).unwrap();
        let m = m.lock().unwrap();
        assert_eq!(
            (m.output(0), m.output(1), m.output(8), m.output(15)),
            (Some(false), None, Some(true), Some(false)),
            "{v:?}"
        );
    }
}

/// The ATK-DNESP32S3 (xiaozhi): configuration 0x03 / 0xF0, the amplifier's enable P0.2 low = on;
/// the LCD backlight on P1.3.
#[test]
fn atk_dnesp32s3_amplifier_and_backlight() {
    let (m, mut x) = expander(Variant::Xl9555, 0x20);
    block_on(x.init(!0xF003, 0x0004)).unwrap();
    assert_eq!(m.lock().unwrap().output(2), Some(true), "amplifier off");
    block_on(x.set_pin(2, false)).unwrap();
    block_on(x.set_pin(11, true)).unwrap();
    let m = m.lock().unwrap();
    assert_eq!((m.output(2), m.output(11), m.output(10)), (Some(false), Some(true), Some(false)));
}

/// The UNIHIKER K10's XL9535: key B on P0.2, key A on P1.4 (low = pressed), read by `pin`
/// and `pins`; reading the ports releases INT.
#[test]
fn k10_keys_and_int() {
    let (m, mut x) = expander(Variant::Xl9535, 0x20);
    block_on(x.init(0x0003, 0x0001)).unwrap();
    m.lock().unwrap().set_input(2, true);
    m.lock().unwrap().set_input(12, true);
    block_on(x.pins()).unwrap();
    m.lock().unwrap().set_input(12, false);
    assert!(m.lock().unwrap().int_low());
    assert!(!block_on(x.pin(12)).unwrap());
    assert!(block_on(x.pin(2)).unwrap());
    assert_eq!(block_on(x.pins()).unwrap() & 0x1005, 0x0005, "P0.0 driven high, P0.2 up, P1.4 down");
    assert!(!m.lock().unwrap().int_low());
}

#[test]
fn absent_expander_is_an_error() {
    let (_, x) = expander(Variant::Tca9555, 0x21);
    let mut x = Tca9555::new(x.release(), 0x22);
    assert!(block_on(x.init(0x0001, 0)).is_err());
    assert!(block_on(x.set_pin(0, true)).is_err());
    assert!(block_on(x.pins()).is_err());
}
