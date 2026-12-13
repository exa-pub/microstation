//! DevFs and ProcFs driven by MockNodes.

use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use futures_executor::block_on;
use vfs::devfs::mock::{MockNodes, Playback, PlayState, test_pattern};
use vfs::devfs::{AUDIO_BLOCK, DEFAULT_PROC_NODES};
use vfs::{
    DevConfig, DevFs, Error, FileSystem, FileType, InputEvent, Key, OpenFlags, ProcFs, Result,
    SeekFrom,
};

struct Dev {
    mock: Rc<MockNodes>,
    fs: DevFs,
}

fn dev_with(mock: MockNodes, cfg: DevConfig) -> Dev {
    let mock = Rc::new(mock);
    let fs = DevFs::new(mock.clone(), cfg);
    Dev { mock, fs }
}

fn dev() -> Dev {
    dev_with(MockNodes::new(), DevConfig::default())
}

impl Dev {
    /// Nothing is open and no hardware is held.
    fn assert_idle(&self) {
        assert_eq!(self.fs.open_handles(), 0, "open handles");
        assert_eq!(self.mock.screen_holds(), 0, "screen holds");
        assert!(!self.mock.mic_active(), "microphone left running");
        assert!(!self.mock.speaker_active(), "speaker left running");
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Read a node to its end with reads of `chunk` bytes.
async fn read_all(fs: &dyn FileSystem, path: &str, chunk: usize) -> Result<Vec<u8>> {
    let fh = fs.open(path, OpenFlags::READ).await?;
    let mut out = Vec::new();
    let mut buf = vec![0u8; chunk];
    loop {
        match fs.read(fh, &mut buf).await {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => {
                fs.release(fh);
                return Err(e);
            }
        }
    }
    fs.close(fh).await?;
    Ok(out)
}

async fn write_all(fs: &dyn FileSystem, fh: vfs::Fh, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        let n = fs.write(fh, data).await?;
        assert!(n > 0);
        data = &data[n..];
    }
    Ok(())
}

/// What `printf ... > node` does, with the data cut into `pieces`.
async fn write_node(fs: &dyn FileSystem, path: &str, pieces: &[&[u8]]) -> Result<()> {
    let fh = fs.open(path, OpenFlags::CREATE_TRUNC).await?;
    for piece in pieces {
        if let Err(e) = write_all(fs, fh, piece).await {
            let _ = fs.close(fh).await;
            return Err(e);
        }
    }
    fs.close(fh).await
}

fn poll_then_drop<F: Future>(fut: F, polls: usize) -> Option<F::Output> {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..polls {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return Some(v);
        }
    }
    None
}

/// The test's own RGB565 expansion.
fn rgb(p: u16) -> [u8; 3] {
    let (r, g, b) = ((p >> 11) & 31, (p >> 5) & 63, p & 31);
    [
        ((r * 8) | (r / 4)) as u8,
        ((g * 4) | (g / 16)) as u8,
        ((b * 8) | (b / 4)) as u8,
    ]
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

// ---- directory, metadata, permissions ---------------------------------

const ALL_NODES: [&str; 12] = [
    "screen.bmp",
    "screen.png",
    "screen.raw",
    "mic.wav",
    "speaker",
    "touch",
    "keys",
    "backlight",
    "null",
    "zero",
    "random",
    "urandom",
];

#[test]
fn directory_and_metadata() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        assert_eq!(fs.fs_name(), "devfs");
        let root = fs.stat("/").await.unwrap();
        assert!(root.is_dir());

        let dir = fs.opendir("/").await.unwrap();
        let mut names = Vec::new();
        while let Some(e) = fs.readdir(dir).await.unwrap() {
            assert_eq!(e.meta.kind, FileType::Device, "{}", e.name);
            assert_eq!(e.meta, fs.stat(&format!("/{}", e.name)).await.unwrap());
            names.push(e.name);
        }
        assert_eq!(fs.readdir(dir).await, Ok(None));
        assert!(fs.fstat(dir).await.unwrap().is_dir());
        let mut buf = [0u8; 4];
        assert_eq!(fs.read(dir, &mut buf).await, Err(Error::IsDir));
        assert_eq!(fs.seek(dir, SeekFrom::Start(0)).await, Err(Error::IsDir));
        fs.close(dir).await.unwrap();
        assert_eq!(names, ALL_NODES);

        // Sizes: exact for bmp/raw, 0 for the rest.
        assert_eq!(
            fs.stat("/screen.bmp").await.unwrap().size,
            54 + 320 * 240 * 3
        );
        assert_eq!(fs.stat("/screen.raw").await.unwrap().size, 320 * 240 * 2);
        for n in &ALL_NODES[3..] {
            assert_eq!(fs.stat(&format!("/{n}")).await.unwrap().size, 0, "{n}");
        }
        assert_eq!(fs.stat("/screen.png").await.unwrap().size, 0);
        assert!(fs.stat("/screen.png").await.unwrap().readonly);
        assert!(fs.stat("/random").await.unwrap().readonly);
        assert!(!fs.stat("/speaker").await.unwrap().readonly);
        assert!(!fs.stat("/null").await.unwrap().readonly);

        assert_eq!(fs.stat("/nope").await, Err(Error::NotFound));
        assert_eq!(fs.stat("/nope/x").await, Err(Error::NotFound));
        assert_eq!(fs.stat("/null/x").await, Err(Error::NotDir));
        assert_eq!(
            fs.open("/nope", OpenFlags::READ).await,
            Err(Error::NotFound)
        );
        assert_eq!(
            fs.open("/nope", OpenFlags::CREATE_TRUNC).await,
            Err(Error::NotFound)
        );
        assert_eq!(
            fs.open("/null/x", OpenFlags::READ).await,
            Err(Error::NotDir)
        );
        assert_eq!(fs.open("/", OpenFlags::READ).await, Err(Error::IsDir));
        assert_eq!(fs.opendir("/null").await, Err(Error::NotDir));
        assert_eq!(fs.opendir("/nope").await, Err(Error::NotFound));

        for p in ["/x", "/null", "/"] {
            assert_eq!(fs.mkdir(p).await, Err(Error::PermissionDenied));
            assert_eq!(fs.remove(p).await, Err(Error::PermissionDenied));
            assert_eq!(fs.rename(p, "/y").await, Err(Error::PermissionDenied));
        }
        let st = fs.statvfs().await.unwrap();
        assert_eq!((st.total_bytes, st.free_bytes), (0, 0));
        assert_ne!(st.block_size, 0);
        d.assert_idle();
    });
}

#[test]
fn open_modes_and_flags() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        // (node, readable, writable)
        let table = [
            ("screen.bmp", true, false),
            ("screen.png", true, false),
            ("screen.raw", true, false),
            ("mic.wav", true, true),
            ("speaker", false, true),
            ("touch", false, true),
            ("keys", false, true),
            ("backlight", true, true),
            ("null", true, true),
            ("zero", true, true),
            ("random", true, false),
            ("urandom", true, false),
        ];
        for (name, readable, writable) in table {
            let path = format!("/{name}");
            let r = fs.open(&path, OpenFlags::READ).await;
            assert_eq!(r.is_ok(), readable, "read {name}: {r:?}");
            if let Ok(fh) = r {
                // Reading handles cannot write.
                assert_eq!(fs.write(fh, b"1").await, Err(Error::BadHandle), "{name}");
                assert_eq!(fs.truncate(fh, 0).await, Err(Error::BadHandle), "{name}");
                assert_eq!(fs.fstat(fh).await.unwrap().kind, FileType::Device);
                fs.sync(fh).await.unwrap();
                fs.close(fh).await.unwrap();
            } else {
                assert_eq!(r, Err(Error::PermissionDenied));
            }
            // The flags of `>` and `>>` are accepted on existing nodes.
            for flags in [
                OpenFlags::WRITE,
                OpenFlags::CREATE_TRUNC,
                OpenFlags::CREATE_APPEND,
            ] {
                let w = fs.open(&path, flags).await;
                assert_eq!(w.is_ok(), writable, "write {name}: {w:?}");
                if let Ok(fh) = w {
                    let mut buf = [0u8; 4];
                    assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle), "{name}");
                    fs.truncate(fh, 0).await.unwrap();
                    assert_eq!(fs.seek(fh, SeekFrom::Start(0)).await, Ok(0));
                    fs.close(fh).await.unwrap();
                } else {
                    assert_eq!(w, Err(Error::PermissionDenied));
                }
            }
            assert_eq!(
                fs.open(&path, OpenFlags::CREATE_TRUNC | OpenFlags::EXCL)
                    .await,
                Err(Error::Exists)
            );
            // Without READ or WRITE (`touch`): an inert handle, no side effect.
            let fh = fs.open(&path, OpenFlags::CREATE).await.unwrap();
            let mut buf = [0u8; 4];
            assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));
            assert_eq!(fs.write(fh, b"1").await, Err(Error::BadHandle));
            fs.close(fh).await.unwrap();
            d.assert_idle();
        }
        assert_eq!(
            fs.open("/mic.wav", OpenFlags::READ | OpenFlags::WRITE)
                .await,
            Err(Error::PermissionDenied)
        );
        assert_eq!(
            fs.open("/speaker", OpenFlags::READ | OpenFlags::WRITE)
                .await,
            Err(Error::PermissionDenied)
        );
        assert_eq!(d.mock.mic_starts(), 1, "only the READ open records");
        assert!(d.mock.playbacks().is_empty());
        assert!(d.mock.inputs().is_empty());

        // Stale and foreign handles.
        let fh = fs.open("/null", OpenFlags::READ).await.unwrap();
        fs.close(fh).await.unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));
        assert_eq!(fs.write(fh, &buf).await, Err(Error::BadHandle));
        assert_eq!(fs.seek(fh, SeekFrom::Start(0)).await, Err(Error::BadHandle));
        assert_eq!(fs.fstat(fh).await, Err(Error::BadHandle));
        assert_eq!(fs.close(fh).await, Err(Error::BadHandle));
        assert_eq!(fs.readdir(fh).await, Err(Error::BadHandle));
        fs.release(fh);

        // The handle table is bounded.
        let mut open = Vec::new();
        loop {
            match fs.open("/zero", OpenFlags::READ).await {
                Ok(fh) => open.push(fh),
                Err(e) => {
                    assert_eq!(e, Error::TooManyOpen);
                    break;
                }
            }
        }
        assert_eq!(open.len(), 16);
        // Failing to get a slot must not leave hardware claimed.
        assert_eq!(
            fs.open("/mic.wav", OpenFlags::READ).await,
            Err(Error::TooManyOpen)
        );
        assert_eq!(
            fs.open("/speaker", OpenFlags::WRITE).await,
            Err(Error::TooManyOpen)
        );
        assert_eq!(
            fs.open("/screen.png", OpenFlags::READ).await,
            Err(Error::TooManyOpen)
        );
        assert_eq!(
            fs.open("/screen.bmp", OpenFlags::READ).await,
            Err(Error::TooManyOpen)
        );
        for fh in open {
            fs.release(fh);
        }
        d.assert_idle();
        let fh = fs.open("/speaker", OpenFlags::WRITE).await.unwrap();
        fs.close(fh).await.unwrap();
        d.assert_idle();
    });
}

