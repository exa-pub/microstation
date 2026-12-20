use pcm5122::{Bits, Pcm5122, DVOL_0DB};
use testkit::{block_on, CountDelay, RegI2c};

const A: u8 = 0x4D;

#[test]
fn init_follows_esphome_and_leaves_it_muted() {
    let bus = RegI2c::with_device(A);
    bus.set(A, 0x25, 0x02); // divider autoset disabled
    bus.set(A, 0x0D, 0x70); // some other PLL reference
    let mut d = Pcm5122::new(bus.clone(), A);
    let delay = CountDelay::default();
    block_on(d.init(Bits::B32, DVOL_0DB, &mut delay.clone())).unwrap();
    assert_eq!(
        bus.writes_to(A),
        vec![
            (0x00, 0),
            (0x01, 0x10),
            (0x01, 0x00),
            (0x25, 0x08),
            (0x28, 0x03),
            (0x2A, 0x11),
            (0x00, 1),
            (0x02, 0x00),
            (0x00, 0),
            (0x0D, 0x10),
            (0x03, 0x11),
            (0x3D, 0x30),
            (0x3E, 0x30),
        ]
    );
    assert_eq!(delay.total_ms(), 20);
}

#[test]
fn mute_volume_standby_and_power_state() {
    let bus = RegI2c::with_device(A);
    let mut d = Pcm5122::new(bus.clone(), A);
    block_on(d.set_mute(false)).unwrap();
    block_on(d.set_volume(0x40)).unwrap();
    block_on(d.set_standby(true)).unwrap();
    block_on(d.set_standby(false)).unwrap();
    assert_eq!(
        bus.writes_to(A),
        vec![
            (0x03, 0),
            (0x3D, 0x40),
            (0x3E, 0x40),
            (0x02, 0x10),
            (0x02, 0)
        ]
    );
    bus.set(A, 0x76, 0x85);
    assert_eq!(block_on(d.power_state()).unwrap(), 5);
}
