//! The bytes on the bus: the vendor's set-up, command framing, windows in units and the
//! packing of 4 × 2 blocks, checked against the vendor's landscape table.
use st7305::{cmd, pack_row, sequence, white, Cmd, Error, Panel, St7305, INIT, SEQUENCE_LEN};
use testkit::{block_on, CountDelay, SpiEv, SpiRec};

/// Waveshare ESP32-S3-RLCD-4.2: 400 × 300 landscape on a 300 × 400 glass at column unit 12h.
const RLCD42: Panel = Panel {
    width: 400,
    height: 300,
    col_offset: 0x12,
    row_offset: 0,
    swap_xy: true,
    mirror_x: false,
    mirror_y: true,
    invert: true,
};

type Lcd = St7305<testkit::RecSpi, testkit::RecPin, testkit::RecPin>;

fn lcd(rec: &SpiRec, p: &Panel) -> Lcd {
    St7305::new(rec.bus(), rec.cs(), rec.dc(), p)
}

/// The commands of a log with their parameters (RAM bytes after RAMWR included).
fn commands(log: &[SpiEv]) -> Vec<(u8, Vec<u8>)> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut dc = true;
    for ev in log {
        match ev {
            SpiEv::Dc(level) => dc = *level,
            SpiEv::Write(b) if !dc => out.push((b[0], Vec::new())),
            SpiEv::Write(b) => out.last_mut().unwrap().1.extend_from_slice(b),
            _ => {}
        }
    }
    out
}

/// The vendor's landscape table (`InitLandscapeLUT`, L147-166): byte and mask of picture (x, y)
/// in its 15 000-byte buffer, which `RLCD_Display` sends after CASET 12h..2Ah, RASET 0..C7h.
fn vendor_lut(x: usize, y: usize) -> (usize, u8) {
    let inv_y = 300 - 1 - y;
    (
        (x >> 1) * 75 + (inv_y >> 2),
        1 << (7 - (((inv_y & 3) << 1) | (x & 1))),
    )
}

#[test]
fn the_sequence_is_the_vendor_set_up_and_the_inversion() {
    const S: [Cmd; SEQUENCE_LEN] = sequence(&RLCD42);
    assert_eq!(&S[..INIT.len()], INIT);
    assert_eq!(S[INIT.len()], Cmd::new(cmd::INVON, &[]));
    assert_eq!(
        sequence(&Panel {
            invert: false,
            ..RLCD42
        })[INIT.len()]
        .cmd,
        cmd::INVOFF
    );
    let rec = SpiRec::default();
    let delay = CountDelay::default();
    block_on(lcd(&rec, &RLCD42).init(&S, &mut delay.clone())).unwrap();
    assert_eq!(delay.total_ms(), 200, "the wait after sleep out");
    let c = commands(&rec.log());
    assert_eq!(c.len(), SEQUENCE_LEN);
    assert_eq!(c[0], (0xD6, vec![0x17, 0x02]));
    assert_eq!(c[14], (cmd::SLPOUT, vec![]));
}

#[test]
fn a_command_is_one_chip_select() {
    let rec = SpiRec::default();
    block_on(lcd(&rec, &RLCD42).display_on()).unwrap();
    assert_eq!(
        rec.log(),
        [
            SpiEv::Cs(false),
            SpiEv::Dc(false),
            SpiEv::Write(vec![0x29]),
            SpiEv::Dc(true),
            SpiEv::Flush,
            SpiEv::Cs(true)
        ]
    );
}

#[test]
fn the_whole_picture_is_the_vendor_buffer() {
    // a picture of known pixels, packed by the driver and by the vendor's table
    let mut fb = vec![0u8; RLCD42.framebuffer_len()];
    let mut vendor = vec![0u8; 15_000];
    for y in 0..300 {
        for x in 0..400 {
            if (x * 7 + y * 13) % 5 < 2 {
                fb[y * 50 + x / 8] |= 0x80 >> (x % 8);
                let (i, m) = vendor_lut(x, y);
                vendor[i] |= m; // the vendor's ColorWhite sets the bit
            }
        }
    }
    let rec = SpiRec::default();
    block_on(lcd(&rec, &RLCD42).flush(&fb, 0, 0, 400, 300)).unwrap();
    let c = commands(&rec.log());
    assert_eq!(c[0], (cmd::CASET, vec![0x12, 0x2A]));
    assert_eq!(c[1], (cmd::RASET, vec![0x00, 0xC7]));
    assert_eq!(c[2].0, cmd::RAMWR);
    assert!(
        c[2].1 == vendor,
        "the RAM bytes differ from the vendor's buffer"
    );
    // one RAMWR in one chip select
    let log = rec.log();
    assert_eq!(log.iter().filter(|e| **e == SpiEv::Cs(false)).count(), 3);
}