// ---- screen ------------------------------------------------------------

fn expected_bmp(mock: &MockNodes, w: u16, h: u16) -> Vec<u8> {
    let stride = (w as usize * 3).div_ceil(4) * 4;
    let mut v = Vec::new();
    v.extend_from_slice(b"BM");
    v.extend_from_slice(&((54 + stride * h as usize) as u32).to_le_bytes());
    v.extend_from_slice(&[0; 4]);
    v.extend_from_slice(&54u32.to_le_bytes());
    v.extend_from_slice(&40u32.to_le_bytes());
    v.extend_from_slice(&(w as i32).to_le_bytes());
    v.extend_from_slice(&(h as i32).to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&24u16.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&((stride * h as usize) as u32).to_le_bytes());
    v.extend_from_slice(&2835u32.to_le_bytes());
    v.extend_from_slice(&2835u32.to_le_bytes());
    v.extend_from_slice(&[0; 8]);
    assert_eq!(v.len(), 54);
    for y in (0..h).rev() {
        for x in 0..w {
            let [r, g, b] = rgb(mock.pixel(x, y));
            v.extend_from_slice(&[b, g, r]);
        }
        v.resize(v.len() + stride - w as usize * 3, 0);
    }
    v
}

fn expected_raw(mock: &MockNodes, w: u16, h: u16) -> Vec<u8> {
    let mut v = Vec::new();
    for y in 0..h {
        for x in 0..w {
            v.extend_from_slice(&mock.pixel(x, y).to_le_bytes());
        }
    }
    v
}

fn noise_pixels(w: u16, h: u16, seed: u64) -> Vec<u16> {
    let mut rng = Rng(seed);
    (0..w as usize * h as usize)
        .map(|_| rng.next() as u16)
        .collect()
}

#[test]
fn screen_bmp_and_raw_are_exact() {
    block_on(async {
        for (w, h) in [(320u16, 240u16), (1, 1), (5, 3), (2, 7), (67, 9), (130, 2)] {
            let d = dev_with(MockNodes::with_screen(w, h), DevConfig::default());
            let fs = &d.fs;
            if w != 320 {
                d.mock.set_screen(noise_pixels(w, h, 99 + w as u64));
            }
            for (path, expect) in [
                ("/screen.bmp", expected_bmp(&d.mock, w, h)),
                ("/screen.raw", expected_raw(&d.mock, w, h)),
            ] {
                assert_eq!(
                    fs.stat(path).await.unwrap().size,
                    expect.len() as u64,
                    "{path} {w}x{h}"
                );
                // Sequential, with small odd reads and with large ones.
                for chunk in [1usize, 3, 7, 64, 1000, 70_000] {
                    if chunk < 7 && expect.len() > 20_000 {
                        continue;
                    }
                    let got = read_all(fs, path, chunk).await.unwrap();
                    assert!(got == expect, "{path} {w}x{h} chunk {chunk}");
                }
                // Random access: content is a pure function of the offset.
                let fh = fs.open(path, OpenFlags::READ).await.unwrap();
                assert_eq!(d.mock.screen_holds(), 1);
                assert_eq!(fs.fstat(fh).await.unwrap().size, expect.len() as u64);
                let mut rng = Rng(0xDEAD_BEEF ^ w as u64);
                let mut buf = [0u8; 300];
                for _ in 0..3000 {
                    let off = rng.below(expect.len() + 10);
                    let len = match rng.below(4) {
                        0 => 1 + rng.below(3),
                        1 => 1 + rng.below(13),
                        2 => 1 + rng.below(300),
                        _ => 5,
                    };
                    assert_eq!(
                        fs.seek(fh, SeekFrom::Start(off as u64)).await,
                        Ok(off as u64)
                    );
                    let n = fs.read(fh, &mut buf[..len]).await.unwrap();
                    let want = &expect[off.min(expect.len())..(off + len).min(expect.len())];
                    assert_eq!(&buf[..n], want, "{path} {w}x{h} at {off}+{len}");
                }
                // Relative seeks, the end, and beyond.
                assert_eq!(
                    fs.seek(fh, SeekFrom::End(-1)).await,
                    Ok(expect.len() as u64 - 1)
                );
                assert_eq!(fs.read(fh, &mut buf).await, Ok(1));
                assert_eq!(buf[0], *expect.last().unwrap());
                assert_eq!(fs.read(fh, &mut buf).await, Ok(0));
                assert_eq!(
                    fs.seek(fh, SeekFrom::Current(-1)).await,
                    Ok(expect.len() as u64 - 1)
                );
                assert_eq!(fs.seek(fh, SeekFrom::Start(u64::MAX)).await, Ok(u64::MAX));
                assert_eq!(fs.read(fh, &mut buf).await, Ok(0));
                assert_eq!(
                    fs.seek(fh, SeekFrom::End(-(expect.len() as i64) - 1)).await,
                    Err(Error::Invalid)
                );
                assert_eq!(fs.read(fh, &mut []).await, Ok(0));
                fs.close(fh).await.unwrap();
            }
            d.assert_idle();
        }
    });
}

#[test]
fn bmp_header_fields() {
    block_on(async {
        let d = dev();
        let bmp = read_all(&d.fs, "/screen.bmp", 512).await.unwrap();
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(u32_at(&bmp, 2) as usize, bmp.len());
        assert_eq!(u32_at(&bmp, 10), 54);
        assert_eq!(u32_at(&bmp, 14), 40);
        assert_eq!((u32_at(&bmp, 18), u32_at(&bmp, 22)), (320, 240));
        assert_eq!((u16_at(&bmp, 26), u16_at(&bmp, 28)), (1, 24));
        assert_eq!(u32_at(&bmp, 30), 0);
        // Bottom-up: the first pixel in the file is the bottom-left one.
        let [r, g, b] = rgb(test_pattern(0, 239, 320, 240));
        assert_eq!(&bmp[54..57], &[b, g, r]);
        let [r, g, b] = rgb(test_pattern(319, 0, 320, 240));
        assert_eq!(&bmp[bmp.len() - 3..], &[b, g, r]);
    });
}

fn decode_png(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("png header");
    let mut buf = vec![0; reader.output_buffer_size().expect("size")];
    let info = reader.next_frame(&mut buf).expect("png image data");
    assert_eq!(info.color_type, png::ColorType::Rgb);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    buf.truncate(info.buffer_size());
    // Reads up to IEND: checks the trailing chunks too.
    reader.finish().expect("png trailer");
    (info.width, info.height, buf)
}

fn expected_rgb(mock: &MockNodes, w: u16, h: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h {
        for x in 0..w {
            v.extend_from_slice(&rgb(mock.pixel(x, y)));
        }
    }
    v
}

/// A screen that looks like text: 1-bit glyph cells on a flat background.
fn text_pixels(w: u16, h: u16) -> Vec<u16> {
    let mut rng = Rng(0x7E57_7E57);
    let glyphs: Vec<u64> = (0..40).map(|_| rng.next() & rng.next()).collect();
    let mut px = vec![0x0841u16; w as usize * h as usize];
    for row in 0..(h / 12) {
        for col in 0..(w / 8) {
            let glyph = glyphs[rng.below(glyphs.len())];
            if rng.below(6) == 0 {
                continue; // a space
            }
            for gy in 0..8u16 {
                for gx in 0..6u16 {
                    if glyph >> (gy * 6 + gx) & 1 == 1 {
                        let (x, y) = (col * 8 + gx + 1, row * 12 + gy + 2);
                        px[y as usize * w as usize + x as usize] = 0xFFFF;
                    }
                }
            }
        }
    }
    px
}

#[test]
fn screen_png_decodes_to_the_same_pixels() {
    block_on(async {
        let (w, h) = (320u16, 240u16);
        let n = w as usize * h as usize;
        let at = |i: usize| ((i % w as usize) as u32, (i / w as usize) as u32);
        let images: Vec<(&str, Option<Vec<u16>>)> = vec![
            ("ui test pattern", None),
            ("flat colour", Some(vec![0x2104; n])),
            ("black", Some(vec![0; n])),
            ("white", Some(vec![0xFFFF; n])),
            (
                "horizontal gradient",
                Some(
                    (0..n)
                        .map(|i| ((at(i).0 * 31 / 319) as u16) << 11 | 0x1F)
                        .collect(),
                ),
            ),
            (
                "vertical gradient",
                Some((0..n).map(|i| ((at(i).1 * 63 / 239) as u16) << 5).collect()),
            ),
            (
                "diagonal gradient",
                Some(
                    (0..n)
                        .map(|i| {
                            let (x, y) = at(i);
                            let v = (x + y) * 31 / 558;
                            (v << 11 | (v * 2) << 5 | v) as u16
                        })
                        .collect(),
                ),
            ),
            ("text on flat", Some(text_pixels(w, h))),
            (
                "1-pixel checkerboard",
                Some(
                    (0..n)
                        .map(|i| {
                            if (at(i).0 + at(i).1) % 2 == 0 {
                                0xFFFF
                            } else {
                                0
                            }
                        })
                        .collect(),
                ),
            ),
            (
                "vertical stripes",
                Some(
                    (0..n)
                        .map(|i| if at(i).0 % 16 < 8 { 0xF800 } else { 0x001F })
                        .collect(),
                ),
            ),
            ("noise", Some(noise_pixels(w, h, 4242))),
        ];
        println!(
            "PNG size of a 320x240 screen (raw RGB888 = 230400 bytes, RGB565 = 153600 bytes):"
        );
        for (name, pixels) in images {
            let d = dev();
            if let Some(p) = pixels {
                d.mock.set_screen(p);
            }
            let png = read_all(&d.fs, "/screen.png", 1024).await.unwrap();
            let (pw, ph, data) = decode_png(&png);
            assert_eq!((pw, ph), (320, 240), "{name}");
            assert!(data == expected_rgb(&d.mock, w, h), "pixels differ: {name}");
            println!(
                "  {name:<22} {:>7} bytes  {:>6.2} % of RGB888  {:>6.2} % of RGB565",
                png.len(),
                png.len() as f64 * 100.0 / 230_400.0,
                png.len() as f64 * 100.0 / 153_600.0
            );
            // Loose bounds that catch a regression of the matcher or of
            // the filter choice.
            let limit = match name {
                "ui test pattern" => 4_000,
                "flat colour" | "black" | "white" => 2_500,
                "horizontal gradient" | "vertical gradient" | "vertical stripes" => 3_000,
                "1-pixel checkerboard" => 5_000,
                "text on flat" => 20_000,
                "diagonal gradient" => 20_000,
                // Incompressible: 9 bits per byte at worst.
                _ => 230_400 * 9 / 8 + 4_096,
            };
            assert!(png.len() < limit, "{name}: {} bytes", png.len());
            // The stream does not depend on how it is read.
            for chunk in [1usize, 7, 333, 100_000] {
                if chunk == 1 && png.len() > 50_000 {
                    continue;
                }
                assert!(
                    read_all(&d.fs, "/screen.png", chunk).await.unwrap() == png,
                    "{name} {chunk}"
                );
            }
            d.assert_idle();
        }
    });
}

