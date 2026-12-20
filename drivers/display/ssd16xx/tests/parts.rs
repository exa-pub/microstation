//! The SSD1677, the SSD1608 class and the SSD2683 on a recording bus (testkit): their set-up,
//! window and update bytes against transcriptions of the vendors' code, with the documented
//! differences spelled out as edits.
use halbus::{block_on, SpiWithCs};
use ssd16xx::epd::lut::{SSD1608_FULL, SSD1608_PARTIAL};
use ssd16xx::epd::{Ram, Spec, Ssd16xx, Timeouts};
use ssd16xx::ssd2683::{self, codes, temperature_code, Ssd2683};
use ssd16xx::{Glass, Window};
use testkit::{CountDelay, SpiEv, SpiRec};

const SSD1677_800X480: Spec = Spec::ssd1677(Glass {
    width: 800,
    height: 480,
});
const SSD1608_128X296: Spec = Spec::ssd1608(Glass {
    width: 128,
    height: 296,
});

/// A pin nobody reads back.
struct Pin;
impl embedded_hal::digital::ErrorType for Pin {
    type Error = core::convert::Infallible;
}
impl embedded_hal::digital::OutputPin for Pin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}
/// BUSY at a fixed level.
struct Busy(bool);
impl embedded_hal::digital::ErrorType for Busy {
    type Error = core::convert::Infallible;
}
impl embedded_hal::digital::InputPin for Busy {
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        Ok(self.0)
    }
    fn is_low(&mut self) -> Result<bool, Self::Error> {
        Ok(!self.0)
    }
}

type Spi = SpiWithCs<testkit::RecSpi, testkit::RecPin>;

fn epd(rec: &SpiRec, spec: &'static Spec) -> Ssd16xx<Spi, testkit::RecPin, Pin, Busy, CountDelay> {
    let spi = SpiWithCs::new(rec.bus(), rec.cs());
    Ssd16xx::new(
        spi,
        rec.dc(),
        Pin,
        Busy(false),
        CountDelay::default(),
        spec,
        Timeouts::DEFAULT,
    )
}

/// The commands of a log with their parameters.
fn commands(log: &[SpiEv]) -> Vec<(u8, Vec<u8>)> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut dc = true;
    for ev in log {
        match ev {
            SpiEv::Dc(level) => dc = *level,
            SpiEv::Write(b) if !dc => out.extend(b.iter().map(|c| (*c, Vec::new()))),
            SpiEv::Write(b) => out.last_mut().unwrap().1.extend_from_slice(b),
            _ => {}
        }
    }
    out
}

fn c(cmd: u8, data: &[u8]) -> (u8, Vec<u8>) {
    (cmd, data.to_vec())
}

#[test]
fn ssd1677_full_set_up_is_the_vendors() {
    // xiaozhi esp32-s3-epaper-3.97 `EPD_Init` L263-316 (after the reset and the first BUSY wait)
    let vendor = [
        c(0x12, &[]),
        c(0x18, &[0x80]),
        c(0x0C, &[0xAE, 0xC7, 0xC3, 0xC0, 0x80]),
        c(0x01, &[0xDF, 0x01, 0x02]),
        c(0x3C, &[0x01]),
        c(0x11, &[0x01]),
        c(0x44, &[0x00, 0x00, 0x1F, 0x03]),
        c(0x45, &[0xDF, 0x01, 0x00, 0x00]),
        c(0x4E, &[0x00, 0x00]),
        c(0x4F, &[0x00, 0x00]),
    ];
    // edits: driver output control and data entry mode first (register order), and the Y
    // counter at the first row of the window (479) instead of row 0, where Y-decrementing data
    // would start one row off
    let mut want = vendor.to_vec();
    let out = want.remove(3);
    want.insert(1, out);
    let entry = want.remove(5);
    want.insert(2, entry);
    want[9] = c(0x4F, &[0xDF, 0x01]);
    let rec = SpiRec::default();
    block_on(epd(&rec, &SSD1677_800X480).init_full()).unwrap();
    assert_eq!(commands(&rec.log()), want);
}

