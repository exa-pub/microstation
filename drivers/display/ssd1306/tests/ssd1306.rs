//! The bytes on the bus: the set-up of both chips, page writes, the quarter turn, clipping.
use ssd1306::{cmd, sequence, sequence_len, Chip, Error, Oled, Panel, ADDR};
use testkit::{block_on, RegI2c};

const SSD1306_64: Panel = Panel {
    chip: Chip::Ssd1306,
    width: 128,
    height: 64,
    x_offset: 0,
    mirror_x: true,
    mirror_y: true,
    swap_xy: false,
    contrast: 0x7F,
    invert: false,
};
const SH1106_64: Panel = Panel {
    chip: Chip::Sh1106,
    x_offset: 2,
    ..SSD1306_64
};

fn oled(p: &Panel) -> (RegI2c, Oled<RegI2c>) {
    let bus = RegI2c::with_device(ADDR);
    (bus.clone(), Oled::new(bus, ADDR, p))
}

/// Every message as it went out: the control byte first.
fn messages(bus: &RegI2c) -> Vec<Vec<u8>> {
    bus.0
        .borrow()
        .transactions
        .iter()
        .map(|t| t.1.clone())
        .collect()
}

#[test]
fn ssd1306_set_up_is_esp_idf_in_page_mode() {
    const S: [u8; sequence_len(Chip::Ssd1306)] = sequence(&SSD1306_64);
    // esp_lcd_panel_ssd1306.c L154-173, then esp_lcd_panel_mirror(true, true) as xiaozhi does
    assert_eq!(
        S,
        [
            0xA8, 63, 0xDA, 0x12, 0xAE, 0x20, 0x02, 0x8D, 0x14, 0xA1, 0xC8, 0x81, 0x7F, 0xD3, 0x00,
            0x40, 0xA4, 0xA6
        ]
    );
    let p32 = Panel {
        height: 32,
        mirror_x: false,
        mirror_y: false,
        invert: true,
        contrast: 0x20,
        ..SSD1306_64
    };
    let s: [u8; 18] = sequence(&p32);
    assert_eq!(
        &s[..4],
        &[0xA8, 31, 0xDA, 0x02],
        "32 lines: sequential COM pins"
    );
    assert_eq!((s[9], s[10], s[12], s[17]), (0xA0, 0xC0, 0x20, 0xA7));
}

#[test]
fn sh1106_set_up_has_no_ssd1306_commands() {
    const S: [u8; sequence_len(Chip::Sh1106)] = sequence(&SH1106_64);
    assert_eq!(
        S,
        [
            0xAE, 0xD5, 0x80, 0xA8, 63, 0xD3, 0x00, 0x40, 0xAD, 0x8B, 0xA1, 0xC8, 0xDA, 0x12, 0x81,
            0x7F, 0xD9, 0x1F, 0xDB, 0x40, 0x33, 0xA6, 0xA4
        ]
    );
    assert!(!S.contains(&cmd::CHARGE_PUMP) && !S.contains(&cmd::ADDRESS_MODE));
}

#[test]
fn init_and_commands_are_one_message_each() {
    let (bus, mut o) = oled(&SSD1306_64);
    let s: [u8; 18] = sequence(&SSD1306_64);
    block_on(o.init(&s)).unwrap();
    block_on(o.set_contrast(0x10)).unwrap();
    block_on(o.set_invert(true)).unwrap();
    block_on(o.display_on()).unwrap();
    block_on(o.display_off()).unwrap();
    let m = messages(&bus);
    assert_eq!(m[0], [&[0x00][..], &s].concat());
    assert_eq!(
        m[1..],
        [
            vec![0x00, 0x81, 0x10],
            vec![0x00, 0xA7],
            vec![0x00, 0xAF],
            vec![0x00, 0xAE]
        ]
    );
}

#[test]
fn a_flush_writes_the_pages_it_touches_lsb_on_top() {
    let (bus, mut o) = oled(&SSD1306_64);
    let mut fb = vec![0u8; SSD1306_64.framebuffer_len()];
    // pixels (3, 9) and (4, 15): page 1, bits 1 and 7
    fb[9 * 16] = 0x10;
    fb[15 * 16] = 0x08;
    block_on(o.flush(&fb, 2, 9, 4, 7)).unwrap();
    let m = messages(&bus);
    assert_eq!(
        m,
        [
            vec![0x00, 0xB1, 0x02, 0x10],
            vec![0x40, 0x00, 0x02, 0x80, 0x00]
        ]
    );
}

#[test]
fn sh1106_columns_are_shifted_by_the_offset() {
    let (bus, mut o) = oled(&SH1106_64);
    let mut fb = vec![0u8; SH1106_64.framebuffer_len()];
    fb[127 / 8] = 0x01; // pixel (127, 0)
    block_on(o.flush(&fb, 120, 0, 8, 8)).unwrap();
    let m = messages(&bus);
    // column 122 = 7Ah
    assert_eq!(m[0], [0x00, 0xB0, 0x0A, 0x17]);
    assert_eq!(m[1], [0x40, 0, 0, 0, 0, 0, 0, 0, 0x01]);
}

#[test]
fn the_quarter_turn_transposes() {
    let p = Panel {
        swap_xy: true,
        ..SSD1306_64
    };
    assert_eq!(p.size(), (64, 128));
    let (bus, mut o) = oled(&p);
    let mut fb = vec![0u8; p.framebuffer_len()];
    // picture (10, 3) is glass column 3, row 10: page 1, bit 2
    fb[3 * 8 + 1] = 0x20;
    block_on(o.flush(&fb, 0, 0, 64, 128)).unwrap();
    let m = messages(&bus);
    assert_eq!(m.len(), 16, "8 pages, two messages each");
    assert_eq!(m[2], [0x00, 0xB1, 0x00, 0x10]);
    assert_eq!(m[3].len(), 129);
    assert_eq!(m[3][1 + 3], 0x04);
    assert_eq!(m[3].iter().skip(1).filter(|b| **b != 0).count(), 1);
}

#[test]
fn clipping_and_framebuffer_checks() {
    let (bus, mut o) = oled(&SSD1306_64);
    let fb = vec![0xFFu8; SSD1306_64.framebuffer_len()];
    block_on(o.flush(&fb, 128, 0, 10, 10)).unwrap();
    block_on(o.flush(&fb, 0, 0, 0, 10)).unwrap();
    assert!(messages(&bus).is_empty());
    block_on(o.flush(&fb, 120, 60, 100, 100)).unwrap();
    let m = messages(&bus);
    assert_eq!(m[0], [0x00, 0xB7, 0x08, 0x17]);
    assert_eq!(m[1], [0x40, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    assert_eq!(
        block_on(o.flush(&fb[1..], 0, 0, 1, 1)),
        Err(Error::Framebuffer)
    );
    // a 32-line glass: the last page holds no rows past the glass
    let p = Panel {
        height: 32,
        ..SSD1306_64
    };
    let (bus, mut o) = oled(&p);
    block_on(o.flush(&vec![0xFF; p.framebuffer_len()], 0, 0, 128, 64)).unwrap();
    assert_eq!(messages(&bus).len(), 8);
}

#[test]
fn clear_writes_zeros_over_the_glass_columns() {
    let (bus, mut o) = oled(&SH1106_64);
    block_on(o.clear()).unwrap();
    let m = messages(&bus);
    assert_eq!(m.len(), 16);
    assert_eq!(m[14], [0x00, 0xB7, 0x02, 0x10]);
    assert_eq!(m[15].len(), 129);
    assert!(m[15][1..].iter().all(|b| *b == 0));
}
