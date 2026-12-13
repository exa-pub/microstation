//! Picture avatars: the decoders against reference decoders and against damaged input, the
//! scaler, and the whole path — download, decode, show, cache — against the emulator.

#[cfg(feature = "jpeg")]
mod common;

use convo::avatar::{decode, ImageError, ImageOpts, ImageSink, PngDecoder, RowSink, Scaler};

const OPTS: ImageOpts = ImageOpts {
    px: 64,
    matte: 0x20_4060,
    max_bytes: 512 * 1024,
    max_dim: 2048,
    jpeg_max_dim: 640,
};

/// A picture with a face: gradients, a disc, two eyes, a little texture.
fn picture(w: u32, h: u32) -> image::RgbaImage {
    image::RgbaImage::from_fn(w, h, |x, y| {
        let (fx, fy) = (x as f32 / w as f32, y as f32 / h as f32);
        let (dx, dy) = (fx - 0.5, fy - 0.5);
        let r2 = dx * dx + dy * dy;
        let eye = |cx: f32| (fx - cx).powi(2) + (fy - 0.42).powi(2) < 0.004;
        if eye(0.36) || eye(0.64) {
            image::Rgba([20, 20, 30, 255])
        } else if r2 < 0.16 {
            let stripe = (((fx * 40.0).sin() * (fy * 31.0).cos()) * 18.0) as i32;
            image::Rgba([
                (235 + stripe).clamp(0, 255) as u8,
                (170.0 + fy * 60.0) as u8,
                (90.0 + fx * 50.0) as u8,
                255,
            ])
        } else {
            // Outside the disc: half transparent towards the corners.
            let alpha = (255.0 - (r2 - 0.16) * 900.0).clamp(0.0, 255.0) as u8;
            image::Rgba([(fx * 200.0) as u8, (200.0 - fy * 150.0) as u8, 220, alpha])
        }
    })
}

fn png_of(img: &image::DynamicImage) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

fn jpeg_of(img: &image::RgbImage, quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(img)
        .unwrap();
    out
}

#[derive(Default)]
struct Rows {
    size: (u32, u32),
    rgb: Vec<u8>,
}

impl RowSink for Rows {
    fn size(&mut self, width: u32, height: u32) -> bool {
        self.size = (width, height);
        true
    }

    fn row(&mut self, y: u32, rgb: &[u8]) {
        assert_eq!(
            y as usize * self.size.0 as usize * 3,
            self.rgb.len(),
            "rows come in order"
        );
        self.rgb.extend_from_slice(rgb);
    }
}

fn blend(c: u8, m: u8, a: u8) -> u8 {
    ((u32::from(c) * u32::from(a) + u32::from(m) * u32::from(255 - a) + 127) / 255) as u8
}

/// What the picture looks like over a matte, as plain RGB.
fn over_matte(img: &image::DynamicImage, matte: [u8; 3]) -> Vec<u8> {
    let rgba = img.to_rgba8();
    rgba.pixels()
        .flat_map(|p| {
            [
                blend(p[0], matte[0], p[3]),
                blend(p[1], matte[1], p[3]),
                blend(p[2], matte[2], p[3]),
            ]
        })
        .collect()
}