#[test]
fn screen_png_odd_sizes() {
    block_on(async {
        let sizes = [
            (1u16, 1u16),
            (2, 1),
            (1, 2),
            (3, 3),
            (7, 5),
            (3, 100),
            (1000, 3),
            (87, 1),
            (259, 4),
            (640, 11),
            // A row longer than one Adler-32 block (5552 bytes).
            (2000, 2),
        ];
        for (w, h) in sizes {
            for variant in 0..3 {
                let d = dev_with(MockNodes::with_screen(w, h), DevConfig::default());
                match variant {
                    0 => {}
                    1 => d
                        .mock
                        .set_screen(noise_pixels(w, h, 7 + w as u64 * 31 + h as u64)),
                    _ => d.mock.set_screen(vec![0x07E0; w as usize * h as usize]),
                }
                let png = read_all(&d.fs, "/screen.png", 50).await.unwrap();
                let (pw, ph, data) = decode_png(&png);
                assert_eq!((pw, ph), (w as u32, h as u32));
                assert!(
                    data == expected_rgb(&d.mock, w, h),
                    "{w}x{h} variant {variant}"
                );
                d.assert_idle();
            }
        }
    });
}

#[test]
fn screen_png_is_sequential_only() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        let fh = fs.open("/screen.png", OpenFlags::READ).await.unwrap();
        assert_eq!(d.mock.screen_holds(), 1);
        assert_eq!(fs.fstat(fh).await.unwrap().size, 0);
        // Before the first read: position 0 is where we are.
        assert_eq!(fs.seek(fh, SeekFrom::Start(0)).await, Ok(0));
        assert_eq!(fs.seek(fh, SeekFrom::Current(0)).await, Ok(0));
        assert_eq!(
            fs.seek(fh, SeekFrom::Start(1)).await,
            Err(Error::Unsupported)
        );
        assert_eq!(fs.seek(fh, SeekFrom::End(0)).await, Err(Error::Unsupported));
        let mut buf = [0u8; 100];
        assert_eq!(fs.read(fh, &mut buf).await, Ok(100));
        assert_eq!(&buf[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(fs.seek(fh, SeekFrom::Start(100)).await, Ok(100));
        assert_eq!(fs.seek(fh, SeekFrom::Current(0)).await, Ok(100));
        assert_eq!(
            fs.seek(fh, SeekFrom::Start(0)).await,
            Err(Error::Unsupported)
        );
        assert_eq!(
            fs.seek(fh, SeekFrom::Current(-1)).await,
            Err(Error::Unsupported)
        );
        assert_eq!(
            fs.seek(fh, SeekFrom::Current(1)).await,
            Err(Error::Unsupported)
        );
        // The failed seeks did not disturb the stream.
        let mut rest = buf.to_vec();
        loop {
            let n = fs.read(fh, &mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&buf[..n]);
        }
        assert_eq!(fs.read(fh, &mut buf).await, Ok(0));
        assert_eq!(
            fs.seek(fh, SeekFrom::Start(rest.len() as u64)).await,
            Ok(rest.len() as u64)
        );
        fs.close(fh).await.unwrap();
        let (_, _, data) = decode_png(&rest);
        assert!(data == expected_rgb(&d.mock, 320, 240));
        d.assert_idle();
    });
}

#[test]
fn several_screen_handles_at_once() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        let png_a = fs.open("/screen.png", OpenFlags::READ).await.unwrap();
        let bmp = fs.open("/screen.bmp", OpenFlags::READ).await.unwrap();
        let png_b = fs.open("/screen.png", OpenFlags::READ).await.unwrap();
        let raw = fs.open("/screen.raw", OpenFlags::READ).await.unwrap();
        assert_eq!(d.mock.screen_holds(), 4);
        let handles = [png_a, bmp, png_b, raw];
        let mut out: [Vec<u8>; 4] = Default::default();
        let mut done = [false; 4];
        let mut rng = Rng(5);
        let mut buf = [0u8; 700];
        while done != [true; 4] {
            let i = rng.below(4);
            let len = 1 + rng.below(700);
            let n = fs.read(handles[i], &mut buf[..len]).await.unwrap();
            out[i].extend_from_slice(&buf[..n]);
            done[i] |= n == 0;
        }
        fs.close(png_a).await.unwrap();
        fs.release(bmp);
        fs.release(png_b);
        fs.close(raw).await.unwrap();
        assert!(out[0] == out[2]);
        assert!(decode_png(&out[0]).2 == expected_rgb(&d.mock, 320, 240));
        assert!(out[1] == expected_bmp(&d.mock, 320, 240));
        assert!(out[3] == expected_raw(&d.mock, 320, 240));
        d.assert_idle();
    });
}

#[test]
fn no_screen() {
    block_on(async {
        let d = dev_with(MockNodes::with_screen(0, 0), DevConfig::default());
        for p in ["/screen.bmp", "/screen.raw", "/screen.png"] {
            assert_eq!(d.fs.open(p, OpenFlags::READ).await, Err(Error::Unsupported));
        }
        assert_eq!(d.fs.stat("/screen.raw").await.unwrap().size, 0);
        // No coordinate is valid without a screen.
        assert_eq!(
            write_node(&d.fs, "/touch", &[b"0 0\n"]).await,
            Err(Error::Invalid)
        );
        d.assert_idle();
    });
}

// ---- microphone --------------------------------------------------------

fn short_mic() -> DevConfig {
    DevConfig {
        mic_default_ms: 250,
        mic_max_ms: 2_000,
        ..DevConfig::default()
    }
}

/// Check a recording: header, exact length and the samples of the mock tone.
fn check_wav(d: &Dev, wav: &[u8], rate: u32, ms: u32) {
    let samples = (rate as u64 * ms as u64 / 1000) as usize;
    assert_eq!(
        wav.len(),
        44 + samples * 2,
        "length for {ms} ms at {rate} Hz"
    );
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(u32_at(wav, 4) as usize, wav.len() - 8);
    assert_eq!(&wav[8..16], b"WAVEfmt ");
    assert_eq!(u32_at(wav, 16), 16);
    assert_eq!((u16_at(wav, 20), u16_at(wav, 22)), (1, 1), "PCM mono");
    assert_eq!(u32_at(wav, 24), rate);
    assert_eq!(u32_at(wav, 28), rate * 2);
    assert_eq!((u16_at(wav, 32), u16_at(wav, 34)), (2, 16));
    assert_eq!(&wav[36..40], b"data");
    assert_eq!(u32_at(wav, 40) as usize, samples * 2);
    for i in 0..samples {
        let got = i16::from_le_bytes([wav[44 + 2 * i], wav[45 + 2 * i]]);
        assert_eq!(got, d.mock.mic_sample(i as u32), "sample {i}");
    }
}

#[test]
fn mic_records_the_default_duration() {
    block_on(async {
        // The real defaults: 5 s at 16 kHz.
        let d = dev();
        assert_eq!(d.fs.next_recording_ms(), 5_000);
        let wav = read_all(&d.fs, "/mic.wav", 4096).await.unwrap();
        check_wav(&d, &wav, 16_000, 5_000);
        assert!(wav[44..].iter().any(|&b| b != 0), "a tone, not silence");
        d.assert_idle();
        assert_eq!(d.mock.mic_starts(), 1);
    });
}

#[test]
fn mic_read_sizes_and_rates() {
    block_on(async {
        for (rate, chunk) in [
            (16_000u32, 1usize),
            (16_000, 2),
            (16_000, 3),
            (8_000, 7),
            (24_000, 45),
            (44_100, 257),
            (16_000, 100_000),
        ] {
            let d = dev_with(MockNodes::new(), short_mic());
            d.mock.set_mic(rate, 1000);
            let wav = read_all(&d.fs, "/mic.wav", chunk).await.unwrap();
            check_wav(&d, &wav, rate, 250);
            d.assert_idle();
        }
        // Random read sizes, including odd ones right after the header.
        let d = dev_with(MockNodes::new(), short_mic());
        let fs = &d.fs;
        let fh = fs.open("/mic.wav", OpenFlags::READ).await.unwrap();
        assert!(d.mock.mic_active());
        assert_eq!(fs.fstat(fh).await.unwrap().size, 44 + 8000);
        assert_eq!(fs.stat("/mic.wav").await.unwrap().size, 0);
        let mut rng = Rng(77);
        let mut wav = Vec::new();
        let mut buf = [0u8; 600];
        loop {
            let len = if rng.below(3) == 0 {
                1 + rng.below(4)
            } else {
                1 + rng.below(600)
            };
            assert_eq!(fs.read(fh, &mut []).await, Ok(0));
            let n = fs.read(fh, &mut buf[..len]).await.unwrap();
            if n == 0 {
                break;
            }
            wav.extend_from_slice(&buf[..n]);
            // A recording is a stream.
            let pos = wav.len() as u64;
            assert_eq!(fs.seek(fh, SeekFrom::Start(pos)).await, Ok(pos));
            assert_eq!(
                fs.seek(fh, SeekFrom::Start(0)).await,
                Err(Error::Unsupported)
            );
            assert_eq!(fs.seek(fh, SeekFrom::End(0)).await, Err(Error::Unsupported));
        }
        // The microphone is free as soon as the last sample was captured.
        assert!(!d.mock.mic_active());
        assert_eq!(fs.read(fh, &mut buf).await, Ok(0));
        fs.close(fh).await.unwrap();
        check_wav(&d, &wav, 16_000, 250);
        d.assert_idle();
    });
}

