//! The RGB stream of each known glass, as the source named on it drives it (esp-idf
//! `esp_lcd_rgb_timing_t` values). Refresh rates in the notes are what the numbers give
//! (`pclk / (h_total * v_total)`), not the names the sources use.
use crate::Timing;

const fn t(pclk_mhz: u32, res: (u16, u16), h: (u16, u16, u16), v: (u16, u16, u16)) -> Timing {
    Timing {
        pclk_hz: pclk_mhz * 1_000_000,
        h_res: res.0,
        v_res: res.1,
        hsync_pulse: h.0,
        hsync_back_porch: h.1,
        hsync_front_porch: h.2,
        vsync_pulse: v.0,
        vsync_back_porch: v.1,
        vsync_front_porch: v.2,
        hsync_idle_low: false,
        vsync_idle_low: false,
        de_idle_high: false,
        pclk_active_neg: false,
        pclk_idle_high: false,
    }
}

/// 480 x 480 at 16 MHz, 520 x 510 clocks a frame: 60 Hz. esp-bsp / xiaozhi
/// `GC9503_480_480_PANEL_60HZ_RGB_TIMING` (ESP32-S3-LCD-EV-Board sub board 2), and the same
/// numbers in xiaozhi's Waveshare ESP32-S3-Touch-LCD-4B (ST7701S).
pub const RGB_480X480: Timing = t(16, (480, 480), (10, 10, 20), (10, 10, 10));

/// 376 x 960 at 16 MHz, 444 x 1000 clocks a frame: 36 Hz. xiaozhi
/// `GC9503_376_960_PANEL_60HZ_RGB_TIMING` (Kevin YuYing 3.13").
pub const RGB_376X960: Timing = t(16, (376, 960), (8, 30, 30), (8, 16, 16));

/// 800 x 480 ST7262E43 at 18 MHz, data taken on the falling edge, 928 x 548 a frame: 35 Hz.
/// esp-bsp `SUB_BOARD3_800_480_PANEL_35HZ_RGB_TIMING` (ESP32-S3-LCD-EV-Board-2).
pub const ST7262_EV_BOARD_2: Timing = Timing {
    pclk_active_neg: true,
    ..t(18, (800, 480), (40, 40, 48), (23, 32, 13))
};

/// 800 x 480 ST7262 at 16 MHz, falling edge, 816 x 496 a frame: 40 Hz. xiaozhi
/// `waveshare/esp32-s3-touch-lcd-4.3c` (Waveshare's 4.3" C).
pub const ST7262_WAVESHARE_4_3C: Timing = Timing {
    pclk_active_neg: true,
    ..t(16, (800, 480), (4, 4, 8), (4, 4, 8))
};

/// 800 x 480 ST7262 at 16 MHz, falling edge, 820 x 500 a frame: 39 Hz. xiaozhi
/// `waveshare/esp32-s3-touch-lcd-7c` (Waveshare's 7" C).
pub const ST7262_WAVESHARE_7C: Timing = Timing {
    pclk_active_neg: true,
    ..t(16, (800, 480), (4, 8, 8), (4, 8, 8))
};
