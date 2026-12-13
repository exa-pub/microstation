//! Pin map of the Waveshare ESP32-S3-ePaper-1.54 **V2** (ESP32-S3-PICO-1-N8R8).
//!
//! Every number is a GPIO number of the ESP32-S3. Sources (vendor repository
//! `github.com/waveshareteam/ESP32-S3-ePaper-1.54`, commit `16ab0e8`, 2026-12-03):
//!
//! * **cfg** = `02_Example/ESP-IDF/V2/11_FactoryProgram/components/port_bsp/epaper_config.h`
//!   (the factory program; line numbers given per constant);
//! * **codec** = `…/11_FactoryProgram/components/externlib/codec_board/board_cfg.txt` lines 6–9
//!   (board `S3_ePaper_1_54`);
//! * **sch** = `04_Hardware/Schematics/ESP32-S3-Touch-ePaper-1.54-Schematic.pdf` (one page, shared
//!   by the touch and the plain variant; the GPIO table is in the bottom right corner, the net
//!   labels are next to U9).
//!
//! The V1 board (ESP32-S3FH4R2) uses the same numbers (`diff` of the V1 and V2 `epaper_config.h`
//! and `board_cfg.txt` is empty).
//!
//! Electrical notes that matter for bring-up are on the constants. Three groups deserve care:
//!
//! * **Strapping pins used by the board**: GPIO0 (BOOT button, must be high at reset for a normal
//!   boot), GPIO3 (LED; strap for the JTAG source, only read when an eFuse says so), GPIO45
//!   (I2S data to the codec; strap for the VDD_SPI voltage — must not be pulled high at reset; the
//!   codec's DSDIN is an input, so nothing drives it then), GPIO46 (amplifier enable; strap for
//!   ROM messages / download mode — must be low at reset together with GPIO0 low to enter
//!   download mode; the board pulls it down with R69 10 kΩ).
//! * **Pins that do not exist on this module**: GPIO26–32 are the in-package flash, GPIO33–37 the
//!   octal PSRAM of the PICO-1-N8R8. Never touch them.
//! * **USB**: GPIO19/20 are the USB D−/D+ of the Type-C socket (USB-Serial-JTAG: flashing and
//!   logs). Reconfiguring them as GPIO cuts the console.

/// E-paper SPI clock (SPI2 in the vendor code). cfg:13 `EPD_SCK_PIN`; sch: `EPD_SCLK` = GP12.
pub const EPD_SCK: u8 = 12;
/// E-paper SPI data in (MOSI). cfg:14 `EPD_MOSI_PIN`; sch: `EPD_SDI` = GP13.
pub const EPD_MOSI: u8 = 13;
/// E-paper chip select, active low. cfg:12 `EPD_CS_PIN`; sch: `EPD_CS` = GP11.
pub const EPD_CS: u8 = 11;
/// E-paper data/command select (low = command). cfg:11 `EPD_DC_PIN`; sch: `EPD_D/C` = GP10.
pub const EPD_DC: u8 = 10;
/// E-paper reset, active low. cfg:15 `EPD_RST_PIN`; sch: `EPD_RST` = GP9.
pub const EPD_RST: u8 = 9;
/// E-paper BUSY, **high = busy** (`port_display.cpp`:61; panel datasheet note 1.5-4).
/// cfg:16 `EPD_BUSY_PIN`; sch: `EPD_BUSY` = GP8. The vendor enables the pull-up
/// (`port_display.cpp`:95–97 leave `pull_up_en` set), so an unpowered panel reads "busy".
pub const EPD_BUSY: u8 = 8;
/// Panel supply switch `EPD3V3_EN`: **low = panel powered** (Q2 AO3401 P-MOSFET, gate pulled up
/// by R71 10 kΩ, so the panel is off while the pin floats). cfg:21 `EPD_PWR_PIN`;
/// `port_power.cpp`:18 (on = 0), :22 (off = 1); sch: `EPD3V3_EN` = GP6.
pub const EPD_PWR_N: u8 = 6;

/// I2C SDA shared by ES8311 (0x18), PCF85063A (0x51) and SHTC3 (0x70); pulled up by R20 4.7 kΩ.
/// cfg:34 `ESP32_I2C_SDA_PIN`; sch: `SDA` = GP47.
pub const I2C_SDA: u8 = 47;
/// I2C SCL; pulled up by R70 4.7 kΩ. cfg:35 `ESP32_I2C_SCL_PIN`; sch: `SCL` = GP48.
pub const I2C_SCL: u8 = 48;

