use si5351::{mclk_plan, params, ratio, Error, Load, Si5351, VCO_11K, VCO_8K};
use testkit::{block_on, CountDelay, I2cOp, ScriptI2c};

const ADDR: u8 = 0x60;

#[test]
fn init_disables_powers_down_and_sets_the_load() {
    let bus = ScriptI2c::default();
    block_on(Si5351::new(bus.clone(), ADDR, 27_000_000).init(Load::Pf10)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![3, 0xFF]),
            I2cOp::Write(ADDR, vec![16, 0x80]),
            I2cOp::Write(ADDR, vec![17, 0x80]),
            I2cOp::Write(ADDR, vec![18, 0x80]),
            I2cOp::Write(ADDR, vec![183, 0xD2]),
        ]
    );
}

#[test]
fn plans_for_both_families() {
    assert_eq!(mclk_plan(24_000), Some((VCO_8K, 144)));
    assert_eq!(mclk_plan(16_000), Some((VCO_8K, 216)));
    assert_eq!(mclk_plan(48_000), Some((VCO_8K, 72)));
    assert_eq!(mclk_plan(8_000), Some((VCO_8K, 432)));
    assert_eq!(mclk_plan(44_100), Some((VCO_11K, 76)));
    assert_eq!(mclk_plan(22_050), Some((VCO_11K, 152)));
    assert_eq!(mclk_plan(12_345), None);
    for vco in [VCO_8K, VCO_11K] {
        assert!((600_000_000..=900_000_000).contains(&vco));
    }
}

#[test]
fn the_pll_ratio_is_exact_when_it_fits() {
    // 884.736 MHz from 27 MHz: 32 + 96/125; from 25 MHz: 35 + 1217/3125
    assert_eq!(ratio(VCO_8K, 27_000_000), (32, 96, 125));
    assert_eq!(ratio(VCO_8K, 25_000_000), (35, 1217, 3125));
    assert_eq!(ratio(900_000_000, 25_000_000), (36, 0, 1));
}

#[test]
fn params_follow_an619() {
    // an even integer: P1 = 128 × 144 − 512, P2 = 0, P3 = 1
    let p1 = 128 * 144 - 512u32;
    assert_eq!(
        params(144, 0, 1),
        [0, 1, (p1 >> 16) as u8, (p1 >> 8) as u8, p1 as u8, 0, 0, 0]
    );
    // xiaozhi's PLLA for 24 kHz with c = 1 000 000: a = 32, b = 768 000
    let (b, c) = (768_000u32, 1_000_000u32);
    let p1 = 128 * 32 + 128 * b / c - 512;
    let p2 = 128 * b - c * (128 * b / c);
    assert_eq!(
        params(32, b, c),
        [
            (c >> 8) as u8,
            c as u8,
            (p1 >> 16) as u8 & 3,
            (p1 >> 8) as u8,
            p1 as u8,
            ((c >> 12) as u8 & 0xF0) | ((p2 >> 16) as u8 & 0x0F),
            (p2 >> 8) as u8,
            p2 as u8
        ]
    );
}

#[test]
fn set_mclk_writes_pll_multisynth_control_reset_then_enables() {
    let bus = ScriptI2c::default();
    let mut d = CountDelay::default();
    let mut s = Si5351::new(bus.clone(), ADDR, 27_000_000);
    assert_eq!(block_on(s.set_mclk(1, 24_000, &mut d)).unwrap(), 6_144_000);
    let ops = bus.ops();
    let mut pll = vec![26u8];
    pll.extend(params(32, 96, 125));
    let mut ms1 = vec![50u8];
    ms1.extend(params(144, 0, 1));
    assert_eq!(
        ops,
        vec![
            I2cOp::Write(ADDR, vec![3, 0xFF]),
            I2cOp::Write(ADDR, pll),
            I2cOp::Write(ADDR, ms1),
            I2cOp::Write(ADDR, vec![17, 0x4F]),
            I2cOp::Write(ADDR, vec![177, 0x20]),
            I2cOp::Write(ADDR, vec![3, 0xFD]),
        ]
    );
    assert_eq!(d.total_ms(), 10);
    assert_eq!(
        block_on(s.set_mclk(1, 12_345, &mut d)),
        Err(Error::Rate(12_345))
    );
}
