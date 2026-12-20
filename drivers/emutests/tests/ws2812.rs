//! The ws2812 encoder against m5emu's SK6812/WS2812 strip, through the ESP32 RMT's decoding as
//! m5emu's RMT model does it: per pulse code, a bit is 1 when its high time is longer than its
//! low time, up to the end marker.
//!
//! Modelled: GRB order, MSB first, LEDs past the frame keep their colour. Not modelled: the
//! timing (only high against low), the latch gap, RGBW parts.
use chips::led::sk6812::Strip;
use ws2812::{Chip, Color, Encoder, Order};

/// m5emu's `esp-periph` RMT: the bits of a transmission.
fn rmt_bits(codes: &[u32]) -> Vec<bool> {
    let mut bits = Vec::new();
    for &c in codes {
        let (d0, l0, d1, l1) = (
            c & 0x7fff,
            c & 0x8000 != 0,
            (c >> 16) & 0x7fff,
            c & 0x8000_0000 != 0,
        );
        if d0 == 0 {
            break;
        }
        let high = if l0 { d0 } else { 0 } + if l1 { d1 } else { 0 };
        let low = if !l0 { d0 } else { 0 } + if !l1 { d1 } else { 0 };
        bits.push(high > low);
        if d1 == 0 {
            break;
        }
    }
    bits
}

fn send(e: &Encoder, strip: &mut Strip, leds: &[Color]) {
    let mut codes = vec![0u32; e.symbols(leds.len())];
    e.encode(leds, &mut codes).unwrap();
    strip.frame(&rmt_bits(&codes));
}

#[test]
fn a_ring_shows_its_colours_with_both_timings() {
    for chip in [Chip::Ws2812, Chip::Sk6812] {
        for tick_hz in [10_000_000, 40_000_000, 80_000_000] {
            let e = Encoder::new(chip, Order::Grb, tick_hz);
            let mut strip = Strip::new(12); // the Korvo's ring of WS2812C
            let mut leds = [Color::OFF; 12];
            leds[0] = Color::rgb(255, 0, 0);
            leds[5] = Color::rgb(0x12, 0x34, 0x56);
            leds[11] = Color::rgb(0, 0, 255);
            send(&e, &mut strip, &leds);
            assert_eq!(strip.leds[0], [255, 0, 0], "{chip:?} at {tick_hz}");
            assert_eq!(strip.leds[5], [0x12, 0x34, 0x56]);
            assert_eq!(strip.leds[11], [0, 0, 255]);
            assert_eq!(strip.leds[1], [0, 0, 0]);
        }
    }
}

#[test]
fn a_short_frame_leaves_the_tail() {
    let e = Encoder::new(Chip::Sk6812, Order::Grb, 40_000_000);
    let mut strip = Strip::new(6); // the Onju Voice's six SK6812
    send(&e, &mut strip, &[Color::rgb(1, 2, 3); 6]);
    send(&e, &mut strip, &[Color::rgb(9, 9, 9)]);
    assert_eq!(strip.leds[0], [9, 9, 9]);
    assert_eq!(strip.leds[5], [1, 2, 3]);
    assert_eq!(strip.updates, 2);
}

/// An RGB-order part sent GRB data shows red and green swapped: the order is board data.
#[test]
fn the_order_matters() {
    let e = Encoder::new(Chip::Ws2812, Order::Rgb, 40_000_000);
    let mut strip = Strip::new(1);
    send(&e, &mut strip, &[Color::rgb(200, 10, 0)]);
    assert_eq!(strip.leds[0], [10, 200, 0]);
}