#[test]
fn mic_duration_is_set_by_writing_seconds() {
    block_on(async {
        let d = dev_with(MockNodes::new(), short_mic());
        let fs = &d.fs;
        // `echo 1 > /dev/mic.wav`
        write_node(fs, "/mic.wav", &[b"1\n"]).await.unwrap();
        assert_eq!(fs.next_recording_ms(), 1_000);
        assert_eq!(d.mock.mic_starts(), 0, "writing does not record");
        let wav = read_all(fs, "/mic.wav", 999).await.unwrap();
        check_wav(&d, &wav, 16_000, 1_000);
        // It applied to that recording only.
        assert_eq!(fs.next_recording_ms(), 250);
        let wav = read_all(fs, "/mic.wav", 999).await.unwrap();
        check_wav(&d, &wav, 16_000, 250);

        // Without newline (`printf 0.5`), fractions, a unit, split writes.
        for (pieces, ms) in [
            (&[&b"0.5"[..]][..], 500),
            (&[b"1.", b"25", b"\n"], 1_250),
            (&[b".1\n"], 100),
            (&[b"  0.75s \r\n"], 750),
            (&[b"\n\n", b"1\n", b"\n"], 1_000),
            (&[b"0.3\n0.6\n"], 600),
            (&[b"0.001"], 1),
            // Clamped to the configured maximum.
            (&[b"3600\n"], 2_000),
            (&[b"2.5"], 2_000),
        ] {
            write_node(fs, "/mic.wav", pieces).await.unwrap();
            assert_eq!(fs.next_recording_ms(), ms, "{pieces:?}");
            let wav = read_all(fs, "/mic.wav", 5000).await.unwrap();
            check_wav(&d, &wav, 16_000, ms);
        }

        // Bad input: Invalid, and the pending duration stays as it was.
        write_node(fs, "/mic.wav", &[b"2"]).await.unwrap();
        for bad in [
            &b"abc\n"[..],
            b"0\n",
            b"0.0",
            b"-1\n",
            b"1 2\n",
            b"1e3\n",
            b"1.2.3",
            b"99999999999\n",
            b"1,5\n",
            b"s",
        ] {
            assert_eq!(
                write_node(fs, "/mic.wav", &[bad]).await,
                Err(Error::Invalid),
                "{bad:?}"
            );
        }
        let long = [b'1'; 200];
        assert_eq!(
            write_node(fs, "/mic.wav", &[&long]).await,
            Err(Error::Invalid)
        );
        assert_eq!(fs.next_recording_ms(), 2_000);
        // An empty write changes nothing.
        write_node(fs, "/mic.wav", &[]).await.unwrap();
        write_node(fs, "/mic.wav", &[b"\n"]).await.unwrap();
        assert_eq!(fs.next_recording_ms(), 2_000);
        d.assert_idle();
    });
}

#[test]
fn mic_is_exclusive() {
    block_on(async {
        let d = dev_with(MockNodes::new(), short_mic());
        let fs = &d.fs;
        let a = fs.open("/mic.wav", OpenFlags::READ).await.unwrap();
        assert_eq!(fs.open("/mic.wav", OpenFlags::READ).await, Err(Error::Busy));
        // Setting the next duration is still possible meanwhile.
        write_node(fs, "/mic.wav", &[b"0.5"]).await.unwrap();
        let mut buf = [0u8; 1000];
        assert_eq!(fs.read(a, &mut buf).await, Ok(44));
        assert_eq!(fs.open("/mic.wav", OpenFlags::READ).await, Err(Error::Busy));
        // Giving up half-way stops the microphone.
        fs.release(a);
        d.assert_idle();
        // The duration written during the first recording is still pending.
        let wav = read_all(fs, "/mic.wav", 512).await.unwrap();
        check_wav(&d, &wav, 16_000, 500);

        // A recording that was read to the end no longer blocks the next
        // one, even while its handle is still open.
        let a = fs.open("/mic.wav", OpenFlags::READ).await.unwrap();
        let mut total = 0;
        loop {
            let n = fs.read(a, &mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        assert_eq!(total, 44 + 8000);
        let b = fs.open("/mic.wav", OpenFlags::READ).await.unwrap();
        fs.close(a).await.unwrap();
        assert!(
            d.mock.mic_active(),
            "closing the finished handle must not stop the new one"
        );
        assert_eq!(fs.open("/mic.wav", OpenFlags::READ).await, Err(Error::Busy));
        fs.close(b).await.unwrap();
        d.assert_idle();
        assert_eq!(d.mock.mic_starts(), 4);
    });
}

#[test]
fn mic_failures() {
    block_on(async {
        // The capture ends early: the file is padded with silence.
        let d = dev_with(MockNodes::new(), short_mic());
        d.mock.set_mic_budget(Some(1000));
        let wav = read_all(&d.fs, "/mic.wav", 333).await.unwrap();
        assert_eq!(wav.len(), 44 + 8000);
        assert_eq!(u32_at(&wav, 40), 8000);
        for i in 0..4000 {
            let got = i16::from_le_bytes([wav[44 + 2 * i], wav[45 + 2 * i]]);
            let want = if i < 1000 {
                d.mock.mic_sample(i as u32)
            } else {
                0
            };
            assert_eq!(got, want, "sample {i}");
        }
        d.assert_idle();
        d.mock.set_mic_budget(None);

        // The device refuses to start while the speaker plays: the error
        // comes from open, and the pending duration is kept.
        let fs = &d.fs;
        write_node(fs, "/mic.wav", &[b"1"]).await.unwrap();
        let spk = fs.open("/speaker", OpenFlags::WRITE).await.unwrap();
        write_all(fs, spk, &[1, 0, 2, 0, 3, 0]).await.unwrap();
        assert!(d.mock.speaker_active());
        assert_eq!(fs.open("/mic.wav", OpenFlags::READ).await, Err(Error::Busy));
        assert_eq!(fs.next_recording_ms(), 1_000);
        fs.close(spk).await.unwrap();
        let wav = read_all(fs, "/mic.wav", 4096).await.unwrap();
        check_wav(&d, &wav, 16_000, 1_000);
        d.assert_idle();

        // A device without a microphone.
        struct Bare;
        impl vfs::DeviceNodes for Bare {
            fn screen_size(&self) -> (u16, u16) {
                (2, 2)
            }
            fn screen_read(&self, _x: u16, _y: u16, out: &mut [u16]) {
                out.fill(0x1234);
            }
        }
        let bare = DevFs::new(Rc::new(Bare), DevConfig::default());
        assert_eq!(
            bare.open("/mic.wav", OpenFlags::READ).await,
            Err(Error::Unsupported)
        );
        assert_eq!(
            bare.open("/backlight", OpenFlags::READ).await,
            Err(Error::Unsupported)
        );
        assert_eq!(read_all(&bare, "/random", 8).await, Err(Error::Unsupported));
        assert_eq!(
            write_node(&bare, "/touch", &[b"0 0\n"]).await,
            Err(Error::Unsupported)
        );
        assert_eq!(
            write_node(&bare, "/keys", &[b"A"]).await,
            Err(Error::Unsupported)
        );
        assert_eq!(
            write_node(&bare, "/backlight", &[b"5"]).await,
            Err(Error::Unsupported)
        );
        assert_eq!(
            write_node(&bare, "/speaker", &[&[0u8; 64]]).await,
            Err(Error::Unsupported)
        );
        // Writing the duration works without hardware; so do the screen nodes.
        write_node(&bare, "/mic.wav", &[b"2"]).await.unwrap();
        assert_eq!(
            read_all(&bare, "/screen.raw", 3).await.unwrap(),
            [0x34, 0x12].repeat(4)
        );
        assert_eq!(
            decode_png(&read_all(&bare, "/screen.png", 3).await.unwrap())
                .2
                .len(),
            12
        );
        write_node(&bare, "/speaker", &[]).await.unwrap();
        assert_eq!(bare.open_handles(), 0);
        let proc = ProcFs::new(Rc::new(Bare));
        assert_eq!(
            proc.open("/uptime", OpenFlags::READ).await,
            Err(Error::Unsupported)
        );
        assert_eq!(proc.stat("/uptime").await.unwrap().kind, FileType::Device);
    });
}

// ---- speaker -----------------------------------------------------------

fn riff(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut body = b"WAVE".to_vec();
    for (id, data) in chunks {
        body.extend_from_slice(*id);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&(body.len() as u32).to_le_bytes());
    v.extend_from_slice(&body);
    v
}

fn fmt_chunk(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&tag.to_le_bytes());
    v.extend_from_slice(&channels.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * channels as u32 * bits as u32 / 8).to_le_bytes());
    v.extend_from_slice(&(channels * bits / 8).to_le_bytes());
    v.extend_from_slice(&bits.to_le_bytes());
    v
}