#[test]
fn png_of_every_colour_type_and_depth_matches_the_reference_decoder() {
    let source = image::DynamicImage::ImageRgba8(picture(97, 61));
    let matte = [0x20, 0x40, 0x60];
    let variants: Vec<(&str, image::DynamicImage)> = vec![
        ("rgba8", source.clone()),
        ("rgb8", image::DynamicImage::ImageRgb8(source.to_rgb8())),
        ("grey8", image::DynamicImage::ImageLuma8(source.to_luma8())),
        (
            "grey-alpha8",
            image::DynamicImage::ImageLumaA8(source.to_luma_alpha8()),
        ),
        ("rgb16", image::DynamicImage::ImageRgb16(source.to_rgb16())),
        (
            "rgba16",
            image::DynamicImage::ImageRgba16(source.to_rgba16()),
        ),
        (
            "grey16",
            image::DynamicImage::ImageLuma16(source.to_luma16()),
        ),
        (
            "grey-alpha16",
            image::DynamicImage::ImageLumaA16(source.to_luma_alpha16()),
        ),
    ];
    for (name, img) in &variants {
        let file = png_of(img);
        // The reference: the `image` crate's decode of the same file, reduced to 8 bits.
        let reference = over_matte(&image::load_from_memory(&file).unwrap(), matte);
        for piece in [1usize, 7, 333, 100_000] {
            let mut decoder = PngDecoder::new(4096, matte);
            let mut rows = Rows::default();
            for chunk in file.chunks(piece) {
                decoder
                    .feed(chunk, &mut rows)
                    .unwrap_or_else(|e| panic!("{name}, pieces of {piece}: {e}"));
            }
            assert!(decoder.is_complete(), "{name}");
            assert_eq!(rows.size, (97, 61));
            let worst = rows
                .rgb
                .iter()
                .zip(&reference)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            // 16-bit samples are cut to their high byte here and rounded by the reference.
            assert!(worst <= 1, "{name}, pieces of {piece}: off by {worst}");
        }
    }
    // Palette pictures, with and without transparency, at every bit depth.
    for (depth, colours) in [
        (png::BitDepth::One, 2usize),
        (png::BitDepth::Two, 4),
        (png::BitDepth::Four, 16),
        (png::BitDepth::Eight, 200),
    ] {
        let (w, h) = (53u32, 29u32);
        let palette: Vec<u8> = (0..colours)
            .flat_map(|i| {
                [
                    (i * 37 % 256) as u8,
                    (i * 91 % 256) as u8,
                    (255 - i * 13 % 256) as u8,
                ]
            })
            .collect();
        let trns: Vec<u8> = (0..colours / 2)
            .map(|i| (i * 255 / (colours / 2).max(1)) as u8)
            .collect();
        let indices: Vec<u8> = (0..w * h)
            .map(|i| ((i * 7 + i / w * 3) as usize % colours) as u8)
            .collect();
        let bits = depth as usize;
        let mut packed = Vec::new();
        for row in indices.chunks(w as usize) {
            let mut line = vec![0u8; (w as usize * bits).div_ceil(8)];
            for (x, index) in row.iter().enumerate() {
                line[x * bits / 8] |= index << (8 - bits - (x * bits % 8));
            }
            packed.extend(line);
        }
        let mut file = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut file, w, h);
            enc.set_color(png::ColorType::Indexed);
            enc.set_depth(depth);
            enc.set_palette(palette.clone());
            enc.set_trns(trns.clone());
            enc.set_filter(png::FilterType::Paeth);
            enc.write_header()
                .unwrap()
                .write_image_data(&packed)
                .unwrap();
        }
        let mut decoder = PngDecoder::new(4096, matte);
        let mut rows = Rows::default();
        for chunk in file.chunks(11) {
            decoder.feed(chunk, &mut rows).unwrap();
        }
        assert!(decoder.is_complete());
        let expected: Vec<u8> = indices
            .iter()
            .flat_map(|&i| {
                let at = usize::from(i) * 3;
                let alpha = trns.get(usize::from(i)).copied().unwrap_or(255);
                [
                    blend(palette[at], matte[0], alpha),
                    blend(palette[at + 1], matte[1], alpha),
                    blend(palette[at + 2], matte[2], alpha),
                ]
            })
            .collect();
        assert_eq!(rows.rgb, expected, "{colours} colours");
    }
    // Every filter type, low-depth grey.
    for filter in [
        png::FilterType::NoFilter,
        png::FilterType::Sub,
        png::FilterType::Up,
        png::FilterType::Avg,
        png::FilterType::Paeth,
    ] {
        let grey: Vec<u8> = (0..64u32 * 64)
            .map(|i| ((i % 64) * 3 + (i / 64) * 5) as u8)
            .collect();
        let mut file = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut file, 64, 64);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_filter(filter);
            enc.set_adaptive_filter(png::AdaptiveFilterType::NonAdaptive);
            enc.write_header().unwrap().write_image_data(&grey).unwrap();
        }
        let mut rows = Rows::default();
        let mut decoder = PngDecoder::new(4096, matte);
        decoder.feed(&file, &mut rows).unwrap();
        assert_eq!(
            rows.rgb,
            grey.iter().flat_map(|g| [*g; 3]).collect::<Vec<u8>>(),
            "{filter:?}"
        );
    }
}