/// I2S master clock to the codec (256 × fs). codec:8 `mclk: 14`; sch: `I2S_MCLK` = GP14.
pub const I2S_MCLK: u8 = 14;
/// I2S bit clock. codec:8 `bclk: 15`; sch: `I2S_SCLK` = GP15.
pub const I2S_BCLK: u8 = 15;
/// I2S word select (LRCK). codec:8 `ws: 38`; sch: `I2S_LRCK` = GP38.
pub const I2S_WS: u8 = 38;
/// I2S data **from** the codec (ES8311 `ASDOUT`, microphone). codec:8 `din: 16`;
/// sch: `I2S_ASDOUT` = GP16.
pub const I2S_DIN: u8 = 16;
/// I2S data **to** the codec (ES8311 `DSDIN`, speaker). codec:8 `dout: 45`; sch: `I2S_DSDIN` =
/// GP45. **Strapping pin** (VDD_SPI voltage): configure it as an output only after reset.
pub const I2S_DOUT: u8 = 45;
/// Speaker amplifier (NS4150B `CTRL`) enable, **high = on**; pulled down by R69 10 kΩ.
/// codec:9 `pa: 46`; sch: `PA_CTRL` = GP46. **Strapping pin** (must be low at reset — it is).
pub const PA_CTRL: u8 = 46;
/// Audio supply switch `PA_EN`: **low = codec analog supply (A3V3) and amplifier supply (PAVCC)
/// powered** (Q6 AO3401, gate pulled up by R73 10 kΩ). cfg:22 `Audio_PWR_PIN`;
/// `port_power.cpp`:26 (on = 0), :30 (off = 1); sch: `PA_EN` = GP42.
pub const AUDIO_PWR_N: u8 = 42;

/// BOOT button to ground, pulled up by R1 10 kΩ; low = pressed. **Strapping pin** (download mode
/// when low at reset). cfg:25 `BOOT_BUTTON_PIN`; sch: `BOOT0` = GP0.
pub const BTN_BOOT: u8 = 0;
/// PWR button sense `BAT_KEY`: low = pressed (`user_app.cpp`:70 waits while the pin reads 0).
/// The key pulls the node low through a diode and R58 10 kΩ pulls it up — to 3V3 as far as the
/// schematic could be read; measure the idle level before relying on it.
/// cfg:26 `PWR_BUTTON_PIN`; sch: `BAT_KEY` = GP18.
pub const BTN_PWR: u8 = 18;
/// Battery power latch `BAT_Control`: **high = keep the battery connected to VSYS** (by the
/// look of the schematic it drives T2, which holds the gate of the P-MOSFET Q4 low; the
/// behaviour is certain from the vendor code). The PWR key does the same while it is held, so
/// the firmware must drive this pin high early after a power-on by key, and drives it low to
/// switch off (power is lost when the key is released; USB power bypasses the switch).
/// cfg:23 `VBAT_PWR_PIN`; `port_power.cpp`:34 (on = 1), :38 (off = 0); sch: `BAT_Control` = GP17.
pub const BAT_HOLD: u8 = 17;
/// Battery voltage sense `BAT_ADC` = VBAT / 2 (R21 200 kΩ over R38 200 kΩ, C82 100 nF);
/// ADC1 channel 3. `port_adc.cpp`:21 (`ADC_CHANNEL_3`), :31 (`* 2`); sch: `BAT_ADC` = GP4.
pub const BAT_ADC: u8 = 4;
/// ADC1 channel of [`BAT_ADC`] (GPIO4 = ADC1_CH3 on the ESP32-S3).
pub const BAT_ADC1_CHANNEL: u8 = 3;

// microSD (no driver yet): native SD mode with a 1-bit bus only. DAT3/CS is not connected to
// the MCU (pulled up by R40; R41 to ground not fitted), so the card cannot enter SPI mode;
// DAT1, DAT2 and card detect are not connected either: presence is found by initialising the
// card. The vendor runs the SDMMC host at 40 MHz (`port_sdcard.cpp`:25–33).

/// microSD clock. cfg:40 `SD_CLK_PIN`; sch: `SD_CLK` = GP39.
pub const SD_CLK: u8 = 39;
/// microSD CMD (named MOSI in the schematic). cfg:39 `SD_MOSI_CMD_PIN`; sch: `SD_MOSI` = GP41.
pub const SD_CMD: u8 = 41;
/// microSD DAT0 (named MISO in the schematic). cfg:38 `SD_MISO_D0_PIN`; sch: `SD_MISO` = GP40.
pub const SD_D0: u8 = 40;

