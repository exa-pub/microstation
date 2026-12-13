//! Font and icon atlas generator for `crates/uikit`.
//!
//! Reads the TTF/OTF files in `assets/fonts` and writes compact 4-bpp glyph
//! atlases into `src/gen/*.bin` plus `src/gen/icons.rs` (the `Icon` enum).
//! The output is checked in, so the firmware build needs no font tooling.
//!
//! Atlas format (`UF1`, little endian):
//!
//! ```text
//! 0   magic "UF1\0"
//! 4   u8 size_px, u8 line_height, u8 ascent (line top → baseline), u8 x_height
//! 8   u16 n_ranges, u16 n_glyphs
//! 12  ranges: n_ranges × { u16 first_codepoint, u16 count }
//!     glyphs: n_glyphs × { u24 bitmap_offset, u8 w, u8 h, i8 xoff, i8 yoff, u8 advance }
//!     bitmap: 4-bpp coverage, row-major, nibbles packed without row padding,
//!             high nibble first
//! ```
//!
//! Glyph 0 is the "tofu" box for unsupported characters and glyph 1 the
//! emoji placeholder; the code-point ranges start at glyph 2. `yoff` is the
//! distance from the line top to the first bitmap row.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use fontdue::{Font, FontSettings};

mod avatars;

/// Coverage gamma (< 1 thickens light-on-dark strokes a little).
const GAMMA: f32 = 0.82;

struct Face {
    out: &'static str,
    file: &'static str,
    px: f32,
    /// Extra line spacing on top of the rounded ascent + descent.
    leading: i32,
    charset: Charset,
}

#[derive(Clone, Copy, PartialEq)]
enum Charset {
    Text,
    Mono,
    Code,
    Digits,
}

const FACES: &[Face] = &[
    Face {
        out: "small",
        file: "Inter-Regular.ttf",
        px: 13.0,
        leading: 0,
        charset: Charset::Text,
    },
    Face {
        out: "body",
        file: "Inter-Regular.ttf",
        px: 16.0,
        leading: 0,
        charset: Charset::Text,
    },
    Face {
        out: "bold",
        file: "Inter-SemiBold.ttf",
        px: 16.0,
        leading: 0,
        charset: Charset::Text,
    },
    Face {
        out: "medium",
        file: "Inter-Medium.ttf",
        px: 16.0,
        leading: 0,
        charset: Charset::Text,
    },
    Face {
        out: "label",
        file: "Inter-Medium.ttf",
        px: 14.0,
        leading: 0,
        charset: Charset::Text,
    },
    Face {
        out: "title",
        file: "InterDisplay-SemiBold.ttf",
        px: 22.0,
        leading: 0,
        charset: Charset::Text,
    },
    Face {
        out: "mono",
        file: "JetBrainsMono-Regular.ttf",
        px: 13.0,
        leading: 0,
        charset: Charset::Mono,
    },
    Face {
        out: "code",
        file: "InterDisplay-SemiBold.ttf",
        px: 32.0,
        leading: 0,
        charset: Charset::Code,
    },
    Face {
        out: "clock",
        file: "InterDisplay-SemiBold.ttf",
        px: 64.0,
        leading: 0,
        charset: Charset::Digits,
    },
];

fn charset(kind: Charset) -> BTreeSet<u32> {
    let mut s = BTreeSet::new();
    let mut range = |a: u32, b: u32| {
        for c in a..=b {
            s.insert(c);
        }
    };
    match kind {
        Charset::Digits => {
            range(0x30, 0x3A);
            range(0x20, 0x20);
            range(0x2D, 0x2E);
        }
        Charset::Code => {
            range(0x20, 0x20);
            range(0x23, 0x23);
            range(0x2A, 0x3A);
            range(0x41, 0x5A);
            range(0x61, 0x7A);
        }
        Charset::Text | Charset::Mono => {
            range(0x20, 0x7E);
            range(0xA0, 0xFF);
            range(0x400, 0x45F);
            range(0x490, 0x491);
            range(0x2010, 0x2015);
            range(0x2018, 0x201E);
            range(0x2020, 0x2022);
            range(0x2026, 0x2026);
            range(0x2030, 0x2030);
            range(0x2032, 0x2033);
            range(0x2039, 0x203A);
            range(0x20AC, 0x20AC);
            range(0x20BD, 0x20BD);
            range(0x2116, 0x2116);
            range(0x2122, 0x2122);
            range(0x2190, 0x2193);
            range(0x2212, 0x2212);
            range(0x221E, 0x221E);
            range(0x2248, 0x2248);
            range(0x2260, 0x2260);
            range(0x2264, 0x2265);
            range(0x2713, 0x2713);
            range(0x2717, 0x2717);
            range(0x25CF, 0x25CF);
            range(0x25CB, 0x25CB);
            if kind == Charset::Mono {
                for c in [
                    0x2500, 0x2502, 0x250C, 0x2510, 0x2514, 0x2518, 0x251C, 0x2524, 0x252C, 0x2534,
                    0x253C,
                ] {
                    range(c, c);
                }
            }
        }
    }
    s
}