/// A real avatar against the reference decoder, for a live check: set `CONVO_REAL_AVATAR` to a
/// file fetched from production (`grokctl probe avatar N --save FILE`; the picture is account
/// data and stays out of the repository). Without the variable the test does nothing.
/// Production pictures (2026-12) are 256x256 RGBA PNGs of about 110 kB.
#[test]
fn a_real_avatar_file_decodes_like_the_reference() {
    let Some(path) = std::env::var_os("CONVO_REAL_AVATAR") else {
        return;
    };
    let file = std::fs::read(path).expect("the avatar file");
    let reference = image::load_from_memory(&file).expect("the reference decoder reads it");
    let (w, h) = (reference.width() as usize, reference.height() as usize);
    let small = decode(&file, OPTS).expect("our decoder reads it");
    assert_eq!(small.size, 64);
    if w == h && w % 64 == 0 {
        // Every output pixel is the average of its block.
        let (n, flat) = (w / 64, over_matte(&reference, [0x20, 0x40, 0x60]));
        let mut worst = 0u32;
        for oy in 0..64 {
            for ox in 0..64 {
                let mut sum = [0u32; 3];
                for y in oy * n..oy * n + n {
                    for x in ox * n..ox * n + n {
                        for (c, total) in sum.iter_mut().enumerate() {
                            *total += u32::from(flat[(y * w + x) * 3 + c]);
                        }
                    }
                }
                let area = (n * n) as u32;
                let expected = convo::avatar::scale::rgb565(
                    (sum[0] + area / 2) / area,
                    (sum[1] + area / 2) / area,
                    (sum[2] + area / 2) / area,
                );
                let got = small.pixels[oy * 64 + ox];
                // Per channel, in RGB565 steps.
                let diff = |shift: u32, mask: u16| {
                    u32::from(((got >> shift) & mask).abs_diff((expected >> shift) & mask))
                };
                worst = worst
                    .max(diff(11, 0x1f))
                    .max(diff(5, 0x3f))
                    .max(diff(0, 0x1f));
            }
        }
        assert!(worst <= 1, "largest channel difference: {worst} steps");
    }
    eprintln!("real avatar: {w}x{h}, {} bytes, decoded", file.len());
}