fn pcm16(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

fn played(rate: u32, samples: &[i16]) -> Playback {
    Playback {
        rate,
        samples: samples.to_vec(),
        state: PlayState::Finished,
    }
}

struct WavCase {
    name: &'static str,
    file: Vec<u8>,
    rate: u32,
    samples: Vec<i16>,
}

fn wav_cases() -> Vec<WavCase> {
    let mono: Vec<i16> = vec![0, 1, -1, 1000, -1000, 32767, -32768, 12345, -4321];
    let stereo: Vec<(i16, i16)> = vec![
        (100, 300),
        (-100, -301),
        (32767, 32767),
        (-32768, -32768),
        (32767, -32768),
        (5, 6),
    ];
    let stereo_bytes: Vec<u8> = stereo
        .iter()
        .flat_map(|(l, r)| [l.to_le_bytes(), r.to_le_bytes()].concat())
        .collect();
    let stereo_mix: Vec<i16> = stereo
        .iter()
        .map(|&(l, r)| ((l as i32 + r as i32) >> 1) as i16)
        .collect();
    let eight: Vec<u8> = vec![128, 0, 255, 129, 127, 64, 200];
    let eight_mono: Vec<i16> = eight.iter().map(|&b| (b as i16 - 128) << 8).collect();
    let eight_stereo: Vec<i16> = eight
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| (((p[0] as i32 - 128) * 256 + (p[1] as i32 - 128) * 256) >> 1) as i16)
        .collect();
    let mut extensible = fmt_chunk(0xFFFE, 1, 48_000, 16);
    extensible.extend_from_slice(&22u16.to_le_bytes());
    extensible.extend_from_slice(&[16, 0, 4, 0, 0, 0]);
    extensible.extend_from_slice(&[
        1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71,
    ]);
    vec![
        WavCase {
            name: "mono 16-bit",
            file: riff(&[
                (b"fmt ", fmt_chunk(1, 1, 16_000, 16)),
                (b"data", pcm16(&mono)),
            ]),
            rate: 16_000,
            samples: mono.clone(),
        },
        WavCase {
            name: "stereo 16-bit",
            file: riff(&[
                (b"fmt ", fmt_chunk(1, 2, 44_100, 16)),
                (b"data", stereo_bytes.clone()),
            ]),
            rate: 44_100,
            samples: stereo_mix.clone(),
        },
        WavCase {
            name: "mono 8-bit, odd data length",
            file: riff(&[
                (b"fmt ", fmt_chunk(1, 1, 8_000, 8)),
                (b"data", eight.clone()),
            ]),
            rate: 8_000,
            samples: eight_mono,
        },
        WavCase {
            name: "stereo 8-bit, odd data length, trailing chunk",
            file: riff(&[
                (b"fmt ", fmt_chunk(1, 2, 11_025, 8)),
                (b"data", eight.clone()),
                (b"LIST", b"INFOafter".to_vec()),
            ]),
            rate: 11_025,
            samples: eight_stereo,
        },
        WavCase {
            name: "extra chunks around fmt and data",
            file: riff(&[
                (b"JUNK", vec![0xAA; 7]),
                (b"fmt ", fmt_chunk(1, 1, 24_000, 16)),
                (b"fact", vec![9, 0, 0, 0]),
                (b"LIST", b"INFOISFT\x05\0\0\0abcde\0".to_vec()),
                (b"data", pcm16(&mono)),
                (b"id3 ", vec![1, 2, 3]),
            ]),
            rate: 24_000,
            samples: mono.clone(),
        },
        WavCase {
            name: "18-byte fmt chunk",
            file: riff(&[
                (b"fmt ", [fmt_chunk(1, 1, 22_050, 16), vec![0, 0]].concat()),
                (b"data", pcm16(&mono)),
            ]),
            rate: 22_050,
            samples: mono.clone(),
        },
        WavCase {
            name: "extensible fmt",
            file: riff(&[(b"fmt ", extensible), (b"data", pcm16(&mono))]),
            rate: 48_000,
            samples: mono.clone(),
        },
        WavCase {
            name: "two data chunks",
            file: riff(&[
                (b"fmt ", fmt_chunk(1, 1, 16_000, 16)),
                (b"data", pcm16(&mono[..3])),
                (b"data", pcm16(&mono[3..])),
            ]),
            rate: 16_000,
            samples: mono.clone(),
        },
    ]
}

#[test]
fn speaker_plays_wav_split_at_every_boundary() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        for case in wav_cases() {
            let want = played(case.rate, &case.samples);
            let file = &case.file;
            // Whole, and cut in two at every byte.
            for cut in 0..=file.len() {
                d.mock.clear_playbacks();
                write_node(fs, "/speaker", &[&file[..cut], &file[cut..]])
                    .await
                    .unwrap();
                assert_eq!(
                    d.mock.playbacks(),
                    std::slice::from_ref(&want),
                    "{} cut at {cut}",
                    case.name
                );
                d.assert_idle();
            }
            // One byte per write.
            d.mock.clear_playbacks();
            let bytes: Vec<&[u8]> = file.chunks(1).collect();
            write_node(fs, "/speaker", &bytes).await.unwrap();
            assert_eq!(
                d.mock.playbacks(),
                std::slice::from_ref(&want),
                "{} bytewise",
                case.name
            );
            // Three pieces at random places.
            let mut rng = Rng(case.rate as u64);
            for _ in 0..300 {
                let a = rng.below(file.len() + 1);
                let b = a + rng.below(file.len() + 1 - a);
                d.mock.clear_playbacks();
                write_node(fs, "/speaker", &[&file[..a], &file[a..b], &file[b..]])
                    .await
                    .unwrap();
                assert_eq!(
                    d.mock.playbacks(),
                    std::slice::from_ref(&want),
                    "{} cut at {a},{b}",
                    case.name
                );
            }
        }
        d.assert_idle();
    });
}

#[test]
fn speaker_plays_long_streams_in_blocks() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        let samples: Vec<i16> = (0..5000)
            .map(|i| (i * 13 % 60_000 - 30_000) as i16)
            .collect();
        let file = riff(&[
            (b"fmt ", fmt_chunk(1, 1, 16_000, 16)),
            (b"data", pcm16(&samples)),
        ]);
        for chunk in [1usize, 2, 3, 255, 256, 257, 1000, 4096, 100_000] {
            d.mock.clear_playbacks();
            let pieces: Vec<&[u8]> = file.chunks(chunk).collect();
            write_node(fs, "/speaker", &pieces).await.unwrap();
            assert_eq!(
                d.mock.playbacks(),
                [played(16_000, &samples)],
                "chunk {chunk}"
            );
        }
        // Streamed WAVs announce no length (0 or 0xFFFFFFFF).
        for len_field in [0u32, u32::MAX] {
            let mut stream = file[..file.len() - samples.len() * 2 - 4].to_vec();
            stream.extend_from_slice(&len_field.to_le_bytes());
            stream.extend_from_slice(&pcm16(&samples));
            d.mock.clear_playbacks();
            write_node(fs, "/speaker", &[&stream]).await.unwrap();
            assert_eq!(d.mock.playbacks(), [played(16_000, &samples)]);
        }
        // A data chunk that ends early: what arrived is played.
        d.mock.clear_playbacks();
        write_node(fs, "/speaker", &[&file[..file.len() - 4001]])
            .await
            .unwrap();
        assert_eq!(d.mock.playbacks(), [played(16_000, &samples[..2999])]);
        d.assert_idle();
        const { assert!(AUDIO_BLOCK < 5000) };
    });
}

#[test]
fn speaker_plays_raw_pcm() {
    block_on(async {
        let d = dev_with(
            MockNodes::new(),
            DevConfig {
                raw_pcm_rate: 12_000,
                ..DevConfig::default()
            },
        );
        let fs = &d.fs;
        let samples: Vec<i16> = (0..700).map(|i| (i * 91 - 30_000) as i16).collect();
        let bytes = pcm16(&samples);
        for cut in 0..=bytes.len() {
            d.mock.clear_playbacks();
            write_node(fs, "/speaker", &[&bytes[..cut], &bytes[cut..]])
                .await
                .unwrap();
            assert_eq!(d.mock.playbacks(), [played(12_000, &samples)], "cut {cut}");
        }
        // Odd pieces all the way.
        d.mock.clear_playbacks();
        let pieces: Vec<&[u8]> = bytes.chunks(3).collect();
        write_node(fs, "/speaker", &pieces).await.unwrap();
        assert_eq!(d.mock.playbacks(), [played(12_000, &samples)]);
        // A trailing odd byte is dropped.
        d.mock.clear_playbacks();
        write_node(fs, "/speaker", &[&bytes[..9]]).await.unwrap();
        assert_eq!(d.mock.playbacks(), [played(12_000, &samples[..4])]);
        // Shorter than the RIFF probe.
        d.mock.clear_playbacks();
        write_node(fs, "/speaker", &[&bytes[..2]]).await.unwrap();
        assert_eq!(d.mock.playbacks(), [played(12_000, &samples[..1])]);
        d.mock.clear_playbacks();
        write_node(fs, "/speaker", &[&bytes[..3]]).await.unwrap();
        assert_eq!(d.mock.playbacks(), [played(12_000, &samples[..1])]);
        // Nothing, or less than one sample: nothing is played.
        d.mock.clear_playbacks();
        write_node(fs, "/speaker", &[]).await.unwrap();
        write_node(fs, "/speaker", &[b""]).await.unwrap();
        write_node(fs, "/speaker", &[b"x"]).await.unwrap();
        assert!(d.mock.playbacks().is_empty());
        d.assert_idle();
    });
}

