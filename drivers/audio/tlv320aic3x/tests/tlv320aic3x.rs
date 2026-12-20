use testkit::{block_on, BusFault, RegI2c};
use tlv320aic3x::{Aic3104, Aic3204, ADDR, AIC3204_INIT};

#[test]
fn aic3204_init_is_esphomes_sequence_then_the_dacs_power_up() {
    let bus = RegI2c::with_device(ADDR);
    let mut c = Aic3204::new(bus.clone());
    block_on(c.init()).unwrap();
    assert_eq!(bus.writes_to(ADDR), AIC3204_INIT.to_vec());
    assert_eq!(AIC3204_INIT.len(), 28);
    assert_eq!(
        AIC3204_INIT[..2],
        [(0, 0), (1, 1)],
        "page 0, software reset first"
    );
    assert_eq!(
        *AIC3204_INIT.last().unwrap(),
        (0x09, 0x3C),
        "the drivers powered last"
    );
    bus.clear_log();
    block_on(c.power_dacs(0)).unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        vec![
            (0, 0),
            (0x3F, 0xD4),
            (0, 0),
            (0x41, 0),
            (0x42, 0),
            (0, 0),
            (0x40, 0)
        ]
    );
}

#[test]
fn aic3204_volume_is_signed_half_db_clamped() {
    let bus = RegI2c::with_device(ADDR);
    let mut c = Aic3204::new(bus.clone());
    block_on(c.set_volume(-12)).unwrap();
    block_on(c.set_volume(100)).unwrap();
    block_on(c.set_volume(-128)).unwrap();
    block_on(c.set_mute(true)).unwrap();
    let w = bus.writes_to(ADDR);
    assert_eq!((w[1], w[4], w[7]), ((0x41, 0xF4), (0x41, 48), (0x41, 0x81)));
    assert_eq!(w[w.len() - 1], (0x40, 0x0C));
}

#[test]
fn aic3104_volume_mute_and_levels_keep_the_low_bits() {
    let bus = RegI2c::with_device(ADDR);
    // as the XVF3800 leaves them: 3 dB, unmuted, powered (09h), status bit 1 set on two
    for (r, v) in [(51, 0x3B), (65, 0x3B), (86, 0x39), (93, 0x39)] {
        bus.set(ADDR, r, v);
    }
    let mut c = Aic3104::new(bus.clone());
    block_on(c.set_dac(12, false)).unwrap();
    block_on(c.set_dac(0, true)).unwrap();
    block_on(c.set_output_level(6)).unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        vec![
            (0, 0),
            (43, 12),
            (44, 12),
            (0, 0),
            (43, 0x80),
            (44, 0x80),
            (0, 0),
            (51, 0x6B),
            (65, 0x6B),
            (86, 0x69),
            (93, 0x69)
        ]
    );
    bus.clear_log();
    block_on(c.set_output_level(12)).unwrap();
    assert_eq!(bus.writes_to(ADDR).len(), 5, "page, then 9 dB on all four");
    bus.clear_log();
    block_on(c.set_output_level(9)).unwrap();
    assert_eq!(bus.writes_to(ADDR), vec![(0, 0)], "nothing differs");
    let mut gone = Aic3104::new(RegI2c::default());
    assert_eq!(block_on(gone.set_output_level(3)), Err(BusFault));
}
