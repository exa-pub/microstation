//! The pi4ioe5v6408 driver against m5emu's PI4IOE5V6408 model, wired as on the Echo Base.
//!
//! Modelled: direction, output, high impedance, pulls, inputs, the ID register, interrupt
//! status. The model flags an input that changed; the chip flags one that differs from its
//! default state (the datasheet), so the tests change inputs away from low only.
use chips::io_expander::pi4ioe5v6408::Pi4ioe5v6408 as Model;
use chips::io_expander::IoExpander;
use emutests::{shared, Bus, Shared};
use pi4ioe5v6408::{Pi4ioe5v6408, Pulls, MANUFACTURER};
use testkit::block_on;

const ADDR: u8 = 0x43;
const AMP: u8 = 0;

fn expander() -> (Shared<Model>, Pi4ioe5v6408<Bus>) {
    let m = shared(Model::new());
    let drv = Pi4ioe5v6408::new(Bus::default().with(ADDR, &m), ADDR);
    (m, drv)
}

#[test]
fn the_id_names_diodes() {
    let (_, mut x) = expander();
    assert_eq!(block_on(x.device_id()).unwrap() >> 5, MANUFACTURER);
}

/// The Echo Base: the amplifier's enable on p0, held off, then on.
#[test]
fn echo_base_amplifier_enable() {
    let (m, mut x) = expander();
    assert_eq!(m.lock().unwrap().output(AMP), None, "an input at power-on");
    block_on(x.init(1 << AMP, 0, Pulls::default())).unwrap();
    assert_eq!(m.lock().unwrap().output(AMP), Some(false));
    block_on(x.set_pin(AMP, true)).unwrap();
    assert_eq!(m.lock().unwrap().output(AMP), Some(true));
    assert!(block_on(x.pin(AMP)).unwrap(), "an output reads as driven");
    for n in 1..8 {
        assert_eq!(m.lock().unwrap().output(n), None);
    }
}

#[test]
fn pulls_and_inputs() {
    let (m, mut x) = expander();
    block_on(x.init(
        0x01,
        0x00,
        Pulls {
            up: 0x08,
            down: 0x10,
        },
    ))
    .unwrap();
    let pins = block_on(x.pins()).unwrap();
    assert_eq!(pins & 0x18, 0x08, "p3 pulled up, p4 down");
    assert_eq!(pins & 0x20, 0x00, "no pull: the model reads low");
    m.lock().unwrap().set_input(4, true);
    assert!(block_on(x.pin(4)).unwrap());
}

#[test]
fn interrupts_are_taken_once() {
    let (m, mut x) = expander();
    block_on(x.init(0x01, 0x00, Pulls { up: 0, down: 0x40 })).unwrap();
    block_on(x.take_interrupts()).unwrap();
    m.lock().unwrap().set_input(6, true);
    assert!(m.lock().unwrap().int_low());
    assert_eq!(block_on(x.take_interrupts()).unwrap(), 0x40);
    assert!(!m.lock().unwrap().int_low());
    assert_eq!(block_on(x.take_interrupts()).unwrap(), 0x00);
}

#[test]
fn absent_expander_is_an_error() {
    let m = shared(Model::new());
    let mut x = Pi4ioe5v6408::new(Bus::default().with(0x44, &m), ADDR);
    assert!(block_on(x.init(1, 0, Pulls::default())).is_err());
}