#[test]
fn pictures_are_cropped_averaged_and_bounded() {
    // A 256x256 PNG, as the app's avatar editor uploads: every output pixel is the average
    // of its 4x4 block.
    let source = picture(256, 256);
    let file = png_of(&image::DynamicImage::ImageRgba8(source.clone()));
    let small = decode(&file, OPTS).unwrap();
    assert_eq!((small.size, small.pixels.len()), (64, 4096));
    let flat = over_matte(&image::DynamicImage::ImageRgba8(source), [0x20, 0x40, 0x60]);
    for (ox, oy) in [(0usize, 0usize), (31, 31), (17, 40), (63, 63), (26, 27)] {
        let mut sum = [0u32; 3];
        for y in oy * 4..oy * 4 + 4 {
            for x in ox * 4..ox * 4 + 4 {
                for (c, total) in sum.iter_mut().enumerate() {
                    *total += u32::from(flat[(y * 256 + x) * 3 + c]);
                }
            }
        }
        let expected =
            convo::avatar::scale::rgb565((sum[0] + 8) / 16, (sum[1] + 8) / 16, (sum[2] + 8) / 16);
        assert_eq!(small.pixels[oy * 64 + ox], expected, "pixel {ox},{oy}");
    }
    // Wider than tall: the centred square is taken. Left third red, the rest blue.
    let wide = image::RgbImage::from_fn(300, 100, |x, _| {
        if x < 100 {
            image::Rgb([255, 0, 0])
        } else {
            image::Rgb([0, 0, 255])
        }
    });
    let cropped = decode(
        &png_of(&image::DynamicImage::ImageRgb8(wide)),
        ImageOpts { px: 50, ..OPTS },
    )
    .unwrap();
    assert_eq!(cropped.size, 50);
    assert!(
        cropped.pixels.iter().all(|p| *p == 0x001f),
        "columns 100..200 are blue"
    );
    // Smaller than the target: kept as it is (the UI scales up).
    let tiny = image::RgbImage::from_fn(20, 30, |x, y| image::Rgb([x as u8 * 12, y as u8 * 8, 77]));
    let kept = decode(&png_of(&image::DynamicImage::ImageRgb8(tiny.clone())), OPTS).unwrap();
    assert_eq!(kept.size, 20);
    let p = tiny.get_pixel(7, 5 + 9);
    assert_eq!(
        kept.pixels[9 * 20 + 7],
        convo::avatar::scale::rgb565(p[0].into(), p[1].into(), p[2].into())
    );
    // A non-integer ratio still covers every output pixel.
    let odd = decode(
        &png_of(&image::DynamicImage::ImageRgba8(picture(201, 157))),
        ImageOpts { px: 48, ..OPTS },
    )
    .unwrap();
    assert_eq!((odd.size, odd.pixels.len()), (48, 48 * 48));
    // The scaler by itself reports missing rows.
    let mut scaler = Scaler::new(8);
    assert!(scaler.size(16, 16));
    scaler.row(0, &[0; 48]);
    assert!(scaler.finish().is_none());

    // Limits.
    let big = png_of(&image::DynamicImage::ImageRgb8(image::RgbImage::new(
        700, 10,
    )));
    assert_eq!(
        decode(
            &big,
            ImageOpts {
                max_dim: 512,
                ..OPTS
            }
        ),
        Err(ImageError::TooLarge)
    );
    assert_eq!(
        decode(
            &file,
            ImageOpts {
                max_bytes: 1000,
                ..OPTS
            }
        ),
        Err(ImageError::TooLarge)
    );
    assert_eq!(
        decode(b"GIF89a, not supported here at all", OPTS),
        Err(ImageError::Format)
    );
    assert_eq!(decode(b"tiny", OPTS), Err(ImageError::Format));
    assert_eq!(
        decode(&file[..file.len() / 2], OPTS),
        Err(ImageError::Corrupt)
    );
    // An interlaced file is recognised and refused (byte 28 of the header says so).
    let mut interlaced = file.clone();
    interlaced[28] = 1;
    assert_eq!(decode(&interlaced, OPTS), Err(ImageError::Unsupported));
}

