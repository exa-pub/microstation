use lp5562::{Channel, Lp5562};
use testkit::{block_on, BusFault, CountDelay, RegI2c};

const ADDR: u8 = 0x30;

#[test]
fn init_enables_waits_then_clock_and_map() {
    let bus = RegI2c::with_device(ADDR);
    let mut delay = CountDelay::default();
    block_on(Lp5562::new(bus.clone(), ADDR).init(&mut delay)).unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        vec![(0x00, 0x40), (0x08, 0x41), (0x70, 0x00)]
    );
    assert_eq!(*delay.0.borrow(), 500_000, "500 µs after CHIP_EN");
}

#[test]
fn each_channel_has_its_registers() {
    let bus = RegI2c::with_device(ADDR);
    let mut l = Lp5562::new(bus.clone(), ADDR);
    for (ch, duty) in [
        (Channel::R, 1),
        (Channel::G, 2),
        (Channel::B, 3),
        (Channel::W, 4),
    ] {
        block_on(l.set_pwm(ch, duty)).unwrap();
        block_on(l.set_current(ch, 100 + duty)).unwrap();
    }
    assert_eq!(
        bus.writes_to(ADDR),
        vec![
            (0x04, 1),
            (0x07, 101),
            (0x03, 2),
            (0x06, 102),
            (0x02, 3),
            (0x05, 103),
            (0x0E, 4),
            (0x0F, 104)
        ]
    );
    block_on(l.reset()).unwrap();
    assert_eq!(bus.get(ADDR, 0x0D), 0xFF);
}

#[test]
fn an_absent_chip_is_an_error() {
    let bus = RegI2c::default();
    let mut l = Lp5562::new(bus, ADDR);
    assert_eq!(block_on(l.init(&mut CountDelay::default())), Err(BusFault));
    assert_eq!(block_on(l.set_pwm(Channel::W, 255)), Err(BusFault));
}