struct Glyph {
    w: u32,
    h: u32,
    xoff: i32,
    yoff: i32,
    adv: u32,
    /// 4-bit coverage values, row-major.
    px: Vec<u8>,
}

fn quant(cov: u8) -> u8 {
    let v = (cov as f32 / 255.0).powf(GAMMA) * 15.0;
    (v + 0.5) as u8
}

/// Trim empty rows/columns of a quantised bitmap.
fn trim(w: usize, h: usize, px: &[u8]) -> (usize, usize, usize, usize, Vec<u8>) {
    let mut x0 = w;
    let mut x1 = 0;
    let mut y0 = h;
    let mut y1 = 0;
    for y in 0..h {
        for x in 0..w {
            if px[y * w + x] != 0 {
                x0 = x0.min(x);
                x1 = x1.max(x + 1);
                y0 = y0.min(y);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x1 <= x0 || y1 <= y0 {
        return (0, 0, 0, 0, Vec::new());
    }
    let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0));
    for y in y0..y1 {
        out.extend_from_slice(&px[y * w + x0..y * w + x1]);
    }
    (x0, y0, x1 - x0, y1 - y0, out)
}

fn raster(font: &Font, ch: char, px: f32, ascent: i32) -> Glyph {
    let (m, cov) = font.rasterize(ch, px);
    let q: Vec<u8> = cov.iter().map(|&c| quant(c)).collect();
    let (tx, ty, w, h, data) = trim(m.width, m.height, &q);
    // fontdue: ymin is the bottom edge relative to the baseline (y up).
    let top = ascent - (m.ymin + m.height as i32);
    Glyph {
        w: w as u32,
        h: h as u32,
        xoff: m.xmin + tx as i32,
        yoff: top + ty as i32,
        adv: (m.advance_width + 0.5).floor().max(0.0) as u32,
        px: data,
    }
}

/// Rounded hollow box used for unsupported characters.
fn tofu(px: f32, ascent: i32, x_height: i32) -> Glyph {
    let h = (x_height as f32 * 1.25).round() as i32;
    let w = (px * 0.5).round() as i32;
    let mut data = vec![0u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let edge = x == 0 || y == 0 || x == w - 1 || y == h - 1;
            let corner = (x == 0 || x == w - 1) && (y == 0 || y == h - 1);
            if edge && !corner {
                data[(y * w + x) as usize] = 9;
            }
        }
    }
    Glyph {
        w: w as u32,
        h: h as u32,
        xoff: 1,
        yoff: ascent - h,
        adv: (w + 2) as u32,
        px: data,
    }
}

/// Emoji placeholder: the Material "mood" face scaled to the text size.
fn emoji(icons: &Font, cp: char, px: f32, ascent: i32, x_height: i32) -> Glyph {
    let size = (x_height as f32 * 1.7).round().max(8.0);
    let cell = icon_cell(icons, cp, size as usize);
    let n = size as usize;
    let (tx, ty, w, h, data) = trim(n, n, &cell);
    let _ = px;
    // Centre on the x-height band, slightly above the baseline.
    let top = ascent - x_height / 2 - n as i32 / 2;
    Glyph {
        w: w as u32,
        h: h as u32,
        xoff: tx as i32 + 1,
        yoff: top + ty as i32,
        adv: n as u32 + 2,
        px: data,
    }
}

fn pack_nibbles(px: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while i < px.len() {
        let hi = px[i];
        let lo = if i + 1 < px.len() { px[i + 1] } else { 0 };
        out.push(hi << 4 | lo);
        i += 2;
    }
}

