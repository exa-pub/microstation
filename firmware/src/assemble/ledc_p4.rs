//! The backlight's PWM on the ESP32-P4's LEDC: esp-hal 1.2.3 has no LEDC driver for the P4, so
//! one channel and one timer by their registers (esp-idf `ledc_ll.h` for the P4): timer 0 at
//! 25 kHz, 10 bits, from XTAL; channel 0 routed to the pin through the GPIO matrix
//! (`LEDC_LS_SIG_OUT0`, signal 126).
//!
//! Every duty update on the P4 is a gamma fade: a fixed duty is one range of one step of 0.
use esp_hal::peripherals::{GPIO, HP_SYS_CLKRST, LEDC};

/// `LEDC_LS_SIG_OUT_PAD_OUT0_IDX` (esp-idf `gpio_sig_map.h`, P4).
const SIG_OUT0: u16 = 126;
/// 10 bits of duty at 25 kHz from the 40 MHz XTAL: the divider 40 MHz / (25 kHz * 1024) in
/// 1/256ths.
const DUTY_BITS: u8 = 10;
const DIVIDER: u32 = (40_000_000u64 * 256 / (25_000 * 1024)) as u32;

/// One LEDC channel driving the backlight's pin.
pub struct Ledc {
    _pin: esp_hal::gpio::Output<'static>,
}

impl Ledc {
    /// The duty in percent (0..=100) of the pin's high time.
    pub fn set_duty(&mut self, percent: u8) -> Result<(), ()> {
        let l = LEDC::regs();
        let duty = (u32::from(percent.min(100)) << DUTY_BITS) / 100;
        // SAFETY: values within the fields' widths
        l.ch(0).duty().write(|w| unsafe { w.duty().bits(duty << 4) });
        // one range of one step of nothing: the duty as written
        l.ch_gamma_range(0).write(|w| unsafe {
            w.duty_inc().set_bit();
            w.duty_cycle().bits(1);
            w.scale().bits(0);
            w.duty_num().bits(1)
        });
        l.ch_gamma_conf(0)
            .write(|w| unsafe { w.ch_gamma_entry_num().bits(1) });
        l.ch(0).conf1().write(|w| w.duty_start().set_bit());
        l.ch(0).conf0().write(|w| unsafe {
            w.timer_sel().bits(0);
            w.sig_out_en().set_bit();
            w.para_up().set_bit()
        });
        Ok(())
    }
}

/// The LEDC's clocks and timer 0 set up, channel 0 on `pin`, dark.
pub fn backlight(_ledc: LEDC<'static>, pin: impl esp_hal::gpio::OutputPin + 'static) -> Ledc {
    let c = HP_SYS_CLKRST::regs();
    c.soc_clk_ctrl3().modify(|_, w| w.ledc_apb_clk_en().set_bit());
    // SAFETY: XTAL is source 0
    c.peri_clk_ctrl22().modify(|_, w| unsafe {
        w.ledc_clk_src_sel().bits(0);
        w.ledc_clk_en().set_bit()
    });
    c.hp_rst_en1().modify(|_, w| w.rst_en_ledc().set_bit());
    c.hp_rst_en1().modify(|_, w| w.rst_en_ledc().clear_bit());
    let l = LEDC::regs();
    l.conf().modify(|_, w| unsafe {
        w.apb_clk_sel().bits(1);
        w.gamma_ram_clk_en_ch0().set_bit();
        w.clk_en().set_bit()
    });
    // SAFETY: the resolution and the divider within their fields (the timer is held in reset
    // until RST is written 0)
    l.timer(0).conf().write(|w| unsafe {
        w.duty_res().bits(DUTY_BITS);
        w.clk_div().bits(DIVIDER);
        w.pause().clear_bit();
        w.rst().clear_bit();
        w.para_up().set_bit()
    });
    let level = if super::desc::SCREEN_BACKLIGHT_HIGH {
        esp_hal::gpio::Level::Low
    } else {
        esp_hal::gpio::Level::High
    };
    let n = esp_hal::gpio::Pin::number(&pin) as usize;
    let out = esp_hal::gpio::Output::new(pin, level, esp_hal::gpio::OutputConfig::default());
    let mut ledc = Ledc { _pin: out };
    let _ = ledc.set_duty(if super::desc::SCREEN_BACKLIGHT_HIGH { 0 } else { 100 });
    // the pin from the GPIO's own output to the LEDC's signal
    // SAFETY: the signal number within OUT_SEL
    GPIO::regs()
        .func_out_sel_cfg(n)
        .modify(|_, w| unsafe { w.out_sel().bits(SIG_OUT0) });
    ledc
}