#[test]
fn speaker_rejects_malformed_and_unsupported_input() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        let good_fmt = fmt_chunk(1, 1, 16_000, 16);
        let cases: Vec<(&str, Vec<u8>, Error)> = vec![
            (
                "not WAVE",
                b"RIFF\x10\0\0\0AVI LIST....".to_vec(),
                Error::Invalid,
            ),
            ("only RIFF", b"RIFF".to_vec(), Error::Invalid),
            (
                "RIFF header only",
                b"RIFF\0\0\0\0WAVE".to_vec(),
                Error::Invalid,
            ),
            (
                "data before fmt",
                riff(&[(b"data", vec![0; 8]), (b"fmt ", good_fmt.clone())]),
                Error::Invalid,
            ),
            (
                "short fmt",
                riff(&[(b"fmt ", vec![1, 0, 1, 0]), (b"data", vec![0; 8])]),
                Error::Invalid,
            ),
            (
                "no data chunk",
                riff(&[(b"fmt ", good_fmt.clone()), (b"LIST", vec![0; 6])]),
                Error::Invalid,
            ),
            (
                "truncated fmt",
                riff(&[(b"fmt ", good_fmt.clone())])[..30].to_vec(),
                Error::Invalid,
            ),
            (
                "truncated chunk header",
                [riff(&[(b"fmt ", good_fmt.clone())]), b"dat".to_vec()].concat(),
                Error::Invalid,
            ),
            (
                "rate 0",
                riff(&[(b"fmt ", fmt_chunk(1, 1, 0, 16)), (b"data", vec![0; 8])]),
                Error::Invalid,
            ),
            (
                "0 channels",
                riff(&[(b"fmt ", fmt_chunk(1, 0, 8000, 16)), (b"data", vec![0; 8])]),
                Error::Invalid,
            ),
            (
                "float",
                riff(&[(b"fmt ", fmt_chunk(3, 1, 8000, 32)), (b"data", vec![0; 8])]),
                Error::Unsupported,
            ),
            (
                "24-bit",
                riff(&[(b"fmt ", fmt_chunk(1, 1, 8000, 24)), (b"data", vec![0; 9])]),
                Error::Unsupported,
            ),
            (
                "6 channels",
                riff(&[(b"fmt ", fmt_chunk(1, 6, 8000, 16)), (b"data", vec![0; 12])]),
                Error::Unsupported,
            ),
            (
                "a-law",
                riff(&[(b"fmt ", fmt_chunk(6, 1, 8000, 8)), (b"data", vec![0; 8])]),
                Error::Unsupported,
            ),
            (
                "huge junk chunk swallows the rest",
                [
                    riff(&[(b"fmt ", good_fmt.clone())]),
                    b"junk\xFF\xFF\xFF\xFFabcdefgh".to_vec(),
                ]
                .concat(),
                Error::Invalid,
            ),
        ];
        for (name, file, want) in cases {
            for cut in 0..=file.len() {
                d.mock.clear_playbacks();
                let res = write_node(fs, "/speaker", &[&file[..cut], &file[cut..]]).await;
                assert_eq!(res, Err(want), "{name} cut at {cut}");
                assert!(
                    d.mock.playbacks().is_empty(),
                    "{name}: nothing may be played"
                );
                d.assert_idle();
            }
        }

        // After a failed write the handle keeps failing; close is quiet.
        let fh = fs.open("/speaker", OpenFlags::WRITE).await.unwrap();
        assert_eq!(fs.write(fh, b"RIFF\0\0\0\0WAVX").await, Err(Error::Invalid));
        assert_eq!(fs.write(fh, &[0; 16]).await, Err(Error::Invalid));
        assert_eq!(fs.close(fh).await, Ok(()));
        d.assert_idle();

        // The hardware rejects the sample rate: the error comes from the
        // write that completes the header, and nothing is played.
        d.mock.set_speaker_max_rate(48_000);
        let file = riff(&[
            (b"fmt ", fmt_chunk(1, 1, 96_000, 16)),
            (b"data", vec![0; 64]),
        ]);
        let fh = fs.open("/speaker", OpenFlags::WRITE).await.unwrap();
        assert_eq!(fs.write(fh, &file[..40]).await, Ok(40));
        assert_eq!(fs.write(fh, &file[40..]).await, Err(Error::Unsupported));
        assert_eq!(fs.write(fh, &[0; 4]).await, Err(Error::Unsupported));
        fs.close(fh).await.unwrap();
        assert!(d.mock.playbacks().is_empty());
        let ok = riff(&[
            (b"fmt ", fmt_chunk(1, 1, 48_000, 16)),
            (b"data", pcm16(&[1, 2, 3])),
        ]);
        write_node(fs, "/speaker", &[&ok]).await.unwrap();
        assert_eq!(d.mock.playbacks(), [played(48_000, &[1, 2, 3])]);
        d.assert_idle();
    });
}

#[test]
fn speaker_is_exclusive_and_aborts_on_release() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        let a = fs.open("/speaker", OpenFlags::WRITE).await.unwrap();
        assert_eq!(
            fs.open("/speaker", OpenFlags::WRITE).await,
            Err(Error::Busy)
        );
        assert_eq!(
            fs.open("/speaker", OpenFlags::CREATE_TRUNC).await,
            Err(Error::Busy)
        );
        // Opening alone does not start the hardware.
        assert!(!d.mock.speaker_active());
        write_all(fs, a, &pcm16(&[1, 2, 3, 4])).await.unwrap();
        assert!(d.mock.speaker_active());
        // A cancelled writer: release aborts the playback.
        fs.release(a);
        d.assert_idle();
        let plays = d.mock.playbacks();
        assert_eq!(plays.len(), 1);
        assert_eq!(plays[0].state, PlayState::Aborted);
        assert_eq!(plays[0].samples, [1, 2, 3, 4]);
        // Free again.
        d.mock.clear_playbacks();
        write_node(fs, "/speaker", &[&pcm16(&[9, 8])])
            .await
            .unwrap();
        assert_eq!(d.mock.playbacks(), [played(16_000, &[9, 8])]);
        // Released before any data: nothing happened.
        d.mock.clear_playbacks();
        let a = fs.open("/speaker", OpenFlags::WRITE).await.unwrap();
        fs.release(a);
        assert!(d.mock.playbacks().is_empty());
        d.assert_idle();

        // The microphone is recording: the speaker cannot start.
        let mic = fs.open("/mic.wav", OpenFlags::READ).await.unwrap();
        assert_eq!(
            write_node(fs, "/speaker", &[&pcm16(&[1, 2, 3])]).await,
            Err(Error::Busy)
        );
        fs.close(mic).await.unwrap();
        assert!(d.mock.playbacks().is_empty());
        d.assert_idle();
    });
}

// ---- touch, keys, backlight -------------------------------------------

fn tap(x: u16, y: u16, ms: u32) -> InputEvent {
    InputEvent::Tap { x, y, ms }
}

fn swipe(x1: u16, y1: u16, x2: u16, y2: u16, ms: u32) -> InputEvent {
    InputEvent::Swipe { x1, y1, x2, y2, ms }
}

fn key(key: Key, ms: u32) -> InputEvent {
    InputEvent::Key { key, ms }
}

#[test]
fn touch_lines() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        let cfg = DevConfig::default();
        let good: Vec<(&[&[u8]], Vec<InputEvent>)> = vec![
            (&[b"10 20\n"], vec![tap(10, 20, cfg.tap_ms)]),
            (&[b"10 20"], vec![tap(10, 20, cfg.tap_ms)]),
            (&[b"0 0 0\n"], vec![tap(0, 0, 0)]),
            (&[b"319 239 500\n"], vec![tap(319, 239, 500)]),
            (&[b"1 2 3 4\n"], vec![swipe(1, 2, 3, 4, cfg.swipe_ms)]),
            (
                &[b"300 100 20 100 250"],
                vec![swipe(300, 100, 20, 100, 250)],
            ),
            (
                &[b"  10,20 \r\n\r\n\n1,2,3,4,5\r\n"],
                vec![tap(10, 20, cfg.tap_ms), swipe(1, 2, 3, 4, 5)],
            ),
            (
                &[b"1 1\n2 2\n3 3"],
                vec![
                    tap(1, 1, cfg.tap_ms),
                    tap(2, 2, cfg.tap_ms),
                    tap(3, 3, cfg.tap_ms),
                ],
            ),
            (
                &[b"1", b"0 2", b"0\n5 ", b"6", b" 7", b"\n"],
                vec![tap(10, 20, cfg.tap_ms), tap(5, 6, 7)],
            ),
            (&[b"7 8 10000\n"], vec![tap(7, 8, 10_000)]),
            (&[b"\n", b"", b"   \n"], vec![]),
            (&[], vec![]),
        ];
        for (pieces, want) in good {
            d.mock.clear_inputs();
            write_node(fs, "/touch", pieces).await.unwrap();
            assert_eq!(d.mock.inputs(), want, "{pieces:?}");
        }
        let bad: [&[u8]; 16] = [
            b"320 0\n",
            b"0 240\n",
            b"5\n",
            b"1 2 3 4 5 6\n",
            b"1 2 3 4 5 6 7 8\n",
            b"a b\n",
            b"-1 5\n",
            b"1.5 2\n",
            b"10 20 10001\n",
            b"1 2 3 4 10001\n",
            b"1 2 320 4\n",
            b"1 2 3 240 50\n",
            b"99999999999 1\n",
            b"tap 1 2\n",
            b"1 2;3 4\n",
            b"12",
        ];
        for line in bad {
            d.mock.clear_inputs();
            assert_eq!(
                write_node(fs, "/touch", &[line]).await,
                Err(Error::Invalid),
                "{line:?}"
            );
            assert!(d.mock.inputs().is_empty(), "{line:?}");
        }
        // A line that is too long.
        let long = [b'1'; 100];
        assert_eq!(
            write_node(fs, "/touch", &[&long]).await,
            Err(Error::Invalid)
        );

        // Lines before a bad one have run; the handle stays usable after it.
        d.mock.clear_inputs();
        let fh = fs.open("/touch", OpenFlags::CREATE_APPEND).await.unwrap();
        assert_eq!(fs.write(fh, b"1 1\nbad\n2 2\n").await, Err(Error::Invalid));
        assert_eq!(d.mock.inputs(), [tap(1, 1, cfg.tap_ms)]);
        assert_eq!(fs.write(fh, b"3 3\n4 4").await, Ok(7));
        assert_eq!(
            d.mock.inputs(),
            [tap(1, 1, cfg.tap_ms), tap(3, 3, cfg.tap_ms)]
        );
        // A released handle does not run its unfinished line.
        fs.release(fh);
        assert_eq!(d.mock.inputs().len(), 2);
        d.assert_idle();
    });
}

#[test]
fn key_lines() {
    block_on(async {
        let d = dev_with(
            MockNodes::new(),
            DevConfig {
                key_ms: 40,
                ..DevConfig::default()
            },
        );
        let fs = &d.fs;
        let good: Vec<(&[&[u8]], Vec<InputEvent>)> = vec![
            (&[b"A"], vec![key(Key::A, 40)]),
            (&[b"b\n"], vec![key(Key::B, 40)]),
            (&[b"C 500\n"], vec![key(Key::C, 500)]),
            (
                &[b"A B C\n"],
                vec![key(Key::A, 40), key(Key::B, 40), key(Key::C, 40)],
            ),
            (
                &[b"a 100 b c 5"],
                vec![key(Key::A, 100), key(Key::B, 40), key(Key::C, 5)],
            ),
            (
                &[b"a,0\r\nB\tc\n"],
                vec![key(Key::A, 0), key(Key::B, 40), key(Key::C, 40)],
            ),
            (
                &[b"A", b" 2", b"5\nB"],
                vec![key(Key::A, 25), key(Key::B, 40)],
            ),
            (&[b"\n \n"], vec![]),
        ];
        for (pieces, want) in good {
            d.mock.clear_inputs();
            write_node(fs, "/keys", pieces).await.unwrap();
            assert_eq!(d.mock.inputs(), want, "{pieces:?}");
        }
        let bad: [&[u8]; 9] = [
            b"D\n",
            b"5\n",
            b"A 5 5\n",
            b"AB\n",
            b"A 10001\n",
            b"A B x\n",
            b"A -5\n",
            b"A 99999999999\n",
            b"home",
        ];
        for line in bad {
            d.mock.clear_inputs();
            assert_eq!(
                write_node(fs, "/keys", &[line]).await,
                Err(Error::Invalid),
                "{line:?}"
            );
            // The whole line is checked before any key is pressed.
            assert!(d.mock.inputs().is_empty(), "{line:?}");
        }
        d.assert_idle();
    });
}