fn gen_face(
    dir: &Path,
    out_dir: &Path,
    face: &Face,
    icons: &Font,
    mood: char,
    report: &mut String,
) {
    let data = fs::read(dir.join(face.file)).expect("font file");
    let font = Font::from_bytes(
        data,
        FontSettings {
            scale: face.px,
            ..FontSettings::default()
        },
    )
    .expect("parse font");
    let lm = font.horizontal_line_metrics(face.px).expect("line metrics");
    // Tight vertical metrics from the actual glyphs we ship: Inter's hhea
    // ascent/descent are generous and would waste rows on a 240 px screen.
    let (cap_m, _) = font.rasterize('H', face.px);
    let (x_m, _) = font.rasterize('x', face.px);
    let cap = cap_m.height as i32;
    let x_height = if face.charset == Charset::Digits {
        cap
    } else {
        x_m.height as i32
    };
    let _ = lm;
    let ascent = cap + (face.px * 0.24).round() as i32;
    let descent = (face.px * 0.26).round() as i32;
    let line_height = ascent + descent + face.leading;

    let wanted = charset(face.charset);
    let mut have: Vec<u32> = Vec::new();
    let mut missing = Vec::new();
    for &cp in &wanted {
        let ch = char::from_u32(cp).unwrap();
        if font.lookup_glyph_index(ch) != 0 {
            have.push(cp);
        } else {
            missing.push(cp);
        }
    }

    let mut glyphs = vec![
        tofu(face.px, ascent, x_height),
        emoji(icons, mood, face.px, ascent, x_height),
    ];
    for &cp in &have {
        let ch = char::from_u32(cp).unwrap();
        let mut g = raster(&font, ch, face.px, ascent);
        if cp == 0xA0 {
            // NBSP measures like a space.
            g.adv = raster(&font, ' ', face.px, ascent).adv;
        }
        glyphs.push(g);
    }
    // Tabular digits: one advance for 0-9, glyphs centred in it.
    let digit_adv = (0x30..=0x39u32)
        .filter_map(|cp| have.iter().position(|&c| c == cp))
        .map(|i| glyphs[i + 2].adv)
        .max()
        .unwrap_or(0);
    for cp in 0x30..=0x39u32 {
        if let Some(i) = have.iter().position(|&c| c == cp) {
            let g = &mut glyphs[i + 2];
            let extra = digit_adv as i32 - g.adv as i32;
            g.xoff += extra / 2;
            g.adv = digit_adv;
        }
    }

    // Ranges of consecutive code points.
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for &cp in &have {
        match ranges.last_mut() {
            Some((start, count)) if *start + *count == cp => *count += 1,
            _ => ranges.push((cp, 1)),
        }
    }

    let mut bitmap = Vec::new();
    let mut table = Vec::new();
    for g in &glyphs {
        let off = bitmap.len() as u32;
        assert!(off < 1 << 24);
        assert!(g.w < 256 && g.h < 256 && g.adv < 256);
        assert!((-128..128).contains(&g.xoff) && (-128..128).contains(&g.yoff));
        table.extend_from_slice(&[
            off as u8,
            (off >> 8) as u8,
            (off >> 16) as u8,
            g.w as u8,
            g.h as u8,
            g.xoff as i8 as u8,
            g.yoff as i8 as u8,
            g.adv as u8,
        ]);
        pack_nibbles(&g.px, &mut bitmap);
    }

    let mut bin = Vec::new();
    bin.extend_from_slice(b"UF1\0");
    bin.extend_from_slice(&[
        face.px.round() as u8,
        line_height as u8,
        ascent as u8,
        x_height as u8,
    ]);
    bin.extend_from_slice(&(ranges.len() as u16).to_le_bytes());
    bin.extend_from_slice(&(glyphs.len() as u16).to_le_bytes());
    for (start, count) in &ranges {
        bin.extend_from_slice(&(*start as u16).to_le_bytes());
        bin.extend_from_slice(&(*count as u16).to_le_bytes());
    }
    bin.extend_from_slice(&table);
    bin.extend_from_slice(&bitmap);
    fs::write(out_dir.join(format!("{}.bin", face.out)), &bin).expect("write atlas");

    let miss: Vec<String> = missing.iter().map(|c| format!("U+{c:04X}")).collect();
    writeln!(
        report,
        "| {} | {} | {} px | {} | {} | {} | {} | {} |",
        face.out,
        face.file,
        face.px,
        line_height,
        glyphs.len(),
        ranges.len(),
        bin.len(),
        if miss.is_empty() {
            "-".to_string()
        } else {
            miss.join(" ")
        }
    )
    .unwrap();
}

