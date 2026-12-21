//! (Backported from esp-hal 1.3.0 to 1.2.3's PAC: the TRNG block of v3 silicon and the fields
//! the older PAC does not name are written by address and bit.)
use crate::{
    peripherals::{APB_SARADC, HP_SYS_CLKRST, LP_ADC, PMU},
    soc::regi2c,
    system::{Peripheral, PeripheralClockControl},
};

/// `DR_REG_LP_TRNG_BASE` (v3 silicon): `RNG_CFG`, `RNG_DATA`, `RNG_RSTN`, `RNG_DATE`.
pub(crate) const LP_TRNG: usize = 0x5012_6000;
const RNG_CFG: *mut u32 = LP_TRNG as *mut u32;
const RNG_RSTN: *mut u32 = (LP_TRNG + 0x8) as *mut u32;
const RNG_DATE: *mut u32 = (LP_TRNG + 0xc) as *mut u32;

/// ADC1 channel 10 at 12 dB (`atten | channel << 2`), the entropy source's pattern item.
const PATTERN_ITEM: u32 = 3 | 10 << 2;

// `I2C_SAR_ADC_INIT_CODE_VAL`, see <https://github.com/espressif/esp-idf/blob/8d7d8aef588/components/bootloader_support/src/bootloader_random_esp32p4.c#L17>
const SAR_ADC_INIT_CODE: u16 = 2166;

// `RNG_LL_CFG_PSCALE`, see <https://github.com/espressif/esp-idf/blob/8d7d8aef588/components/hal/esp32p4/include/hal/rng_ll.h#L18>
const RNG_TIMER_PSCALE: u8 = 255;

// See <https://github.com/espressif/esp-idf/blob/8d7d8aef588/components/hal/esp32p4/include/hal/rng_ll.h#L123-L132>
pub(crate) fn rng_ll_enable() {
    // SAFETY: the TRNG block's registers; nothing else uses them
    unsafe {
        RNG_DATE.write_volatile(RNG_DATE.read_volatile() | 1 << 31); // clk_en
        RNG_RSTN.write_volatile(RNG_RSTN.read_volatile() & !1);
        RNG_RSTN.write_volatile(RNG_RSTN.read_volatile() | 1);
        let cfg = RNG_CFG.read_volatile() & !(0xff << 1);
        // timer_pscale (bits 1-8), timer_en (bit 9), sample_enable (bit 0)
        RNG_CFG.write_volatile(cfg | u32::from(RNG_TIMER_PSCALE) << 1 | 1 << 9 | 1);
    }
}

/// Enables true randomness by enabling the entropy source.
/// Blocks `ADC` usage.
// See <https://github.com/espressif/esp-idf/blob/8d7d8aef588/components/bootloader_support/src/bootloader_random_esp32p4.c#L22-L65>
pub(crate) fn ensure_randomness() {
    let clkrst = HP_SYS_CLKRST::regs();
    let apb_saradc = APB_SARADC::regs();
    let lp_adc = LP_ADC::regs();

    PeripheralClockControl::reset(Peripheral::ApbSarAdc);

    clkrst
        .soc_clk_ctrl2()
        .modify(|_, w| w.adc_apb_clk_en().set_bit());
    clkrst
        .peri_clk_ctrl23()
        .modify(|_, w| w.adc_clk_en().set_bit());

    clkrst
        .peri_clk_ctrl22()
        .modify(|_, w| unsafe { w.adc_clk_src_sel().bits(0) }); // XTAL
    clkrst.peri_clk_ctrl23().modify(|_, w| unsafe {
        w.adc_clk_div_num().bits(0);
        w.adc_clk_div_numerator().bits(0);
        w.adc_clk_div_denominator().bits(0)
    });

    // `regi2c_ctrl_ll_i2c_sar_periph_enable`, see <https://github.com/espressif/esp-idf/blob/8d7d8aef588/components/esp_hal_regi2c/esp32p4/include/hal/regi2c_ctrl_ll.h#L71-L80>
    let pmu = PMU::regs();
    pmu.rf_pwc().modify(|_, w| w.perif_i2c_rstb().clear_bit());
    crate::rom::ets_delay_us(1);
    pmu.rf_pwc().modify(|_, w| w.xpd_perif_i2c().set_bit());
    pmu.rf_pwc().modify(|_, w| w.perif_i2c_rstb().set_bit());

    regi2c::I2C_SAR_ADC_DTEST_VDD_GRP1.write_field(0);
    regi2c::I2C_SAR_ADC_ENT_VDD_GRP1.write_field(1);

    let [init_code_high, init_code_low] = SAR_ADC_INIT_CODE.to_be_bytes();
    regi2c::ADC_SAR1_INITIAL_CODE_HIGH.write_field(init_code_high);
    regi2c::ADC_SAR1_INITIAL_CODE_LOW.write_field(init_code_low);

    // items 0-3, six bits each from bit 18 down
    apb_saradc.sar1_patt_tab1().write(|w| unsafe {
        w.bits(PATTERN_ITEM << 18 | PATTERN_ITEM << 12 | PATTERN_ITEM << 6 | PATTERN_ITEM)
    });
    apb_saradc
        .ctrl()
        .modify(|_, w| unsafe { w.sar1_patt_len().bits(0) });

    lp_adc
        .meas1_mux()
        .modify(|_, w| w.sar1_dig_force().set_bit());
    lp_adc.meas1_ctrl2().modify(|_, w| {
        w.meas1_start_force().set_bit();
        w.sar1_en_pad_force().set_bit()
    });

    apb_saradc.ctrl().modify(|_, w| {
        w.sar_clk_gated().set_bit();
        unsafe { w.xpd_sar1_force().bits(3) } // powered up
    });

    apb_saradc
        .ctrl()
        .modify(|_, w| unsafe { w.sar_clk_div().bits(15) });

    apb_saradc.ctrl2().modify(|_, w| unsafe {
        w.timer_target().bits(100);
        w.timer_sel().set_bit();
        w.timer_en().set_bit()
    });

    rng_ll_enable();
}

