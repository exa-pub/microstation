//! The si5351 driver against m5emu's Si5351 stub: the MCLK it computes for CLK1, as the Echo
//! Pyramid uses it.
//!
//! The stub computes a clock from PLLA (or PLLB), multisynth n and its R divider, with a 25 MHz
//! crystal; xiaozhi's Echo Pyramid code takes 27 MHz, which the stub cannot express, so these
//! tests give the driver 25 MHz. Not modelled: the load capacitance, PLL lock and reset, the
//! clock reaching the codecs.
use chips::clock::si5351::{Si5351 as Model, ADDRESS};
use emutests::{shared, Bus, NoDelay, Shared};
use si5351::{Load, Si5351};
use testkit::block_on;

const MODEL_XTAL: u32 = 25_000_000;

fn clock() -> (Shared<Model>, Si5351<Bus>) {
    let m = shared(Model::new());
    let drv = Si5351::new(Bus::default().with(ADDRESS, &m), ADDRESS, MODEL_XTAL);
    (m, drv)
}

#[test]
fn mclk_is_256_fs_on_clk1() {
    for rate in [16_000u32, 24_000, 48_000, 44_100, 22_050, 8_000] {
        let (m, mut s) = clock();
        block_on(s.init(Load::Pf10)).unwrap();
        assert_eq!(m.lock().unwrap().clock_hz(1), None, "off after init");
        let mclk = block_on(s.set_mclk(1, rate, &mut NoDelay)).unwrap();
        assert_eq!(mclk, 256 * rate);
        let hz = m.lock().unwrap().clock_hz(1).unwrap();
        assert!((hz - (256 * rate) as f64).abs() < 0.01, "{rate}: {hz}");
        assert_eq!(m.lock().unwrap().clock_hz(0), None, "only CLK1 on");
        assert_eq!(m.lock().unwrap().clock_hz(2), None);
    }
}

#[test]
fn another_output_and_a_rate_change() {
    let (m, mut s) = clock();
    block_on(s.init(Load::Pf8)).unwrap();
    block_on(s.set_mclk(0, 24_000, &mut NoDelay)).unwrap();
    assert!((m.lock().unwrap().clock_hz(0).unwrap() - 6_144_000.0).abs() < 0.01);
    block_on(s.set_mclk(0, 16_000, &mut NoDelay)).unwrap();
    assert!((m.lock().unwrap().clock_hz(0).unwrap() - 4_096_000.0).abs() < 0.01);
}
