//! The aw9523b driver against m5emu's AW9523B model, wired as on the CoreS3.
//!
//! Modelled: outputs, inputs, P0's open drain, the interrupt, LED mode (a pin in it is no
//! GPIO), the current registers. Not modelled: the LED current reaching a pin.
use aw9523b::{dim_reg, Aw9523b, CHIP_ID};
use chips::io_expander::aw9523b::Aw9523b as Model;
use chips::io_expander::IoExpander;
use emutests::{shared, Bus, Shared};
use testkit::block_on;

const ADDR: u8 = 0x58;
/// The CoreS3: P1.2 (the touch interrupt) and P1.3 inputs, the rest outputs.
const OUTPUTS: u16 = !0x0C00;
const TOUCH_RESET: u8 = 0;
const AMP_RESET: u8 = 2;
const LCD_RESET: u8 = 9;
const TOUCH_INT: u8 = 10;

fn expander() -> (Shared<Model>, Aw9523b<Bus>) {
    let m = shared(Model::new());
    let drv = Aw9523b::new(Bus::default().with(ADDR, &m), ADDR);
    (m, drv)
}

#[test]
fn identifies_itself() {
    let (_, mut x) = expander();
    assert_eq!(block_on(x.chip_id()).unwrap(), CHIP_ID);
}

#[test]
fn cores3_resets_held_then_released() {
    let (m, mut x) = expander();
    block_on(x.init(OUTPUTS, 0x0000)).unwrap();
    {
        let m = m.lock().unwrap();
        assert_eq!(m.output(LCD_RESET), Some(false));
        assert_eq!(m.output(AMP_RESET), Some(false));
        assert_eq!(m.output(TOUCH_INT), None, "an input");
        assert_eq!(m.control & 0x10, 0x10, "P0 push-pull");
    }
    for pin in [LCD_RESET, TOUCH_RESET, AMP_RESET] {
        block_on(x.set_pin(pin, true)).unwrap();
    }
    let m = m.lock().unwrap();
    assert_eq!(m.output(LCD_RESET), Some(true));
    assert_eq!(m.output(TOUCH_RESET), Some(true));
    assert_eq!(m.output(AMP_RESET), Some(true));
    assert_eq!(m.output(1), Some(false), "the others as they were");
}

/// Push-pull P0 drives high even where the board pulls the line low; open drain would not.
#[test]
fn p0_is_push_pull_after_init() {
    let (m, mut x) = expander();
    m.lock().unwrap().set_input(TOUCH_RESET, false);
    block_on(x.init(OUTPUTS, 0x0001)).unwrap();
    assert_eq!(m.lock().unwrap().output(TOUCH_RESET), Some(true));
}

#[test]
fn the_touch_interrupt_is_released_by_reading_the_pins() {
    let (m, mut x) = expander();
    block_on(x.init(OUTPUTS, 0x0000)).unwrap();
    block_on(x.pins()).unwrap();
    assert!(!m.lock().unwrap().int_low());
    m.lock().unwrap().set_input(TOUCH_INT, false);
    assert!(m.lock().unwrap().int_low());
    assert!(!block_on(x.pin(TOUCH_INT)).unwrap());
    assert!(!m.lock().unwrap().int_low());
    m.lock().unwrap().set_input(TOUCH_INT, true);
    assert_eq!(
        block_on(x.pins()).unwrap() & (1 << TOUCH_INT),
        1 << TOUCH_INT
    );
}

#[test]
fn a_pin_in_led_mode() {
    let (m, mut x) = expander();
    block_on(x.init(0xFFFF, 0x0000)).unwrap();
    block_on(x.set_led(13, Some(80))).unwrap();
    {
        let m = m.lock().unwrap();
        assert_eq!(m.output(13), None, "no longer a GPIO");
        assert_eq!(m.led_current[(dim_reg(13) - 0x20) as usize], 80);
        assert_eq!(m.gpio_mode, [0xFF, 0xDF]);
    }
    block_on(x.set_led(13, None)).unwrap();
    assert_eq!(m.lock().unwrap().output(13), Some(false));
}

#[test]
fn absent_expander_is_an_error() {
    let m = shared(Model::new());
    let mut x = Aw9523b::new(Bus::default().with(0x59, &m), ADDR);
    assert!(block_on(x.init(OUTPUTS, 0)).is_err());
    assert!(block_on(x.set_pin(0, true)).is_err());
}