#[test]
fn a_small_area_is_widened_to_whole_units() {
    let fb = vec![0xFFu8; RLCD42.framebuffer_len()];
    let rec = SpiRec::default();
    // x 5..7 are gates 5..6 (row units 2..3); y 10..11 are sources 289..288 (column unit 24)
    block_on(lcd(&rec, &RLCD42).flush(&fb, 5, 10, 2, 2)).unwrap();
    let c = commands(&rec.log());
    assert_eq!(c[0], (cmd::CASET, vec![0x12 + 24, 0x12 + 24]));
    assert_eq!(c[1], (cmd::RASET, vec![2, 3]));
    assert_eq!(c[2], (cmd::RAMWR, vec![0xFF; 6]));
}

#[test]
fn without_inversion_a_white_pixel_is_a_clear_bit() {
    let p = Panel {
        invert: false,
        ..RLCD42
    };
    let fb = vec![0xFFu8; p.framebuffer_len()];
    let rec = SpiRec::default();
    block_on(lcd(&rec, &p).flush(&fb, 0, 0, 1, 1)).unwrap();
    assert_eq!(commands(&rec.log())[2], (cmd::RAMWR, vec![0x00; 3]));
}

#[test]
fn units_past_the_glass_and_errors() {
    // a 30-source glass ends inside column unit 2
    let p = Panel {
        width: 30,
        height: 4,
        col_offset: 0,
        row_offset: 0,
        swap_xy: false,
        mirror_x: true,
        mirror_y: false,
        invert: true,
    };
    let rec = SpiRec::default();
    let mut d = lcd(&rec, &p);
    block_on(d.flush(&vec![0; p.framebuffer_len()], 0, 0, 30, 4)).unwrap();
    let c = commands(&rec.log());
    assert_eq!(c[0], (cmd::CASET, vec![0, 2]));
    // sources 30, 31 (and 32..35) are past the glass: sent white (set bits)
    assert_eq!(&c[2].1[6..9], &[0x00, 0x0F, 0xFF]);
    assert_eq!(
        block_on(d.flush(&[0; 3], 0, 0, 1, 1)),
        Err(Error::Framebuffer)
    );
    rec.clear();
    block_on(d.flush(&vec![0; p.framebuffer_len()], 30, 0, 5, 5)).unwrap();
    assert!(rec.log().is_empty(), "nothing visible: nothing sent");
    rec.fail_write_at(3);
    assert!(block_on(d.flush(&vec![0; p.framebuffer_len()], 0, 0, 30, 4)).is_err());
    assert_eq!(
        rec.log().last(),
        Some(&SpiEv::Cs(true)),
        "CS is raised after an error"
    );
}

#[test]
fn a_row_of_pixels_packs_to_bits() {
    let px: Vec<u16> = (0..40u32).map(|i| [0, 0xFFFF, (i * 1657) as u16][i as usize % 3]).collect();
    let stored: Vec<u16> = px.iter().map(|p| p.to_be()).collect();
    for (x, n) in (0..9).flat_map(|x| [(x, 40), (x, 3)]) {
        for old in [0x00, 0xFF] {
            let mut bits = [old; 7];
            pack_row(&stored[..n], &mut bits, x);
            for i in 0..56 {
                let want = if (x..x + n).contains(&i) { white(px[i - x]) } else { old != 0 };
                assert_eq!(bits[i / 8] & (0x80 >> (i % 8)) != 0, want, "pixel {i} from {x}");
            }
        }
    }
}

/// Every way a glass can be mounted, whole and in parts: each RAM bit is its picture's pixel.
#[test]
fn blocks_hold_the_pixels_however_the_glass_is_mounted() {
    let fb: Vec<u8> = (0..5 * 30u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    for turn in 0..8 {
        let p = Panel {
            width: 40,
            height: 30,
            col_offset: 0,
            row_offset: 0,
            swap_xy: turn & 1 != 0,
            mirror_x: turn & 2 != 0,
            mirror_y: turn & 4 != 0,
            invert: true,
        };
        let (gates, sources) = if p.swap_xy { (40, 30) } else { (30, 40) };
        for (x, y, w, h) in [(0, 0, 40, 30), (7, 13, 9, 6), (39, 29, 1, 1)] {
            let rec = SpiRec::default();
            block_on(lcd(&rec, &p).flush(&fb, x, y, w, h)).unwrap();
            let c = commands(&rec.log());
            let (cols, rows) = (&c[0].1, &c[1].1);
            let n = 3 * (cols[1] - cols[0] + 1) as usize;
            for (i, byte) in c[2].1.iter().enumerate() {
                for bit in 0..8 {
                    let source = cols[0] as usize * 12 + i % n * 4 + bit / 2;
                    let gate = (rows[0] as usize + i / n) * 2 + bit % 2;
                    let on_glass = gate < gates && source < sources;
                    let (x, y) = if p.swap_xy { (gate, source) } else { (source, gate) };
                    let want = !on_glass || {
                        let x = if p.mirror_x { 39 - x } else { x };
                        let y = if p.mirror_y { 29 - y } else { y };
                        fb[y * 5 + x / 8] & (0x80 >> (x % 8)) != 0
                    };
                    assert_eq!(byte & (0x80 >> bit) != 0, want, "turn {turn}, gate {gate}, source {source}");
                }
            }
        }
    }
}
