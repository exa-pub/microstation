//! WS2812 / SK6812: addressable LEDs on one data line. Each LED takes the first 24 bits (32 for
//! an RGBW SK6812) of the stream, most significant bit first, and passes the rest on; a low line
//! for longer than the reset time latches the colours.
//!
//! A bit is a high pulse then a low one; the high pulse is short for 0 and long for 1. Timing
//! as Espressif's `led_strip` component sends it (`led_strip_rmt_dev.c`):
//!
//! | | T0H | T0L | T1H | T1L |
//! | --- | --- | --- | --- | --- |
//! | WS2812 | 300 ns | 900 ns | 900 ns | 600 ns |
//! | SK6812 | 300 ns | 900 ns | 700 ns | 600 ns |
//!
//! and a reset (latch) of 280 µs low, which the newer WS2812B and the SK6812 need (the first
//! WS2812 needed 50 µs).
//!
//! [`Encoder::encode`] turns colours into RMT pulse codes: one 32-bit word per bit, the ESP32
//! RMT layout (bits 14..0 the first duration, bit 15 its level, bits 30..16 the second duration,
//! bit 31 its level), closed by an end marker (a zero word).
#![no_std]
#![forbid(unsafe_code)]

/// The low time between two frames that latches the colours, in microseconds.
pub const RESET_US: u32 = 280;

/// Which part: their bit timing differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    Ws2812,
    Sk6812,
}

impl Chip {
    /// (T0H, T0L, T1H, T1L) in nanoseconds.
    pub const fn timing_ns(self) -> [u32; 4] {
        match self {
            Chip::Ws2812 => [300, 900, 900, 600],
            Chip::Sk6812 => [300, 900, 700, 600],
        }
    }
}

/// The order an LED takes its colour bytes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// Green, red, blue: WS2812 and SK6812 RGB.
    Grb,
    /// Red, green, blue: some clones.
    Rgb,
    /// Green, red, blue, white: SK6812 RGBW.
    Grbw,
}

impl Order {
    /// Bytes an LED takes: 3 or 4.
    pub const fn bytes(self) -> usize {
        match self {
            Order::Grbw => 4,
            _ => 3,
        }
    }
}

/// One LED's colour; `w` only reaches an RGBW part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub w: u8,
}

impl Color {
    pub const OFF: Color = Color::rgb(0, 0, 0);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, w: 0 }
    }
}

/// Colours to RMT pulse codes, for one part, colour order and RMT tick rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoder {
    bit0: u32,
    bit1: u32,
    order: Order,
}

/// A high pulse of `high` ticks, then a low one of `low` ticks.
const fn code(high: u32, low: u32) -> u32 {
    (1 << 15) | high | (low << 16)
}

/// Nanoseconds to ticks of `tick_hz`, rounded to the nearest tick, at least 1.
const fn ticks(ns: u32, tick_hz: u32) -> u32 {
    let t = ((ns as u64 * tick_hz as u64 + 500_000_000) / 1_000_000_000) as u32;
    if t == 0 {
        1
    } else if t > 0x7fff {
        0x7fff
    } else {
        t
    }
}

impl Encoder {
    /// `tick_hz`: the RMT channel's tick rate (its source clock over its divider). 10 MHz and
    /// up keep every pulse within the parts' ±150 ns.
    pub const fn new(chip: Chip, order: Order, tick_hz: u32) -> Self {
        let [t0h, t0l, t1h, t1l] = chip.timing_ns();
        Self {
            bit0: code(ticks(t0h, tick_hz), ticks(t0l, tick_hz)),
            bit1: code(ticks(t1h, tick_hz), ticks(t1l, tick_hz)),
            order,
        }
    }

    /// The pulse codes of a 0 bit and a 1 bit.
    pub const fn bits(&self) -> [u32; 2] {
        [self.bit0, self.bit1]
    }

    pub const fn order(&self) -> Order {
        self.order
    }

    /// Pulse codes a frame of `leds` LEDs takes, end marker included.
    pub const fn symbols(&self, leds: usize) -> usize {
        leds * self.order.bytes() * 8 + 1
    }

    /// One LED's bytes in the order it takes them.
    pub const fn bytes(&self, c: Color) -> ([u8; 4], usize) {
        match self.order {
            Order::Grb => ([c.g, c.r, c.b, 0], 3),
            Order::Rgb => ([c.r, c.g, c.b, 0], 3),
            Order::Grbw => ([c.g, c.r, c.b, c.w], 4),
        }
    }

    /// Fill `out` with the frame for `leds` and an end marker; returns the codes written
    /// ([`Self::symbols`]), or `None` (nothing written) when `out` is too short. `T` is `u32`
    /// or anything made from one (esp-hal's `PulseCode`).
    pub fn encode<T: From<u32>>(&self, leds: &[Color], out: &mut [T]) -> Option<usize> {
        let n = self.symbols(leds.len());
        if out.len() < n {
            return None;
        }
        let mut i = 0;
        for &c in leds {
            let (bytes, len) = self.bytes(c);
            for &byte in &bytes[..len] {
                for bit in (0..8).rev() {
                    out[i] = T::from(if byte >> bit & 1 != 0 {
                        self.bit1
                    } else {
                        self.bit0
                    });
                    i += 1;
                }
            }
        }
        out[i] = T::from(0);
        Some(n)
    }
}