/// PCF85063A interrupt output (open drain, active low), also usable as a wake-up source.
/// sch: `RTC_INT` = GP5 (not used by the vendor's factory program).
pub const RTC_INT: u8 = 5;
/// Green LED `LED_G`, probably **low = lit** (the schematic shows the LED towards 3V3 through
/// R3; the vendor just toggles the pin, `user_app.cpp`:103–105). cfg:28 `LED_PIN`;
/// sch: `LED_G` = GP3. Strapping pin (JTAG source select, only read if an eFuse says so).
pub const LED_N: u8 = 3;

/// UART0 TX on the 2×6 header. sch: `TXD` = GP43.
pub const UART_TX: u8 = 43;
/// UART0 RX on the 2×6 header. sch: `RXD` = GP44.
pub const UART_RX: u8 = 44;
/// USB D−. sch: `U_N` = GP19.
pub const USB_DM: u8 = 19;
/// USB D+. sch: `U_P` = GP20.
pub const USB_DP: u8 = 20;

/// Touch controller reset — **Touch variant only** (FT6336); unconnected on the plain board.
/// cfg:17 `EPD_TP_RST_PIN`; sch: `EPD_TP_RST` = GP7.
pub const TOUCH_RST_UNUSED: u8 = 7;
/// Touch controller interrupt — **Touch variant only**. cfg:18; sch: `EPD_TP_INT` = GP21.
pub const TOUCH_INT_UNUSED: u8 = 21;

/// Free GPIOs brought out on the 2×6 header J1 (sch, GPIO table column "OUTPUT"): 1, 2, 3 (LED),
/// 19/20 (USB), 43/44 (UART0), 47/48 (I2C).
pub const HEADER_GPIOS: [u8; 9] = [1, 2, 3, 19, 20, 43, 44, 47, 48];

/// 7-bit I2C address of the ES8311 (CE pin low; `es8311_codec.h`:18 gives the 8-bit form 0x30;
/// the schematic prints "0x18" next to U10).
pub const I2C_ADDR_ES8311: u8 = 0x18;
/// 7-bit I2C address of the PCF85063A. cfg:45 `I2C_RTC_DEV_Address`.
pub const I2C_ADDR_PCF85063: u8 = 0x51;
/// 7-bit I2C address of the SHTC3. cfg:46 `I2C_SHTC3_DEV_Address`.
pub const I2C_ADDR_SHTC3: u8 = 0x70;

/// GPIOs that are wired inside the ESP32-S3-PICO-1-N8R8 (flash on 26–32, octal PSRAM on 33–37).
pub const RESERVED_GPIOS: core::ops::RangeInclusive<u8> = 26..=37;

/// All board signals as `(gpio, name)`, for self-tests and `/proc`-style listings.
pub const ALL: [(u8, &str); 27] = [
    (BTN_BOOT, "BOOT"),
    (LED_N, "LED_G#"),
    (BAT_ADC, "BAT_ADC"),
    (RTC_INT, "RTC_INT#"),
    (EPD_PWR_N, "EPD3V3_EN#"),
    (TOUCH_RST_UNUSED, "TP_RST(nc)"),
    (EPD_BUSY, "EPD_BUSY"),
    (EPD_RST, "EPD_RST#"),
    (EPD_DC, "EPD_DC"),
    (EPD_CS, "EPD_CS#"),
    (EPD_SCK, "EPD_SCLK"),
    (EPD_MOSI, "EPD_SDI"),
    (I2S_MCLK, "I2S_MCLK"),
    (I2S_BCLK, "I2S_SCLK"),
    (I2S_DIN, "I2S_ASDOUT"),
    (BAT_HOLD, "BAT_Control"),
    (BTN_PWR, "BAT_KEY#"),
    (USB_DM, "USB_D-"),
    (USB_DP, "USB_D+"),
    (TOUCH_INT_UNUSED, "TP_INT(nc)"),
    (I2S_WS, "I2S_LRCK"),
    (SD_CLK, "SD_CLK"),
    (SD_D0, "SD_D0"),
    (SD_CMD, "SD_CMD"),
    (AUDIO_PWR_N, "PA_EN#"),
    (I2S_DOUT, "I2S_DSDIN"),
    (PA_CTRL, "PA_CTRL"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_signal_uses_a_reserved_or_duplicate_gpio() {
        for (i, (gpio, name)) in ALL.iter().enumerate() {
            assert!(!RESERVED_GPIOS.contains(gpio), "{name} on flash/PSRAM pin");
            assert!(*gpio <= 48, "{name}");
            for (other, other_name) in &ALL[i + 1..] {
                assert_ne!(gpio, other, "{name} and {other_name} share a GPIO");
            }
        }
        for g in [I2C_SDA, I2C_SCL, UART_TX, UART_RX] {
            assert!(ALL.iter().all(|(x, _)| *x != g));
            assert!(!RESERVED_GPIOS.contains(&g));
        }
    }
}