/// Disables true randomness. Unlocks `ADC` peripheral.
// See <https://github.com/espressif/esp-idf/blob/8d7d8aef588/components/bootloader_support/src/bootloader_random_esp32p4.c#L67-L87>
pub(crate) fn revert_trng() {
    let clkrst = HP_SYS_CLKRST::regs();
    let apb_saradc = APB_SARADC::regs();
    let lp_adc = LP_ADC::regs();

    // `rng_ll_disable` is skipped: `Rng` keeps using the RNG.

    apb_saradc.ctrl2().modify(|_, w| w.timer_en().clear_bit());

    unsafe {
        apb_saradc.sar1_patt_tab1().write(|w| w.bits(0xFF_FFFF));
        apb_saradc.sar1_patt_tab2().write(|w| w.bits(0xFF_FFFF));
        apb_saradc.sar1_patt_tab3().write(|w| w.bits(0xFF_FFFF));
        apb_saradc.sar1_patt_tab4().write(|w| w.bits(0xFF_FFFF));
        apb_saradc.sar2_patt_tab1().write(|w| w.bits(0xFF_FFFF));
        apb_saradc.sar2_patt_tab2().write(|w| w.bits(0xFF_FFFF));
        apb_saradc.sar2_patt_tab3().write(|w| w.bits(0xFF_FFFF));
        apb_saradc.sar2_patt_tab4().write(|w| w.bits(0xFF_FFFF));
    }

    regi2c::ADC_SAR1_INITIAL_CODE_HIGH.write_field(0);
    regi2c::ADC_SAR1_INITIAL_CODE_LOW.write_field(0);
    regi2c::ADC_SAR2_INITIAL_CODE_HIGH.write_field(0);
    regi2c::ADC_SAR2_INITIAL_CODE_LOW.write_field(0);

    regi2c::I2C_SAR_ADC_DTEST_VDD_GRP1.write_field(0);
    regi2c::I2C_SAR_ADC_ENT_VDD_GRP1.write_field(0);

    // `regi2c_saradc_disable` is skipped: the ADC driver doesn't power PERIF_I2C itself.

    clkrst.peri_clk_ctrl23().modify(|_, w| unsafe {
        w.adc_clk_div_num().bits(4);
        w.adc_clk_div_numerator().bits(0);
        w.adc_clk_div_denominator().bits(0)
    });
    clkrst
        .peri_clk_ctrl22()
        .modify(|_, w| unsafe { w.adc_clk_src_sel().bits(0) });

    lp_adc
        .meas1_mux()
        .modify(|_, w| w.sar1_dig_force().clear_bit());
    lp_adc.meas1_ctrl2().modify(|_, w| {
        w.meas1_start_force().set_bit();
        w.sar1_en_pad_force().set_bit()
    });
}