#[cfg(feature = "jpeg")]
#[test]
fn jpeg_pictures() {
    let source = image::DynamicImage::ImageRgba8(picture(256, 256)).to_rgb8();
    let file = jpeg_of(&source, 90);
    let small = decode(&file, OPTS).unwrap();
    assert_eq!((small.size, small.pixels.len()), (64, 4096));
    // Close to the same picture taken through PNG (JPEG is lossy; RGB565 is coarse).
    let exact = decode(
        &png_of(&image::DynamicImage::ImageRgb8(source.clone())),
        OPTS,
    )
    .unwrap();
    let mut worst = 0u16;
    for (a, b) in small.pixels.iter().zip(&exact.pixels) {
        let d = |shift: u16, mask: u16| ((a >> shift) & mask).abs_diff((b >> shift) & mask);
        worst = worst.max(d(11, 31)).max(d(5, 63) / 2).max(d(0, 31));
    }
    assert!(worst <= 3, "worst channel difference {worst} of 31");
    // Grey JPEGs come out as grey RGB.
    let mut grey = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut grey, 85)
        .encode_image(&image::DynamicImage::ImageRgb8(source.clone()).to_luma8())
        .unwrap();
    let grey = decode(&grey, OPTS).unwrap();
    assert!(
        grey.pixels.iter().all(|p| (p >> 11).abs_diff(p & 31) <= 1),
        "no colour cast"
    );
    // Too many pixels for a decoder that needs them all at once.
    let large = jpeg_of(&image::RgbImage::new(800, 600), 50);
    assert_eq!(decode(&large, OPTS), Err(ImageError::TooLarge));
    // Cut inside the headers: no picture. (Cut inside the image data, the decoder returns
    // what it has; a half-grey avatar is the worst case.)
    assert_eq!(decode(&file[..150], OPTS), Err(ImageError::Corrupt));
    assert!(decode(&file[..file.len() / 3], OPTS).is_ok_and(|p| p.size == 64));
}

/// What ships (without the `jpeg` feature): JPEG is neither asked for nor decoded.
#[cfg(not(feature = "jpeg"))]
#[test]
fn jpeg_is_refused_without_the_decoder() {
    assert!(!convo::avatar::ACCEPT.contains("jpeg"));
    let file = jpeg_of(
        &image::DynamicImage::ImageRgba8(picture(64, 64)).to_rgb8(),
        90,
    );
    assert_eq!(decode(&file, OPTS), Err(ImageError::Format));
    let mut sink = ImageSink::new(OPTS);
    assert_eq!(
        sink.push(&file).and_then(|()| sink.finish()),
        Err(ImageError::Format)
    );
}

/// Damaged files must end in an error (or a picture), never in a panic or a hang.
#[test]
fn damaged_pictures_are_survived() {
    let png = png_of(&image::DynamicImage::ImageRgba8(picture(64, 48)));
    let jpeg = jpeg_of(
        &image::DynamicImage::ImageRgba8(picture(64, 48)).to_rgb8(),
        80,
    );
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let (mut ok, mut failed) = (0, 0);
    for round in 0..6000 {
        let mut file = if round % 2 == 0 {
            png.clone()
        } else {
            jpeg.clone()
        };
        match round % 5 {
            0 => file.truncate(next() as usize % file.len()),
            1 => {
                for _ in 0..1 + next() % 4 {
                    let at = next() as usize % file.len();
                    file[at] = next() as u8;
                }
            }
            2 => {
                // The header region is where the structure lives.
                let at = next() as usize % file.len().min(120);
                file[at] ^= 1 << (next() % 8);
            }
            3 => {
                let at = next() as usize % file.len();
                let n = (next() as usize % 40).min(file.len() - at);
                file.drain(at..at + n);
            }
            _ => {
                let at = next() as usize % file.len();
                file.insert(at, next() as u8);
            }
        }
        let mut sink = ImageSink::new(ImageOpts {
            max_dim: 512,
            jpeg_max_dim: 512,
            ..OPTS
        });
        let piece = 1 + next() as usize % 700;
        let mut result = Ok(());
        for chunk in file.chunks(piece) {
            result = sink.push(chunk);
            if result.is_err() {
                break;
            }
        }
        match result.and_then(|()| sink.finish()) {
            Ok(picture) => {
                assert_eq!(
                    picture.pixels.len(),
                    usize::from(picture.size) * usize::from(picture.size)
                );
                ok += 1;
            }
            Err(_) => failed += 1,
        }
    }
    assert!(ok > 300 && failed > 2000, "{ok} decoded, {failed} refused");
}