/// Icons: (enum name, Material Icons Round glyph name).
const ICONS: &[(&str, &str)] = &[
    ("Back", "arrow_back"),
    ("Chevron", "chevron_right"),
    ("Close", "close"),
    ("Check", "check"),
    ("CheckCircle", "check_circle"),
    ("Error", "error"),
    ("Warning", "warning"),
    ("Info", "info"),
    ("Refresh", "refresh"),
    ("Home", "home"),
    ("App", "widgets"),
    ("Settings", "settings"),
    ("Lock", "lock"),
    ("Wifi", "wifi"),
    ("WifiOff", "wifi_off"),
    ("Mic", "mic"),
    ("MicOff", "mic_off"),
    ("Speaker", "volume_up"),
    ("SpeakerOff", "volume_off"),
    ("Call", "call"),
    ("HangUp", "call_end"),
    ("Dictate", "graphic_eq"),
    ("Send", "send"),
    ("Redo", "replay"),
    ("Stop", "stop"),
    ("Bot", "smart_toy"),
    ("Person", "account_circle"),
    ("Chat", "forum"),
    ("Terminal", "terminal"),
    ("Upload", "upload_file"),
    ("Download", "download"),
    ("Folder", "folder"),
    ("Touch", "touch_app"),
    ("Cloud", "cloud_done"),
    ("CloudOff", "cloud_off"),
    ("Sync", "sync"),
    ("Shield", "security"),
    ("Brightness", "brightness_6"),
    ("Language", "language"),
    ("Restart", "restart_alt"),
    ("Logout", "logout"),
    ("Delete", "delete"),
    ("Bolt", "bolt"),
    ("Dot", "fiber_manual_record"),
    ("Plus", "add"),
    ("Minus", "remove"),
    ("Phone", "smartphone"),
    ("More", "more_horiz"),
    ("Hourglass", "hourglass_empty"),
    ("Memory", "memory"),
    ("Hand", "front_hand"),
    ("Hearing", "hearing"),
    ("Up", "expand_less"),
    ("Down", "expand_more"),
    ("QrCode", "qr_code_2"),
    ("Pin", "pin"),
    ("Tag", "tag"),
    ("At", "alternate_email"),
    ("Group", "groups"),
    ("Edit", "edit"),
    ("File", "insert_drive_file"),
    ("ArrowDown", "arrow_downward"),
];

/// Icons that also get a 48 px rendition (big state indicators).
const BIG: &[&str] = &[
    "Bot",
    "Mic",
    "MicOff",
    "Speaker",
    "More",
    "CheckCircle",
    "Error",
    "Wifi",
    "WifiOff",
    "Sync",
    "Call",
    "Hearing",
];

/// Rasterise one icon glyph into an `n`×`n` cell of 4-bit coverage.
fn icon_cell(font: &Font, ch: char, n: usize) -> Vec<u8> {
    let (m, cov) = font.rasterize(ch, n as f32);
    let mut cell = vec![0u8; n * n];
    // Material icon glyphs fill the em box, baseline at the bottom.
    let top = n as i32 - (m.ymin + m.height as i32);
    for y in 0..m.height {
        for x in 0..m.width {
            let cx = m.xmin + x as i32;
            let cy = top + y as i32;
            if cx >= 0 && cy >= 0 && (cx as usize) < n && (cy as usize) < n {
                cell[cy as usize * n + cx as usize] = quant(cov[y * m.width + x]);
            }
        }
    }
    cell
}

/// The "Bot" icon is our own mark, not a font glyph.
fn icon_or_mark(font: &Font, name: &str, glyph: char, n: usize) -> Vec<u8> {
    if name == "Bot" {
        avatars::mark_cell(&avatar_dir(), n)
    } else {
        icon_cell(font, glyph, n)
    }
}

fn avatar_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("assets/avatars")
}

/// Avatar body masks, one atlas per size.
fn gen_avatars(out_dir: &Path, report: &mut String) {
    let dir = avatar_dir();
    for px in avatars::AVATAR_SIZES {
        let mut bin = Vec::new();
        for shape in avatars::SHAPES {
            pack_nibbles(&avatars::avatar_cell(&dir, shape, px), &mut bin);
        }
        fs::write(out_dir.join(format!("avatars{px}.bin")), &bin).expect("write avatars");
        writeln!(
            report,
            "| avatars{px} | assets/avatars/*.svg | {px} px | - | {} | - | {} | - |",
            avatars::SHAPES.len(),
            bin.len()
        )
        .unwrap();
    }
}