#[test]
fn backlight_reads_and_writes() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        assert_eq!(read_all(fs, "/backlight", 16).await.unwrap(), b"80\n");
        assert_eq!(read_all(fs, "/backlight", 1).await.unwrap(), b"80\n");
        for (text, value, shown) in [
            (&b"55\n"[..], 55u8, &b"55\n"[..]),
            (b"0", 0, b"0\n"),
            (b"100", 100, b"100\n"),
            (b" 7 \r\n", 7, b"7\n"),
            (b"42%\n", 42, b"42\n"),
            (b"1\n2\n3\n", 3, b"3\n"),
        ] {
            write_node(fs, "/backlight", &[text]).await.unwrap();
            assert_eq!(d.mock.backlight_value(), value);
            assert_eq!(read_all(fs, "/backlight", 2).await.unwrap(), shown);
        }
        write_node(fs, "/backlight", &[b"9", b"9", b"\n"])
            .await
            .unwrap();
        assert_eq!(d.mock.backlight_value(), 99);
        for bad in [&b"101\n"[..], b"x\n", b"-1", b"5 6\n", b"1.5", b"256", b"%"] {
            assert_eq!(
                write_node(fs, "/backlight", &[bad]).await,
                Err(Error::Invalid),
                "{bad:?}"
            );
            assert_eq!(d.mock.backlight_value(), 99);
        }
        write_node(fs, "/backlight", &[]).await.unwrap();
        assert_eq!(d.mock.backlight_value(), 99);

        // One handle for both directions; the text read is the value at open.
        let fh = fs
            .open("/backlight", OpenFlags::READ | OpenFlags::WRITE)
            .await
            .unwrap();
        assert_eq!(fs.write(fh, b"10\n").await, Ok(3));
        let mut buf = [0u8; 8];
        assert_eq!(fs.read(fh, &mut buf).await, Ok(3));
        assert_eq!(&buf[..3], b"99\n");
        assert_eq!(fs.read(fh, &mut buf).await, Ok(0));
        assert_eq!(fs.seek(fh, SeekFrom::Start(1)).await, Ok(1));
        assert_eq!(fs.read(fh, &mut buf).await, Ok(2));
        assert_eq!(&buf[..2], b"9\n");
        assert_eq!(fs.seek(fh, SeekFrom::End(-3)).await, Ok(0));
        assert_eq!(fs.seek(fh, SeekFrom::Start(50)).await, Ok(3));
        assert_eq!(fs.read(fh, &mut buf).await, Ok(0));
        fs.close(fh).await.unwrap();
        assert_eq!(d.mock.backlight_value(), 10);
        d.assert_idle();
    });
}

// ---- null, zero, random ------------------------------------------------

#[test]
fn null_zero_random() {
    block_on(async {
        let d = dev();
        let fs = &d.fs;
        assert_eq!(read_all(fs, "/null", 64).await.unwrap(), b"");
        write_node(fs, "/null", &[b"discarded", &[0u8; 5000]])
            .await
            .unwrap();
        write_node(fs, "/zero", &[b"discarded"]).await.unwrap();

        let fh = fs.open("/zero", OpenFlags::READ).await.unwrap();
        let mut buf = [0xAAu8; 777];
        assert_eq!(fs.read(fh, &mut buf).await, Ok(777));
        assert!(buf.iter().all(|&b| b == 0));
        assert_eq!(fs.read(fh, &mut buf[..1]).await, Ok(1));
        assert_eq!(fs.seek(fh, SeekFrom::Start(123)).await, Ok(0));
        fs.close(fh).await.unwrap();

        for node in ["/random", "/urandom"] {
            d.mock.seed(42);
            let fh = fs.open(node, OpenFlags::READ).await.unwrap();
            let mut a = [0u8; 256];
            let mut b = [0u8; 256];
            assert_eq!(fs.read(fh, &mut a).await, Ok(256));
            assert_eq!(fs.read(fh, &mut b).await, Ok(256));
            fs.close(fh).await.unwrap();
            assert_ne!(a, b);
            assert!(a.iter().filter(|&&x| x == 0).count() < 20);
            // Seeded: the same bytes again.
            d.mock.seed(42);
            let fh = fs.open(node, OpenFlags::READ).await.unwrap();
            let mut c = [0u8; 256];
            assert_eq!(fs.read(fh, &mut c[..100]).await, Ok(100));
            assert_eq!(fs.read(fh, &mut c[100..]).await, Ok(156));
            fs.close(fh).await.unwrap();
            assert_eq!(a, c);
        }
        d.assert_idle();
    });
}

// ---- /proc -------------------------------------------------------------

#[test]
fn proc_files() {
    block_on(async {
        let mock = Rc::new(MockNodes::new());
        let fs = ProcFs::new(mock.clone());
        assert_eq!(fs.fs_name(), "proc");
        assert!(fs.stat("/").await.unwrap().is_dir());

        let dir = fs.opendir("/").await.unwrap();
        let mut names = Vec::new();
        while let Some(e) = fs.readdir(dir).await.unwrap() {
            assert_eq!(e.meta.kind, FileType::Device);
            assert_eq!(e.meta.size, 0);
            assert!(e.meta.readonly);
            names.push(e.name);
        }
        assert!(fs.fstat(dir).await.unwrap().is_dir());
        let mut buf = [0u8; 64];
        assert_eq!(fs.read(dir, &mut buf).await, Err(Error::IsDir));
        fs.close(dir).await.unwrap();
        assert_eq!(names, DEFAULT_PROC_NODES);
        assert_eq!(
            names,
            ["meminfo", "uptime", "wifi", "apps", "version", "battery"]
        );

        for name in DEFAULT_PROC_NODES {
            let text = read_all(&fs, &format!("/{name}"), 5).await.unwrap();
            assert!(!text.is_empty() && text.ends_with(b"\n"), "{name}");
            let m = fs.stat(&format!("/{name}")).await.unwrap();
            assert_eq!((m.kind, m.size, m.readonly), (FileType::Device, 0, true));
        }
        assert_eq!(read_all(&fs, "/uptime", 100).await.unwrap(), b"123.45\n");

        // The content is a snapshot taken at open.
        let fh = fs.open("/uptime", OpenFlags::READ).await.unwrap();
        mock.set_proc("uptime", "999.00\n");
        assert_eq!(fs.fstat(fh).await.unwrap().size, 7);
        assert_eq!(fs.read(fh, &mut buf[..3]).await, Ok(3));
        assert_eq!(fs.read(fh, &mut buf[3..]).await, Ok(4));
        assert_eq!(&buf[..7], b"123.45\n");
        assert_eq!(fs.read(fh, &mut buf).await, Ok(0));
        assert_eq!(fs.seek(fh, SeekFrom::Start(4)).await, Ok(4));
        assert_eq!(fs.read(fh, &mut buf).await, Ok(3));
        assert_eq!(&buf[..3], b"45\n");
        assert_eq!(fs.seek(fh, SeekFrom::End(-7)).await, Ok(0));
        assert_eq!(fs.seek(fh, SeekFrom::Current(2)).await, Ok(2));
        assert_eq!(
            fs.seek(fh, SeekFrom::Current(-3)).await,
            Err(Error::Invalid)
        );
        assert_eq!(fs.seek(fh, SeekFrom::Start(1000)).await, Ok(1000));
        assert_eq!(fs.read(fh, &mut buf).await, Ok(0));
        assert_eq!(fs.write(fh, b"x").await, Err(Error::BadHandle));
        assert_eq!(fs.truncate(fh, 0).await, Err(Error::BadHandle));
        fs.sync(fh).await.unwrap();
        fs.close(fh).await.unwrap();
        assert_eq!(read_all(&fs, "/uptime", 100).await.unwrap(), b"999.00\n");

        // Permissions and errors.
        for flags in [
            OpenFlags::WRITE,
            OpenFlags::CREATE_TRUNC,
            OpenFlags::CREATE_APPEND,
            OpenFlags::READ | OpenFlags::WRITE,
        ] {
            assert_eq!(
                fs.open("/uptime", flags).await,
                Err(Error::PermissionDenied)
            );
        }
        assert_eq!(
            fs.open("/uptime", OpenFlags::CREATE | OpenFlags::EXCL)
                .await,
            Err(Error::Exists)
        );
        assert_eq!(
            fs.open("/nope", OpenFlags::READ).await,
            Err(Error::NotFound)
        );
        assert_eq!(
            fs.open("/nope", OpenFlags::CREATE_TRUNC).await,
            Err(Error::NotFound)
        );
        assert_eq!(fs.stat("/nope").await, Err(Error::NotFound));
        assert_eq!(fs.stat("/uptime/x").await, Err(Error::NotDir));
        assert_eq!(fs.open("/", OpenFlags::READ).await, Err(Error::IsDir));
        assert_eq!(fs.opendir("/uptime").await, Err(Error::NotDir));
        assert_eq!(fs.opendir("/nope").await, Err(Error::NotFound));
        assert_eq!(fs.mkdir("/x").await, Err(Error::PermissionDenied));
        assert_eq!(fs.remove("/uptime").await, Err(Error::PermissionDenied));
        assert_eq!(
            fs.rename("/uptime", "/x").await,
            Err(Error::PermissionDenied)
        );
        assert_ne!(fs.statvfs().await.unwrap().block_size, 0);
        let fh = fs.open("/wifi", OpenFlags::READ).await.unwrap();
        fs.release(fh);
        assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));
        assert_eq!(fs.readdir(fh).await, Err(Error::BadHandle));
        assert_eq!(fs.open_handles(), 0);

        // The firmware can add nodes; a listed node without content fails.
        static MORE: [&str; 3] = ["uptime", "tasks", "ghost"];
        mock.set_proc_nodes(&MORE);
        mock.set_proc("tasks", "ui\nnet\n");
        assert_eq!(read_all(&fs, "/tasks", 100).await.unwrap(), b"ui\nnet\n");
        assert_eq!(
            fs.open("/ghost", OpenFlags::READ).await,
            Err(Error::Unsupported)
        );
        assert_eq!(fs.stat("/ghost").await.unwrap().kind, FileType::Device);
        assert_eq!(fs.stat("/wifi").await, Err(Error::NotFound));
        let dir = fs.opendir("/").await.unwrap();
        let mut names = Vec::new();
        while let Some(e) = fs.readdir(dir).await.unwrap() {
            names.push(e.name);
        }
        fs.release(dir);
        assert_eq!(names, MORE);
        assert_eq!(fs.open_handles(), 0);
    });
}