/// The whole path, against the emulator (a JPEG among the pictures).
#[cfg(feature = "jpeg")]
mod fetched {
    use super::common::*;
    use super::*;
    use convo::{Config, Output};
    use serde_json::json;
    use uimodel::{Avatar, Listing, Model, Route};

    fn is_picture(out: &Output, bot: u32) -> bool {
        matches!(out, Output::Ui(Model::BotAvatar { bot: b, avatar: Avatar::Image(_) }) if *b == bot)
    }

    fn roster(api: &str, version: &str) -> serde_json::Value {
        json!({
            "reset": true, "main_agent_id": "bot_main",
            "agents": [
                {"agent_id": "bot_main", "name": "Grok", "title": "Main", "role": "main", "avatar_shape": "blob", "avatar_color": "violet",
                 "last_activity_at_ms": 50},
                {"agent_id": "bot_murka", "name": "Мурка", "title": "Cat facts", "avatar_shape": "cloud", "avatar_color": "cyan",
                 "avatar_url": format!("{api}/blobs/murka.png"), "avatar_version": version,
                 "last_message_preview": "Мяу. Cats sleep 12–16 hours a day.", "last_activity_at_ms": 40},
                {"agent_id": "bot_photo", "name": "Фотограф", "title": "JPEG avatar", "avatar_shape": "hex", "avatar_color": "blue",
                 "avatar_url": format!("{api}/blobs/photo.jpg?sig=changes-every-time"), "last_message_preview": "Снято.", "last_activity_at_ms": 30},
                {"agent_id": "bot_broken", "name": "Broken", "title": "Not a picture", "avatar_shape": "gem", "avatar_color": "lemon",
                 "avatar_url": format!("{api}/blobs/broken.png"), "last_activity_at_ms": 20},
                {"agent_id": "bot_huge", "name": "Huge", "title": "Too large", "avatar_shape": "star", "avatar_color": "red",
                 "avatar_url": format!("{api}/blobs/huge.png"), "last_activity_at_ms": 10},
            ],
        })
    }