fn codepoints(dir: &Path) -> Vec<(String, char)> {
    let text =
        fs::read_to_string(dir.join("MaterialIconsRound-Regular.codepoints")).expect("codepoints");
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let name = it.next()?;
            let cp = u32::from_str_radix(it.next()?, 16).ok()?;
            Some((name.to_string(), char::from_u32(cp)?))
        })
        .collect()
}

fn gen_icons(out_dir: &Path, font: &Font, cps: &[(String, char)], report: &mut String) {
    let find = |name: &str| -> char {
        cps.iter()
            .find(|(n, _)| n == name)
            .map(|(_, c)| *c)
            .unwrap_or_else(|| panic!("icon {name} missing"))
    };
    for size in [16usize, 24] {
        let mut bin = Vec::new();
        for (name, glyph) in ICONS {
            pack_nibbles(&icon_or_mark(font, name, find(glyph), size), &mut bin);
        }
        fs::write(out_dir.join(format!("icons{size}.bin")), &bin).expect("write icons");
        writeln!(
            report,
            "| icons{size} | MaterialIconsRound-Regular.otf | {size} px | - | {} | - | {} | - |",
            ICONS.len(),
            bin.len()
        )
        .unwrap();
    }
    let mut bin = Vec::new();
    for name in BIG {
        let glyph = ICONS.iter().find(|(n, _)| n == name).expect("big icon").1;
        pack_nibbles(&icon_or_mark(font, name, find(glyph), 48), &mut bin);
    }
    fs::write(out_dir.join("icons48.bin"), &bin).expect("write icons");
    writeln!(
        report,
        "| icons48 | MaterialIconsRound-Regular.otf | 48 px | - | {} | - | {} | - |",
        BIG.len(),
        bin.len()
    )
    .unwrap();

    let mut rs = String::new();
    rs.push_str("// @generated by crates/uikit/xtask. Do not edit.\n\n");
    rs.push_str("/// Built-in icons (Material Icons Round, Apache-2.0).\n");
    rs.push_str("#[derive(Debug, Clone, Copy, PartialEq, Eq)]\n#[repr(u8)]\npub enum Icon {\n");
    for (name, glyph) in ICONS {
        writeln!(rs, "    /// `{glyph}`\n    {name},").unwrap();
    }
    rs.push_str("}\n\n");
    writeln!(rs, "pub(crate) const ICON_COUNT: usize = {};", ICONS.len()).unwrap();
    rs.push_str("\n/// Icons that have a 48 px rendition, in atlas order.\npub(crate) const BIG_ICONS: &[Icon] = &[\n");
    for name in BIG {
        writeln!(rs, "    Icon::{name},").unwrap();
    }
    rs.push_str("];\n\n/// All icons, in atlas order.\npub const ALL_ICONS: &[Icon] = &[\n");
    for (name, _) in ICONS {
        writeln!(rs, "    Icon::{name},").unwrap();
    }
    rs.push_str("];\n");
    fs::write(out_dir.join("icons.rs"), rs).expect("write icons.rs");
}

fn main() {
    let root: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let dir = root.join("assets/fonts");
    let out_dir = root.join("src/gen");
    fs::create_dir_all(&out_dir).unwrap();

    let icon_data = fs::read(dir.join("MaterialIconsRound-Regular.otf")).expect("icon font");
    let icons = Font::from_bytes(
        icon_data,
        FontSettings {
            scale: 24.0,
            ..FontSettings::default()
        },
    )
    .expect("icon font");
    let cps = codepoints(&dir);
    let mood = cps.iter().find(|(n, _)| n == "mood").expect("mood icon").1;

    let mut report = String::new();
    report.push_str("| atlas | source | size | line | glyphs | ranges | bytes | missing |\n");
    report.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for face in FACES {
        gen_face(&dir, &out_dir, face, &icons, mood, &mut report);
    }
    gen_icons(&out_dir, &icons, &cps, &mut report);
    gen_avatars(&out_dir, &mut report);
    fs::write(out_dir.join("REPORT.md"), &report).unwrap();
    print!("{report}");
}