// ---- cancellation and concurrency -------------------------------------

#[test]
fn cancelled_calls_leave_nothing_behind() {
    let d = dev_with(MockNodes::new(), short_mic());
    let fs = &d.fs;
    d.mock.set_yielding(true);
    let wav = riff(&[
        (b"fmt ", fmt_chunk(1, 1, 16_000, 16)),
        (b"data", pcm16(&[5; 600])),
    ]);

    for polls in 0..12 {
        // A recording whose reader is cancelled inside mic_read.
        let fh = block_on(fs.open("/mic.wav", OpenFlags::READ)).unwrap();
        let mut buf = [0u8; 300];
        assert_eq!(block_on(fs.read(fh, &mut buf)), Ok(44));
        let r = poll_then_drop(fs.read(fh, &mut buf), polls);
        assert_eq!(r.is_some(), polls >= 2, "one suspension per mic_read");
        assert!(d.mock.mic_active());
        fs.release(fh);
        d.assert_idle();
        // Nothing is locked: the next recording works and is complete.
        let rec = block_on(read_all(fs, "/mic.wav", 1000)).unwrap();
        check_wav(&d, &rec, 16_000, 250);
        d.assert_idle();

        // A playback whose writer is cancelled inside speaker_write.
        d.mock.clear_playbacks();
        let fh = block_on(fs.open("/speaker", OpenFlags::WRITE)).unwrap();
        let r = poll_then_drop(fs.write(fh, &wav), polls);
        if polls >= 1 {
            assert!(
                d.mock.speaker_active(),
                "started before the first suspension"
            );
        }
        fs.release(fh);
        d.assert_idle();
        match r {
            Some(r) => assert_eq!(r, Ok(wav.len())),
            None => assert!(polls < 7),
        }
        if polls >= 1 {
            let plays = d.mock.playbacks();
            assert_eq!(plays.len(), 1);
            assert_eq!(plays[0].state, PlayState::Aborted);
        }

        // A playback whose close is cancelled while it drains.
        d.mock.clear_playbacks();
        let fh = block_on(fs.open("/speaker", OpenFlags::WRITE)).unwrap();
        block_on(write_all(fs, fh, &wav)).unwrap();
        let r = poll_then_drop(fs.close(fh), polls);
        if polls == 0 {
            // The close never ran; the VFS releases the handle.
            fs.release(fh);
        }
        d.assert_idle();
        let plays = d.mock.playbacks();
        assert_eq!(plays.len(), 1);
        assert_eq!(plays[0].samples, [5; 600]);
        match r {
            Some(r) => {
                assert_eq!(r, Ok(()));
                assert_eq!(plays[0].state, PlayState::Finished);
            }
            None => assert_eq!(plays[0].state, PlayState::Aborted),
        }
        // The speaker is free again.
        d.mock.clear_playbacks();
        block_on(write_node(fs, "/speaker", &[&wav])).unwrap();
        assert_eq!(d.mock.playbacks(), [played(16_000, &[5; 600])]);

        // Touch and keys cancelled inside the injected gesture.
        d.mock.clear_inputs();
        let fh = block_on(fs.open("/touch", OpenFlags::WRITE)).unwrap();
        let r = poll_then_drop(fs.write(fh, b"1 1\n2 2\n3 3\n"), polls);
        fs.release(fh);
        d.assert_idle();
        let n = d.mock.inputs().len();
        assert_eq!(
            n,
            if r.is_some() {
                3
            } else {
                polls.saturating_sub(1).min(3)
            }
        );
        let fh = block_on(fs.open("/keys", OpenFlags::WRITE)).unwrap();
        block_on(fs.write(fh, b"A B C")).unwrap();
        let _ = poll_then_drop(fs.close(fh), polls);
        if polls == 0 {
            fs.release(fh);
        }
        d.assert_idle();
        let fh = block_on(fs.open("/backlight", OpenFlags::WRITE)).unwrap();
        let _ = poll_then_drop(fs.write(fh, b"33\n"), polls);
        fs.release(fh);
        d.assert_idle();
        // Everything still works afterwards.
        block_on(write_node(fs, "/touch", &[b"9 9"])).unwrap();
        assert_eq!(d.mock.inputs().last(), Some(&tap(9, 9, 60)));
    }
}

#[test]
fn tasks_interleave_at_await_points() {
    block_on(async {
        let d = dev_with(MockNodes::new(), short_mic());
        let fs = &d.fs;
        d.mock.set_yielding(true);
        let recorder = async { read_all(fs, "/mic.wav", 100).await.unwrap() };
        let screenshot = async {
            let mut out = Vec::new();
            let fh = fs.open("/screen.png", OpenFlags::READ).await.unwrap();
            let mut buf = [0u8; 64];
            loop {
                let n = fs.read(fh, &mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
                embassy_futures::yield_now().await;
            }
            fs.close(fh).await.unwrap();
            out
        };
        let fingers = async {
            for i in 0..50u16 {
                write_node(fs, "/touch", &[format!("{i} {i}\n").as_bytes()])
                    .await
                    .unwrap();
                write_node(fs, "/keys", &[b"a b"]).await.unwrap();
                write_node(fs, "/backlight", &[b"30"]).await.unwrap();
            }
        };
        let second_recorder = async {
            // Loses against the first one, at whatever point it runs.
            embassy_futures::yield_now().await;
            fs.open("/mic.wav", OpenFlags::READ).await
        };
        let (rec, png, (), second) =
            embassy_futures::join::join4(recorder, screenshot, fingers, second_recorder).await;
        check_wav(&d, &rec, 16_000, 250);
        assert!(decode_png(&png).2 == expected_rgb(&d.mock, 320, 240));
        assert_eq!(second, Err(Error::Busy));
        assert_eq!(d.mock.inputs().len(), 150);
        assert_eq!(d.mock.backlight_value(), 30);
        d.assert_idle();
    });
}

// ---- robustness --------------------------------------------------------

#[test]
fn random_operations_never_panic() {
    block_on(async {
        let d = dev_with(MockNodes::with_screen(37, 11), short_mic());
        let fs = &d.fs;
        let proc = ProcFs::new(d.mock.clone());
        let mut rng = Rng(0x0BAD_5EED);
        let alphabet: &[u8] = b"0123456789 ,.\n\rABCabcRIFWVEfmtda \xff\x00-%s;x";
        let flag_sets = [
            OpenFlags::READ,
            OpenFlags::WRITE,
            OpenFlags::CREATE_TRUNC,
            OpenFlags::CREATE_APPEND,
            OpenFlags::READ | OpenFlags::WRITE,
            OpenFlags::CREATE,
            OpenFlags(0),
            OpenFlags(0xFF),
        ];
        let mut open: Vec<(bool, vfs::Fh)> = Vec::new();
        let mut buf = [0u8; 200];
        for _ in 0..30_000 {
            let use_proc = rng.below(8) == 0;
            let target: &dyn FileSystem = if use_proc { &proc } else { fs };
            match rng.below(10) {
                0 | 1 => {
                    let name = if use_proc {
                        DEFAULT_PROC_NODES[rng.below(6)]
                    } else {
                        ALL_NODES[rng.below(12)]
                    };
                    let path = match rng.below(12) {
                        0 => "/".to_string(),
                        1 => format!("/{name}/x"),
                        2 => "/bogus".to_string(),
                        _ => format!("/{name}"),
                    };
                    let res = if rng.below(10) == 0 {
                        target.opendir(&path).await
                    } else {
                        target
                            .open(&path, flag_sets[rng.below(flag_sets.len())])
                            .await
                    };
                    if let Ok(fh) = res {
                        open.push((use_proc, fh));
                    }
                }
                2..=4 if !open.is_empty() => {
                    let (p, fh) = open[rng.below(open.len())];
                    let t: &dyn FileSystem = if p { &proc } else { fs };
                    let len = rng.below(200);
                    let _ = t.read(fh, &mut buf[..len]).await;
                    let _ = t.readdir(fh).await;
                }
                5 | 6 if !open.is_empty() => {
                    let (p, fh) = open[rng.below(open.len())];
                    let t: &dyn FileSystem = if p { &proc } else { fs };
                    let len = rng.below(60);
                    let data: Vec<u8> = match rng.below(3) {
                        0 => (0..len).map(|_| rng.next() as u8).collect(),
                        1 => b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data"[..len.min(40)].to_vec(),
                        _ => (0..len).map(|_| alphabet[rng.below(alphabet.len())]).collect(),
                    };
                    let _ = t.write(fh, &data).await;
                }
                7 if !open.is_empty() => {
                    let (p, fh) = open[rng.below(open.len())];
                    let t: &dyn FileSystem = if p { &proc } else { fs };
                    let v = rng.next();
                    let pos = match rng.below(6) {
                        0 => SeekFrom::Start(v % 5000),
                        1 => SeekFrom::Start(v),
                        2 => SeekFrom::End(v as i64 % 5000),
                        3 => SeekFrom::End(v as i64),
                        4 => SeekFrom::Current(v as i64 % 500),
                        _ => SeekFrom::Current(v as i64),
                    };
                    let _ = t.seek(fh, pos).await;
                    let _ = t.fstat(fh).await;
                    let _ = t.truncate(fh, v).await;
                    let _ = t.sync(fh).await;
                }
                8 | 9 if !open.is_empty() => {
                    let (p, fh) = open.swap_remove(rng.below(open.len()));
                    let t: &dyn FileSystem = if p { &proc } else { fs };
                    if rng.below(2) == 0 {
                        let _ = t.close(fh).await;
                    } else {
                        t.release(fh);
                    }
                    // Stale handles are harmless.
                    let _ = t.read(fh, &mut buf).await;
                    t.release(fh);
                }
                _ => {
                    let _ = target
                        .stat(["/", "/null", "/uptime", "/x/y"][rng.below(4)])
                        .await;
                }
            }
        }
        for (p, fh) in open {
            if p {
                proc.release(fh);
            } else {
                fs.release(fh);
            }
        }
        d.assert_idle();
        assert_eq!(proc.open_handles(), 0);
        // And the device still works.
        let wav = read_all(fs, "/mic.wav", 512).await.unwrap();
        assert_eq!(wav.len() as u64 % 2, 0);
        d.mock.clear_playbacks();
        write_node(fs, "/speaker", &[&pcm16(&[1, 2])])
            .await
            .unwrap();
        assert_eq!(d.mock.playbacks(), [played(16_000, &[1, 2])]);
    });
}