    #[test]
    fn picture_avatars_are_fetched_decoded_shown_and_cached() {
        let server = Server::start(json!({}));
        let api = server.fake.urls().api;
        let files = |murka: Vec<u8>| {
            let mut st = server.fake.inner.st();
            st.chats.blobs.insert("murka.png".into(), murka);
            st.chats.blobs.insert(
                "photo.jpg".into(),
                jpeg_of(
                    &image::DynamicImage::ImageRgba8(picture(320, 240)).to_rgb8(),
                    88,
                ),
            );
            st.chats.blobs.insert(
                "broken.png".into(),
                b"<html>404 not a picture</html>".to_vec(),
            );
            st.chats
                .blobs
                .insert("huge.png".into(), vec![0x55; 400_000]);
        };
        server.seed(roster(&api, "3"));
        files(png_of(&image::DynamicImage::ImageRgba8(picture(256, 256))));
        // Pictures arrive slowly: the list must not wait for them.
        server
            .fake
            .add_fault_json(json!({"target": "/blobs/", "delay_ms": 400, "action": "pass"}))
            .unwrap();
        let config = || Config {
            separator_gap: None,
            ..Config::default()
        };
        let fetched = |name: &str| server.fake.log_of(name).len();

        let cache = std::cell::RefCell::new(std::collections::HashMap::new());
        scenario(&server, CORE2_V13, config(), async |c| {
            let st = c.st;
            st.go(Route::Bots);
            st.wait_for("the bots list", |o| {
                matches!(o, Output::Ui(Model::Bots(Listing::Items(_))))
            })
            .await;
            // The list is there with generated characters; no picture yet.
            assert_eq!(
                st.count(|o| matches!(
                    o,
                    Output::Ui(Model::BotAvatar {
                        avatar: Avatar::Generated { .. },
                        ..
                    })
                )),
                5
            );
            assert!(!st.saw(|o| matches!(
                o,
                Output::Ui(Model::BotAvatar {
                    avatar: Avatar::Image(_),
                    ..
                })
            )));
            let bots = st.bots();
            let handle = |name: &str| bots.iter().find(|b| b.name == name).unwrap().id;
            st.wait_for("the PNG picture", |o| is_picture(o, handle("Мурка")))
                .await;
            st.wait_for("the JPEG picture", |o| is_picture(o, handle("Фотограф")))
                .await;
            // The other two were tried and stay characters.
            st.wait("all four tried", |_| {
                fetched("broken.png") == 1 && fetched("huge.png") == 1
            })
            .await;
            st.settle(600).await;
            let pictures: Vec<(u32, u16, usize)> = st
                .seen
                .borrow()
                .iter()
                .filter_map(|o| match o {
                    Output::Ui(Model::BotAvatar {
                        bot,
                        avatar: Avatar::Image(image),
                    }) => Some((*bot, image.size, image.pixels.len())),
                    _ => None,
                })
                .collect();
            assert_eq!(
                pictures,
                [(handle("Мурка"), 64, 4096), (handle("Фотограф"), 64, 4096)]
            );
            st.snapshot("bots_pictures");
            // Opening the bot shows the picture in the chat header too.
            st.press(zone::row(1));
            st.wait_for("the chat", |o| {
                matches!(o, Output::Ui(Model::Chat(uimodel::ChatUpdate::Open { .. })))
            })
            .await;
            st.settle(100).await;
            st.snapshot("chat_picture_header");
            assert_eq!((fetched("murka.png"), fetched("photo.jpg")), (1, 1));
            assert_eq!(
                c.rig.blobs.puts.get(),
                2,
                "decoded pictures go into the cache"
            );
            // A failed picture is not asked for again with every refresh.
            st.press(zone::BACK);
            st.key(uimodel::Key::B);
            st.settle(700).await;
            assert_eq!((fetched("broken.png"), fetched("huge.png")), (1, 1));
            *cache.borrow_mut() = c.rig.blobs.blobs.borrow().clone();
        });
        // One blob is a 64x64 RGB565 picture: 8 kB.
        assert!(
            cache
                .borrow()
                .values()
                .all(|blob| blob.len() == 6 + 64 * 64 * 2),
            "{:?}",
            cache.borrow().keys()
        );

        // After a restart the pictures come from the cache: nothing is downloaded.
        let rig = Rig::new(&server, convo::BoardCaps::HALF_DUPLEX);
        *rig.blobs.blobs.borrow_mut() = cache.borrow().clone();
        scenario_on(&server, rig, CORE2_V13, config(), async |c| {
            let st = c.st;
            st.go(Route::Bots);
            st.wait("both pictures from the cache", |s| {
                s.count(|o| {
                    matches!(
                        o,
                        Output::Ui(Model::BotAvatar {
                            avatar: Avatar::Image(_),
                            ..
                        })
                    )
                }) == 2
            })
            .await;
            st.settle(700).await;
            assert_eq!(
                (fetched("murka.png"), fetched("photo.jpg")),
                (1, 1),
                "no download"
            );
            assert_eq!(c.rig.blobs.hits.get(), 2);
            st.snapshot("bots_pictures");

            // The bot gets a new picture: its version changes, the cache entry no longer fits.
            c.server.seed(roster(&api, "4"));
            files(png_of(&image::DynamicImage::ImageRgb8(
                image::RgbImage::from_pixel(256, 256, image::Rgb([0, 200, 120])),
            )));
            st.forget();
            st.key(uimodel::Key::B);
            st.wait_for("the new picture", |o| matches!(o, Output::Ui(Model::BotAvatar { avatar: Avatar::Image(image), .. }) if image.pixels[2000] == convo::avatar::scale::rgb565(0, 200, 120))).await;
            assert_eq!(fetched("murka.png"), 2);
            // The JPEG's URL carries a signature that changes; its cache entry is still good.
            assert_eq!(fetched("photo.jpg"), 1);
        });
        server.assert_clean();
    }
}