#[test]
fn ssd1677_partial_set_up_and_updates() {
    let rec = SpiRec::default();
    let mut e = epd(&rec, &SSD1677_800X480);
    block_on(e.init_partial(true)).unwrap();
    let cmds = commands(&rec.log());
    // the registers a reset cleared, no waveform, no display option (no ping-pong here), then
    // the vendor's `EPD_Init_Partial` border and the booster
    assert_eq!(
        cmds,
        [
            c(0x01, &[0xDF, 0x01, 0x02]),
            c(0x11, &[0x01]),
            c(0x18, &[0x80]),
            c(0x0C, &[0xAE, 0xC7, 0xC3, 0xC0, 0x80]),
            c(0x3C, &[0x01]),
            c(0x3C, &[0x80]),
            c(0x22, &[0xC0]),
            c(0x20, &[]),
        ]
    );
    rec.clear();
    // a window of bytes 2..3, rows 10..11: X in pixels, rows counted from the bottom
    let w = Window {
        xb0: 2,
        xb1: 3,
        y0: 10,
        y1: 11,
    };
    block_on(e.write_ram(Ram::Old, w, |_, o| o.fill(0xAA))).unwrap();
    block_on(e.update_partial(false)).unwrap();
    block_on(e.update_full()).unwrap();
    assert_eq!(
        commands(&rec.log()),
        [
            c(0x44, &[16, 0, 31, 0]),
            c(0x45, &[0xD5, 0x01, 0xD4, 0x01]),
            c(0x4E, &[16, 0]),
            c(0x4F, &[0xD5, 0x01]),
            c(0x26, &[0xAA; 4]),
            // `EPD_TurnOnDisplayPart` L256-261, `EPD_TurnOnDisplay` L249-254
            c(0x22, &[0xFF]),
            c(0x20, &[]),
            c(0x22, &[0xF7]),
            c(0x20, &[]),
        ]
    );
}

#[test]
fn ssd1608_set_up_is_the_vendors_with_its_waveforms() {
    // xiaozhi epd_display.cc `EPD_Init` L238-275 for 128 × 296
    let vendor_regs = [
        c(0x01, &[0x27, 0x01, 0x00]),
        c(0x0C, &[0xD7, 0xD6, 0x9D]),
        c(0x2C, &[0x9A]),
        c(0x3A, &[0x1A]),
        c(0x3B, &[0x08]),
        c(0x11, &[0x03]),
        c(0x3C, &[0x33]),
    ];
    let window = [
        c(0x44, &[0x00, 0x0F]),
        c(0x45, &[0x00, 0x00, 0x27, 0x01]),
        c(0x4E, &[0x00]),
        c(0x4F, &[0x00, 0x00]),
    ];
    let rec = SpiRec::default();
    let mut e = epd(&rec, &SSD1608_128X296);
    block_on(e.init_full()).unwrap();
    // edits: the data entry mode right after driver output control, the border with the other
    // registers; no software reset
    let mut regs = vendor_regs.to_vec();
    let entry = regs.remove(5);
    regs.insert(1, entry);
    let mut want = regs.clone();
    want.extend_from_slice(&window[..2]);
    want.extend_from_slice(&window[2..]);
    want.push(c(0x32, &SSD1608_FULL));
    assert_eq!(commands(&rec.log()), want);

    // `EPD_Init_Partial` L298-309: the registers again, the partial waveform, booster on,
    // border 80h (here before the booster)
    rec.clear();
    block_on(e.init_partial(true)).unwrap();
    let mut want = regs;
    want.extend([
        c(0x32, &SSD1608_PARTIAL),
        c(0x3C, &[0x80]),
        c(0x22, &[0xC0]),
        c(0x20, &[]),
    ]);
    assert_eq!(commands(&rec.log()), want);

    // the vendor's partial update is 04h (booster kept on): our stay-on update
    rec.clear();
    block_on(e.update_partial(true)).unwrap();
    block_on(e.update_partial(false)).unwrap();
    block_on(e.power_off()).unwrap();
    assert_eq!(
        commands(&rec.log()),
        [
            c(0x22, &[0x04]),
            c(0x20, &[]),
            c(0x22, &[0xC7]),
            c(0x20, &[]),
            c(0x22, &[0x03]),
            c(0x20, &[])
        ]
    );
}

#[test]
fn ssd2683_codes_and_temperature() {
    // xiaozhi `pack_1bpp_to_2683`: 1 → 01b, 0 → 00b, the leftmost pixel on top
    assert_eq!(codes(0, 0b1010_0001), [0b01_00_01_00, 0b00_00_00_01]);
    // `EPD_DisplayPart`: old bit, then new bit
    assert_eq!(codes(0b1100_0000, 0b1010_0000), [0b11_10_01_00, 0]);
    assert_eq!(
        [-5, 5, 6, 10, 20, 25, 30, 31, 100].map(temperature_code),
        [232, 232, 235, 235, 238, 241, 241, 244, 244]
    );
}

