use ws2812::{Chip, Color, Encoder, Order, RESET_US};

const TICK_HZ: u32 = 40_000_000; // 80 MHz APB over a divider of 2

fn split(code: u32) -> (bool, u32, bool, u32) {
    (
        code & 0x8000 != 0,
        code & 0x7fff,
        code & 0x8000_0000 != 0,
        (code >> 16) & 0x7fff,
    )
}

#[test]
fn bit_timing_of_both_parts() {
    // 25 ns ticks: 300 ns = 12, 600 ns = 24, 700 ns = 28, 900 ns = 36
    let ws = Encoder::new(Chip::Ws2812, Order::Grb, TICK_HZ).bits();
    assert_eq!(split(ws[0]), (true, 12, false, 36));
    assert_eq!(split(ws[1]), (true, 36, false, 24));
    let sk = Encoder::new(Chip::Sk6812, Order::Grb, TICK_HZ).bits();
    assert_eq!(split(sk[0]), (true, 12, false, 36));
    assert_eq!(split(sk[1]), (true, 28, false, 24));
    // 10 MHz: 100 ns ticks
    let sk = Encoder::new(Chip::Sk6812, Order::Grb, 10_000_000).bits();
    assert_eq!(split(sk[1]), (true, 7, false, 6));
    assert_eq!(RESET_US, 280);
}

#[test]
fn grb_msb_first_with_an_end_marker() {
    let e = Encoder::new(Chip::Ws2812, Order::Grb, TICK_HZ);
    let [b0, b1] = e.bits();
    let mut out = [0xffff_ffffu32; 49];
    let n = e.encode(
        &[Color::rgb(0x01, 0x80, 0x00), Color::rgb(0, 0, 0xff)],
        &mut out,
    );
    assert_eq!(n, Some(49));
    let bits: Vec<u8> = out[..48].iter().map(|&c| (c == b1) as u8).collect();
    assert!(out[..48].iter().all(|&c| c == b0 || c == b1));
    // first LED: G = 0x80, R = 0x01, B = 0x00
    assert_eq!(&bits[..8], &[1, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(&bits[8..16], &[0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(&bits[16..24], &[0; 8]);
    // second LED: blue only
    assert_eq!(&bits[24..40], &[0; 16]);
    assert_eq!(&bits[40..48], &[1; 8]);
    assert_eq!(out[48], 0, "end marker");
}

#[test]
fn rgb_and_grbw_orders() {
    let c = Color {
        r: 1,
        g: 2,
        b: 3,
        w: 4,
    };
    let rgb = Encoder::new(Chip::Ws2812, Order::Rgb, TICK_HZ);
    assert_eq!(rgb.bytes(c), ([1, 2, 3, 0], 3));
    assert_eq!(rgb.symbols(2), 49);
    let grbw = Encoder::new(Chip::Sk6812, Order::Grbw, TICK_HZ);
    assert_eq!(grbw.bytes(c), ([2, 1, 3, 4], 4));
    assert_eq!(grbw.symbols(1), 33);
    let mut out = [0u32; 33];
    assert_eq!(grbw.encode(&[c], &mut out), Some(33));
    let [_, b1] = grbw.bits();
    let w: Vec<u8> = out[24..32].iter().map(|&x| (x == b1) as u8).collect();
    assert_eq!(w, [0, 0, 0, 0, 0, 1, 0, 0], "white last");
}

#[test]
fn a_short_buffer_is_refused_untouched() {
    let e = Encoder::new(Chip::Ws2812, Order::Grb, TICK_HZ);
    let mut out = [7u32; 24];
    assert_eq!(e.encode(&[Color::OFF], &mut out), None);
    assert!(out.iter().all(|&x| x == 7));
    let mut out = [7u32; 1];
    assert_eq!(e.encode(&[], &mut out), Some(1));
    assert_eq!(out[0], 0);
}

#[test]
fn slow_ticks_never_make_a_zero_length_pulse() {
    // a zero duration would be an end marker
    let e = Encoder::new(Chip::Ws2812, Order::Grb, 1_000_000);
    for code in e.bits() {
        let (_, d0, _, d1) = split(code);
        assert!(d0 >= 1 && d1 >= 1);
    }
}

/// esp-hal's `PulseCode` is a `u32` newtype made `From<u32>`: the frame goes straight into it.
#[test]
fn encodes_into_a_newtype() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    struct PulseCode(u32);
    impl From<u32> for PulseCode {
        fn from(v: u32) -> Self {
            PulseCode(v)
        }
    }
    let e = Encoder::new(Chip::Sk6812, Order::Grb, TICK_HZ);
    let mut words = [0u32; 25];
    let mut codes = [PulseCode(7); 25];
    e.encode(&[Color::rgb(3, 2, 1)], &mut words).unwrap();
    e.encode(&[Color::rgb(3, 2, 1)], &mut codes).unwrap();
    assert!(words.iter().zip(&codes).all(|(w, c)| *w == c.0));
}
