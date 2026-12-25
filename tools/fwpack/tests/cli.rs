//! The command line, end to end, on synthetic application images.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use fwupdate::image::{CHIP_ESP32, CHIP_ESP32S3};
use fwupdate::manifest::{Chooser, choose};
use fwupdate::sim::{test_image, test_image_versioned};
use fwupdate::{BoardId, Header, Holds, Identity, Origin, Version};

fn fwpack(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fwpack"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = fwpack(dir, args);
    assert!(
        out.status.success(),
        "fwpack {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn fails(dir: &Path, args: &[&str]) -> String {
    let out = fwpack(dir, args);
    assert_eq!(out.status.code(), Some(1), "fwpack {args:?} should fail");
    String::from_utf8(out.stderr).unwrap()
}

/// A fresh directory of this process (another run of the tests may be using the same target
/// directory at the same time); removed when the test passes, kept when it fails.
struct Workdir(PathBuf);

impl std::ops::Deref for Workdir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Workdir {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn workdir(name: &str) -> Workdir {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Workdir(dir)
}

#[test]
fn pack_verify_manifest() {
    let dir = workdir("pack_verify_manifest");
    let image = test_image(CHIP_ESP32, 1, 50_000);
    std::fs::write(dir.join("app.bin"), &image).unwrap();
    // espflash pads some images: trailing 0xFF is not part of the image
    let mut padded = test_image(CHIP_ESP32, 2, 60_000);
    let real_len = padded.len();
    padded.extend_from_slice(&[0xFF; 20]);
    std::fs::write(dir.join("app2.bin"), &padded).unwrap();

    let out = ok(
        &dir,
        &[
            "pack",
            "--image",
            "app.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.4.0",
            "--boards",
            "core2-v11 core2-v13",
        ],
    );
    assert!(
        out.contains("core2-v13-1.4.0.gbfw: core2-v13 1.4.0"),
        "{out}"
    );
    ok(
        &dir,
        &[
            "pack",
            "--image",
            "app2.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.5.0",
            "--min-from",
            "1.4.0",
            "--build",
            "1.5.0+gabc123 nightly",
            "--boards",
            "core2-v11 core2-v13",
            "-o",
            "next.gbfw",
        ],
    );

    // the file is what the station's parser expects
    let pkg = std::fs::read(dir.join("core2-v13-1.4.0.gbfw")).unwrap();
    let header = Header::parse(&pkg).unwrap();
    assert_eq!(header.version, Version::new(1, 4, 0));
    assert_eq!(header.image.as_str(), "core2-v13");
    assert_eq!(header.image_len as usize, image.len());
    let start = header.data_offset() as usize;
    assert_eq!(&pkg[start..], &image[..]);
    let holds = |id: &str| Holds::of(&pkg[128..start], &BoardId::new(id).unwrap());
    assert_eq!(
        (holds("core2-v11"), holds("core2-v10")),
        (Holds::Yes, Holds::No)
    );
    assert_eq!(header.build_str(), "1.4.0");
    let next = std::fs::read(dir.join("next.gbfw")).unwrap();
    let h2 = Header::parse(&next).unwrap();
    assert_eq!(h2.image_len as usize, real_len, "padding trimmed");
    assert_eq!(h2.min_from, Version::new(1, 4, 0));
    assert_eq!(h2.build_str(), "1.5.0+gabc123 nightly");

    let out = ok(&dir, &["verify", "next.gbfw"]);
    for line in [
        "for: core2-v13",
        "boards: core2-v11 core2-v13",
        "version: 1.5.0",
        "min_from: 1.4.0",
        "build: 1.5.0+gabc123 nightly",
        "ESP32, 3 segments",
        "OK",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    ok(
        &dir,
        &[
            "verify",
            "next.gbfw",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
        ],
    );
    let err = fails(&dir, &["verify", "next.gbfw", "--for", "epaper-1in54-v2"]);
    assert!(err.contains("not epaper-1in54-v2"), "{err}");
    let err = fails(&dir, &["verify", "next.gbfw", "--chip", "esp32s3"]);
    assert!(err.contains("the image is for ESP32"), "{err}");

    // the manifest
    let out = ok(
        &dir,
        &[
            "manifest",
            "-o",
            "manifest.json",
            "--rollout",
            "1.5.0=25",
            "--notes",
            "1.5.0=fixes \"quotes\"",
            "core2-v13-1.4.0.gbfw",
            "next.gbfw",
        ],
    );
    assert!(out.contains("2 release(s), newest 1.5.0"), "{out}");
    let json = std::fs::read(dir.join("manifest.json")).unwrap();
    let text = String::from_utf8(json.clone()).unwrap();
    assert!(text.contains("\"rollout\": 25") && text.contains("fixes \\\"quotes\\\""));
    let pick = |running: Version, origin| {
        let me = Identity {
            board: BoardId::new("core2-v13").unwrap(),
            chip_id: CHIP_ESP32,
            running,
        };
        choose(
            &json,
            &Chooser {
                me: &me,
                origin,
                device_id: b"x",
                skip_sha8: None,
                skip_version: None,
            },
        )
        .unwrap()
    };
    // the owner's check sees the newest that can be installed from where the station is
    let r = pick(Version::new(1, 4, 0), Origin::Owner).unwrap();
    assert_eq!(
        (r.version, r.url.as_str()),
        (Version::new(1, 5, 0), "next.gbfw")
    );
    assert_eq!(r.size as usize, next.len());
    assert_eq!(r.sha256, h2.sha256);
    assert_eq!(r.rollout, 25);
    let r = pick(Version::new(1, 0, 0), Origin::Owner).unwrap();
    assert_eq!(r.version, Version::new(1, 4, 0), "1.5.0 needs 1.4.0 first");

    // absolute URLs
    ok(
        &dir,
        &[
            "manifest",
            "-o",
            "abs.json",
            "--base-url",
            "https://microstation.example/fw/core2-v13/",
            "next.gbfw",
        ],
    );
    let abs = std::fs::read_to_string(dir.join("abs.json")).unwrap();
    assert!(
        abs.contains("\"boards\": [\"core2-v11\", \"core2-v13\"]")
            && abs.contains("\"image\": \"core2-v13\"")
            && !abs.contains("\"board\":"),
        "{abs}"
    );
    assert!(
        abs.contains("\"url\": \"https://microstation.example/fw/core2-v13/next.gbfw\""),
        "{abs}"
    );
}

#[test]
fn refusals() {
    let dir = workdir("refusals");
    let image = test_image(CHIP_ESP32, 1, 30_000);
    std::fs::write(dir.join("app.bin"), &image).unwrap();
    std::fs::write(dir.join("s3.bin"), test_image(CHIP_ESP32S3, 1, 30_000)).unwrap();
    let pack = |extra: &[&str]| {
        let mut args = vec![
            "pack",
            "--image",
            "app.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.0.0",
        ];
        args.extend_from_slice(extra);
        args.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    };
    let run_fail = |args: Vec<String>| {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        fails(&dir, &refs)
    };
    // wrong chip for the board
    let err = fails(
        &dir,
        &[
            "pack",
            "--image",
            "s3.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.0.0",
        ],
    );
    assert!(err.contains("image for ESP32-S3"), "{err}");
    ok(
        &dir,
        &[
            "pack",
            "--image",
            "s3.bin",
            "--for",
            "epaper-1in54-v2",
            "--chip",
            "esp32s3",
            "--version",
            "1.0.0",
        ],
    );
    // the chip is the caller's to give (release.sh: the board descriptor's)
    let err = fails(
        &dir,
        &[
            "pack",
            "--image",
            "app.bin",
            "--for",
            "toaster",
            "--version",
            "1.0.0",
        ],
    );
    assert!(err.contains("--chip"), "{err}");
    ok(
        &dir,
        &[
            "pack",
            "--image",
            "app.bin",
            "--for",
            "toaster",
            "--version",
            "1.0.0",
            "--chip",
            "esp32",
        ],
    );
    // bad versions and options
    for (args, what) in [
        (pack(&["--version", "one"]), "not a version"),
        (pack(&["--version", "0.0.0"]), "not a version"),
        (pack(&["--min-from", "2.0.0"]), "--min-from is above"),
        (pack(&["--frobnicate"]), "unknown option"),
        (pack(&["stray"]), "unexpected argument"),
    ] {
        let err = run_fail(args);
        assert!(err.contains(what), "{what}: {err}");
    }
    // damaged image, a merged flash image, garbage
    let mut bad = image.clone();
    bad[1000] ^= 1;
    std::fs::write(dir.join("bad.bin"), &bad).unwrap();
    let err = fails(
        &dir,
        &[
            "pack",
            "--image",
            "bad.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.0.0",
        ],
    );
    assert!(err.contains("checksum"), "{err}");
    ok(
        &dir,
        &[
            "pack",
            "--image",
            "bad.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.0.0",
            "--allow-invalid-image",
            "-o",
            "bad.gbfw",
        ],
    );
    let err = fails(&dir, &["verify", "bad.gbfw"]);
    assert!(
        err.contains("checksum"),
        "the package is well-formed, the image is not: {err}"
    );
    let mut merged = vec![0xFFu8; 0x20000];
    merged[0x1000] = 0xE9;
    merged.extend_from_slice(&image);
    std::fs::write(dir.join("merged.bin"), &merged).unwrap();
    let err = fails(
        &dir,
        &[
            "pack",
            "--image",
            "merged.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.0.0",
        ],
    );
    assert!(err.contains("merged flash image"), "{err}");
    let mut two = image.clone();
    two.extend_from_slice(&image);
    std::fs::write(dir.join("two.bin"), &two).unwrap();
    let err = fails(
        &dir,
        &[
            "pack",
            "--image",
            "two.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.0.0",
        ],
    );
    assert!(err.contains("bytes follow the image"), "{err}");

    // verify: truncated, appended, flipped
    ok(
        &dir,
        &[
            "pack",
            "--image",
            "app.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "1.0.0",
            "-o",
            "good.gbfw",
        ],
    );
    let good = std::fs::read(dir.join("good.gbfw")).unwrap();
    std::fs::write(dir.join("short.gbfw"), &good[..good.len() - 10]).unwrap();
    assert!(fails(&dir, &["verify", "short.gbfw"]).contains("truncated"));
    let mut long = good.clone();
    long.push(0);
    std::fs::write(dir.join("long.gbfw"), &long).unwrap();
    assert!(fails(&dir, &["verify", "long.gbfw"]).contains("after the end"));
    let mut flipped = good.clone();
    flipped[5000] ^= 0x20;
    std::fs::write(dir.join("flipped.gbfw"), &flipped).unwrap();
    assert!(fails(&dir, &["verify", "flipped.gbfw"]).contains("SHA-256"));
    let mut header = good.clone();
    header[33] ^= 1;
    std::fs::write(dir.join("header.gbfw"), &header).unwrap();
    assert!(fails(&dir, &["verify", "header.gbfw"]).contains("header is damaged"));
    std::fs::write(dir.join("text.gbfw"), b"not a package at all, but long enough to hold a header: 0123456789 0123456789 0123456789 0123456789 0123456789 0123456789 0123456789").unwrap();
    assert!(fails(&dir, &["verify", "text.gbfw"]).contains("not a firmware package"));

    // manifest: mixed images, duplicates, unknown versions in options, damaged packages
    ok(
        &dir,
        &[
            "pack",
            "--image",
            "s3.bin",
            "--for",
            "epaper-1in54-v2",
            "--chip",
            "esp32s3",
            "--version",
            "1.0.0",
            "-o",
            "s3.gbfw",
        ],
    );
    let err = fails(&dir, &["manifest", "-o", "m.json", "good.gbfw", "s3.gbfw"]);
    assert!(err.contains("a manifest per board"), "{err}");
    // (as stations before v0.6.0 read it: one board's)
    ok(&dir, &["manifest", "-o", "old.json", "good.gbfw"]);
    let old = std::fs::read_to_string(dir.join("old.json")).unwrap();
    assert!(
        old.contains("\"board\": \"core2-v13\"") && !old.contains("\"image\""),
        "{old}"
    );
    for boards in ["", "Core2", &"board ".repeat(700)] {
        let err = run_fail(pack(&["--boards", boards]));
        assert!(err.contains("ids") || err.contains("not an id"), "{err}");
    }
    let err = fails(
        &dir,
        &["manifest", "-o", "m.json", "good.gbfw", "good.gbfw"],
    );
    assert!(err.contains("listed twice"), "{err}");
    let err = fails(
        &dir,
        &[
            "manifest",
            "-o",
            "m.json",
            "--rollout",
            "9.9.9=10",
            "good.gbfw",
        ],
    );
    assert!(err.contains("not among the packages"), "{err}");
    let err = fails(
        &dir,
        &[
            "manifest",
            "-o",
            "m.json",
            "--rollout",
            "1.0.0=150",
            "good.gbfw",
        ],
    );
    assert!(err.contains("percentage"), "{err}");
    let err = fails(&dir, &["manifest", "-o", "m.json", "flipped.gbfw"]);
    assert!(err.contains("SHA-256"), "{err}");
    let err = fails(&dir, &["manifest", "-o", "m.json", "bad.gbfw"]);
    assert!(
        err.contains("checksum"),
        "an image the bootloader would refuse is not published: {err}"
    );
    assert!(!dir.join("m.json").exists());

    // usage
    assert_eq!(fwpack(&dir, &[]).status.code(), Some(2));
    assert_eq!(fwpack(&dir, &["frobnicate"]).status.code(), Some(2));
    assert!(ok(&dir, &["--help"]).contains("not signed"));
}

#[test]
fn the_version_comes_from_the_image_and_must_agree_with_it() {
    let dir = workdir("version_from_image");
    std::fs::write(
        dir.join("app.bin"),
        test_image_versioned(CHIP_ESP32, 1, 20_000, "2.3.4"),
    )
    .unwrap();
    // no --version: the image's own
    let out = ok(
        &dir,
        &[
            "pack",
            "--image",
            "app.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
        ],
    );
    assert!(out.contains("core2-v13-2.3.4.gbfw"), "{out}");
    ok(
        &dir,
        &[
            "pack",
            "--image",
            "app.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "2.3.4",
        ],
    );
    let err = fails(
        &dir,
        &[
            "pack",
            "--image",
            "app.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "2.3.5",
        ],
    );
    assert!(err.contains("reports version 2.3.4"), "{err}");
    ok(
        &dir,
        &[
            "pack",
            "--image",
            "app.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
            "--version",
            "2.3.5",
            "--force-version",
            "-o",
            "forced.gbfw",
        ],
    );
    let err = fails(&dir, &["verify", "forced.gbfw"]);
    assert!(err.contains("a station refuses it"), "{err}");
    ok(&dir, &["verify", "core2-v13-2.3.4.gbfw"]);
    // an image without a descriptor needs the option
    std::fs::write(dir.join("plain.bin"), test_image(CHIP_ESP32, 1, 20_000)).unwrap();
    let err = fails(
        &dir,
        &[
            "pack",
            "--image",
            "plain.bin",
            "--for",
            "core2-v13",
            "--chip",
            "esp32",
        ],
    );
    assert!(err.contains("--version is required"), "{err}");
}

#[test]
fn a_manifest_that_would_not_fit_the_stations_buffer_is_refused() {
    let dir = workdir("big_manifest");
    let mut args: Vec<String> = [
        "manifest",
        "-o",
        "m.json",
        "--base-url",
        "https://microstation.example/a/rather/long/path/to/the/firmware/files",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for n in 0..20u16 {
        std::fs::write(dir.join("app.bin"), test_image(CHIP_ESP32, n as u64, 3000)).unwrap();
        let version = format!("1.0.{n}");
        let name = format!("p{n}.gbfw");
        ok(
            &dir,
            &[
                "pack",
                "--image",
                "app.bin",
                "--for",
                "core2-v13",
                "--chip",
                "esp32",
                "--version",
                &version,
                "-o",
                &name,
            ],
        );
        args.push(name);
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let err = fails(&dir, &refs);
    assert!(err.contains("list fewer releases"), "{err}");
    // twelve fit
    let refs: Vec<&str> = args[..5 + 12].iter().map(String::as_str).collect();
    ok(&dir, &refs);
    assert!(std::fs::metadata(dir.join("m.json")).unwrap().len() < 4096);
}