#[test]
fn ssd2683_refresh_sequences() {
    let rec = SpiRec::default();
    let spi = SpiWithCs::new(rec.bus(), rec.cs());
    // BUSY_N high: idle
    let mut e = Ssd2683::new(
        spi,
        rec.dc(),
        Pin,
        Busy(true),
        CountDelay::default(),
        Timeouts::DEFAULT,
    );
    block_on(async {
        e.init().await.unwrap();
        e.select_full(241).await.unwrap();
        e.write(
            Window {
                xb0: 0,
                xb1: 0,
                y0: 0,
                y1: 0,
            },
            |_, old, new| {
                old.fill(0);
                new.fill(0xF0);
            },
        )
        .await
        .unwrap();
        e.refresh(ssd16xx::epd::Stage::FullRefresh, 1000)
            .await
            .unwrap();
    });
    // xiaozhi `EPD_Init` L766-772, `EPD_Display` L819-828, `EPD_TurnOnDisplay` L726-738
    assert_eq!(
        commands(&rec.log()),
        [
            c(0x00, &[0x2F, 0x2E]),
            c(0xE9, &[0x01]),
            c(0xE0, &[0x02]),
            c(0xE6, &[241]),
            c(0xA5, &[]),
            c(0x10, &[0x55, 0x00]),
            c(0x04, &[]),
            c(0x12, &[0x00]),
            c(0x02, &[0x00]),
        ]
    );
    rec.clear();
    // Zectrix's partial window: x 8..23, y 10..11, then 01h
    block_on(e.select_partial(Window {
        xb0: 1,
        xb1: 2,
        y0: 10,
        y1: 11,
    }))
    .unwrap();
    assert_eq!(
        commands(&rec.log()),
        [
            c(0x50, &[0x77]),
            c(0xE0, &[0x00]),
            c(0xA5, &[]),
            c(
                0x83,
                &[0x00, 0x08, 0x00, 0x17, 0x00, 0x0A, 0x00, 0x0B, 0x01]
            ),
        ]
    );
    assert_eq!(ssd2683::GLASS_400X300.frame_bytes(), 15_000);
}

#[test]
fn ssd2683_panel_sends_old_and_new_from_its_shadow() {
    let rec = SpiRec::default();
    let spi = SpiWithCs::new(rec.bus(), rec.cs());
    let g = ssd2683::GLASS_400X300;
    let mut shadow = vec![0u8; g.frame_bytes()];
    let cfg = ssd2683::Config {
        mono: ssd16xx::Mono::UI,
        ..ssd2683::Config::new(g)
    };
    let mut p = ssd2683::Panel::new(
        spi,
        rec.dc(),
        Pin,
        Busy(true),
        CountDelay::default(),
        cfg,
        &mut shadow,
    );
    let mut px = vec![0xFFFFu16; 400 * 300];
    let rep = block_on(p.flush(
        &ssd16xx::Words::new(&px, 400, 300).unwrap(),
        [(0, 0, 1, 1)],
        0,
    ))
    .unwrap();
    assert_eq!(
        rep.kind,
        Some(ssd16xx::RefreshKind::Full),
        "the first picture is a full one"
    );
    let cmds = commands(&rec.log());
    let data = &cmds.iter().find(|c| c.0 == 0x10).unwrap().1;
    assert!(
        data.len() == 30_000 && data.iter().all(|b| *b == 0x55),
        "white: 01b everywhere"
    );
    rec.clear();
    // eight pixels of row 10 turn black
    px[10 * 400 + 8..10 * 400 + 16].fill(0);
    let rep = block_on(p.flush(
        &ssd16xx::Words::new(&px, 400, 300).unwrap(),
        [(8, 10, 8, 1)],
        10_000,
    ))
    .unwrap();
    assert_eq!(rep.kind, Some(ssd16xx::RefreshKind::Partial));
    let cmds = commands(&rec.log());
    assert_eq!(
        cmds.iter().find(|c| c.0 == 0x83).unwrap().1,
        [0, 8, 0, 15, 0, 10, 0, 10, 1]
    );
    // old white, new black: 10b for each
    assert_eq!(cmds.iter().find(|c| c.0 == 0x10).unwrap().1, [0xAA, 0xAA]);
    drop(p);
    assert_eq!(shadow[10 * 50 + 1], 0x00, "the shadow follows the glass");
    assert_eq!(shadow[10 * 50], 0xFF);
}
