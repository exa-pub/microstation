//! The DPI stream of each known glass, as the source named on it drives it
//! (`esp_lcd_dpi_panel_config_t`). Refresh rates in the notes are what the numbers give
//! (`pclk / (h_total * v_total)`); the P4 divides its 240 MHz PLL for the pixel clock, so the
//! clock it makes may be a little off the one asked for.
use crate::Timing;

const fn t(pclk_mhz: u16, res: (u16, u16), h: (u16, u16, u16), v: (u16, u16, u16)) -> Timing {
    Timing {
        pclk_mhz,
        h_res: res.0,
        v_res: res.1,
        hsync_pulse: h.0,
        hsync_back_porch: h.1,
        hsync_front_porch: h.2,
        vsync_pulse: v.0,
        vsync_back_porch: v.1,
        vsync_front_porch: v.2,
    }
}

/// EK79007 1024 x 600 at 52 MHz, 1354 x 636 a frame: 60 Hz. esp-iot-solution 11ba526
/// `EK79007_1024_600_PANEL_60HZ_CONFIG`; Waveshare's 7B the same (xiaozhi 2aadcead).
pub const EK79007_1024X600: Timing = t(52, (1024, 600), (10, 160, 160), (1, 23, 12));

/// ILI9881C 720 x 1280 at 60 MHz, 940 x 1324: 48 Hz. esp-bsp 850ee48 `bsp/m5stack_tab5`
/// `bsp_display.c` (the Tab5).
pub const ILI9881C_TAB5: Timing = t(60, (720, 1280), (40, 140, 40), (4, 20, 20));

/// ILI9881C 720 x 1280 at 80 MHz, 1042 x 1332: 58 Hz. xiaozhi 2aadcead
/// `waveshare/esp32-p4-wifi6-touch-lcd` (the -7).
pub const ILI9881C_WAVESHARE_7: Timing = t(80, (720, 1280), (50, 239, 33), (30, 20, 2));

/// JD9365 800 x 1280 at 80 MHz, 880 x 1326: 69 Hz. xiaozhi 2aadcead
/// `waveshare/esp32-p4-wifi6-touch-lcd` (the -8 and -10.1).
pub const JD9365_800X1280: Timing = t(80, (800, 1280), (20, 20, 40), (4, 12, 30));

/// JD9365 800 x 1280 at 80 MHz, 880 x 1324: 69 Hz. xiaozhi 2aadcead `waveshare/esp32-p4-nano`
/// (the 10.1-DSI-TOUCH-A).
pub const JD9365_NANO_10_1: Timing = t(80, (800, 1280), (20, 20, 40), (10, 4, 30));

/// JD9365 round 800 x 800 at 46 MHz, 880 x 840: 62 Hz. xiaozhi 2aadcead
/// `waveshare/esp32-p4-wifi6-touch-lcd` (the -3.4C).
pub const JD9365_800X800: Timing = t(46, (800, 800), (20, 20, 40), (4, 12, 24));

/// JD9365 round 720 x 720 at 46 MHz, 800 x 760: 76 Hz. The same source (the -4C).
pub const JD9365_720X720: Timing = t(46, (720, 720), (20, 20, 40), (4, 12, 24));

/// ST7701 480 x 800 at 30 MHz, 576 x 870: 60 Hz. xiaozhi 2aadcead
/// `waveshare/esp32-p4-wifi6-touch-lcd` (the -4.3).
pub const ST7701_480X800: Timing = t(30, (480, 800), (12, 42, 42), (8, 2, 60));

/// HX8394 720 x 1280 at 58 MHz, 800 x 1318: 55 Hz. xiaozhi 2aadcead
/// `waveshare/esp32-p4-wifi6-touch-lcd` (the -5).
pub const HX8394_720X1280: Timing = t(58, (720, 1280), (20, 20, 40), (4, 10, 24));

/// ST7102 480 x 480 at 24 MHz, 562 x 692: 62 Hz. xiaozhi 2aadcead `m5stack/corep4x/config.h`.
pub const ST7102_480X480: Timing = t(24, (480, 480), (2, 40, 40), (4, 8, 200));
