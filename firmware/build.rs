use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn main() {
    // ---- when this image was built (the lower bound of every clock source; a fixed value can
    // be given for a reproducible build)
    println!("cargo:rerun-if-env-changed=STATION_BUILD_UNIX");
    let built = env::var("STATION_BUILD_UNIX").unwrap_or_else(|_| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            .to_string()
    });
    println!("cargo:rustc-env=STATION_BUILD_UNIX={built}");

    // ---- build-time configuration (see README.md)
    for (var, default) in [
        // HTTP `Date` time bootstrap: host, port, path
        ("STATION_TIME_HOST", "connectivitycheck.gstatic.com"),
        ("STATION_TIME_PORT", "80"),
        ("STATION_TIME_PATH", "/generate_204"),
        // the backend ("off" = stop at the home screen), the login website, and the
        // client-version header ("" = the protocol crate's default)
        ("STATION_API_BASE", "https://api2.cursor.sh"),
        ("STATION_WEB_BASE", "https://cursor.com"),
        ("STATION_CLIENT_VERSION", ""),
        // base URL of the WiFi password page (empty = the sonic crate's default)
        ("STATION_SONIC_URL", ""),
        // ---- firmware self-update
        // the version of this image (application descriptor, About, the update check): the
        // CI sets the release's or the candidate's (`0.3.1`, `0.3.1-rc.2`; `0.3.1-g1a2b3c4` for
        // a pull request); a local build is a development build of the package version. The
        // emulator tests build several versions from one tree.
        (
            "STATION_FW_VERSION",
            concat!(env!("CARGO_PKG_VERSION"), "-dev"),
        ),
        // where the update manifests are: a releases URL laid out as GitHub's
        // (`<url>/latest/download/manifest-<board>.json`, `<url>/download/rc/…`); "" = the
        // project's GitHub Releases (platform/update.rs), "off" = no update source
        ("STATION_UPDATE_URL", ""),
        // tests: seconds from boot to the first check, seconds a new firmware gets to prove
        // itself ("" = the product's timing), and "1" = panic when started on trial
        ("STATION_UPDATE_FIRST_S", ""),
        ("STATION_UPDATE_HEALTH_S", ""),
        ("STATION_TEST_CRASH_ON_TRIAL", ""),
    ] {
        println!("cargo:rerun-if-env-changed={var}");
        let mut value = env::var(var).unwrap_or_else(|_| default.into());
        if var == "STATION_FW_VERSION" {
            // the tag's `v0.3.1` and `0.3.1` are the same version; About shows it without the v
            if let Some(rest) = value.strip_prefix('v') {
                value = rest.into();
            }
        }
        println!("cargo:rustc-env={var}={value}");
    }

    // ---- trust roots: certs/*.pem (+ STATION_TEST_CA), one NUL-terminated bundle in flash
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("certs");
    println!("cargo:rerun-if-changed={}", dir.display());
    println!("cargo:rerun-if-env-changed=STATION_TEST_CA");
    println!("cargo:rerun-if-env-changed=STATION_RX_RING");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .map(|d| {
            d.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "pem"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let extra = env::var("STATION_TEST_CA").unwrap_or_default();
    if !extra.is_empty() {
        println!("cargo:rerun-if-changed={extra}");
        println!("cargo:warning=trusting the test CA {extra}: not a production image");
        files.push(extra.into());
    }
    let mut bundle = String::new();
    for f in &files {
        let pem = fs::read_to_string(f).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
        assert!(
            pem.contains("BEGIN CERTIFICATE"),
            "{} is not a PEM certificate",
            f.display()
        );
        bundle.push_str(pem.trim());
        bundle.push('\n');
    }
    assert!(!bundle.is_empty(), "no trust roots in {}", dir.display());
    bundle.push('\0');
    fs::write(
        PathBuf::from(env::var("OUT_DIR").unwrap()).join("roots.pem"),
        bundle,
    )
    .unwrap();

    // ---- the board: its descriptor as constants and cfg flags (src/assemble). The board is
    // the one cargo feature `board-<id>`; a shared image is `image-<soc>` and $STATION_IMAGE.
    let ids: Vec<String> = env::vars()
        .filter_map(|(k, _)| k.strip_prefix("CARGO_FEATURE_BOARD_").map(|id| id.to_lowercase().replace('_', "-")))
        .collect();
    let image = env::vars().find_map(|(k, _)| k.strip_prefix("CARGO_FEATURE_IMAGE_").map(str::to_lowercase));
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
    println!("cargo::rustc-check-cfg=cfg(shared)");
    for (name, values) in boarddesc::CFG_VALUES {
        let values: Vec<String> = values.iter().map(|v| format!("{v:?}")).collect();
        println!("cargo::rustc-check-cfg=cfg({name}, values({}))", values.join(", "));
    }
    let (code, cfgs) = match (ids.as_slice(), &image) {
        ([id], None) => one_board(&root, id),
        ([], Some(soc)) => shared_image(&root, soc),
        _ => panic!("select one board feature (board-<id>) or one shared image's (image-<soc>), not {ids:?} {image:?}"),
    };
    fs::write(PathBuf::from(env::var("OUT_DIR").unwrap()).join("board.rs"), code).unwrap();
    // STATION_UI: another UI profile on this board's hardware (check.sh builds every profile)
    println!("cargo:rerun-if-env-changed=STATION_UI");
    let ui = env::var("STATION_UI").ok().filter(|v| !v.is_empty());
    for (name, value) in cfgs {
        let value = match (&ui, name) {
            (Some(ui), "ui_profile") => ui.clone(),
            _ => value,
        };
        println!("cargo::rustc-cfg={name}={value:?}");
    }

    // ---- the linker script: esp-hal's linkall.x, and on the ESP32 the network core's
    // hottest code in IRAM (iram.x, between the memory regions and esp-hal's sections, so
    // that its patterns come before esp-hal's catch-all; STATION_IRAM_HOT=off: without it)
    println!("cargo:rerun-if-env-changed=STATION_IRAM_HOT");
    println!("cargo:rerun-if-changed=iram.x");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    // (iram.x and the script around it are the ESP32's: `esp32.x`, and patterns measured on
    // the ESP32's network core. The S3 links esp-hal's own script until its IRAM placement is
    // measured.)
    let hot = env::var("STATION_IRAM_HOT").as_deref() != Ok("off")
        && env::var("CARGO_FEATURE_CHIP_ESP32").is_ok();
    let script = if hot {
        fs::copy("iram.x", out.join("iram.x")).unwrap();
        fs::write(
            out.join("station.x"),
            "/* esp-hal's linkall.x with iram.x (build.rs) */\n\
             INCLUDE \"memory.x\"\nINCLUDE \"alias.x\"\nINCLUDE \"iram.x\"\n\
             INCLUDE \"esp32.x\"\nINCLUDE \"hal-defaults.x\"\n",
        )
        .unwrap();
        println!("cargo:rustc-link-search={}", out.display());
        "station.x"
    } else {
        "linkall.x"
    };
    // The S3's instruction and data buses map the same flash pages, so esp-hal's esp32s3.x keeps
    // `.text` clear of the pages `.rodata` occupies with an empty NOLOAD section in front of it
    // (`.rotext_dummy`). An output section without input sections gets ld's default flags,
    // writable; it shares the LOAD segment of `.text`, and ld warns that the segment is RWX.
    // Nothing reads those flags: the section holds no bytes, the image espflash makes from the
    // sections has no permissions, and the bootloader maps code through the MMU read-only. Only
    // this warning is turned off, and only for the S3 (the ESP32's script has no such section).
    if env::var("CARGO_FEATURE_SOC_ESP32S3").is_ok() {
        println!("cargo:rustc-link-arg=-Wl,--no-warn-rwx-segments");
    }
    // must be the last linker script
    println!("cargo:rustc-link-arg=-T{script}");
}

/// The generated module and the cfg flags of an image for one board.
fn one_board(root: &Path, id: &str) -> (String, Vec<(&'static str, String)>) {
    let dir = root.join("boards").join(id);
    let toml = dir.join("board.toml");
    println!("cargo:rerun-if-changed={}", toml.display());
    let board = boarddesc::Board::load(&toml).unwrap_or_else(|e| panic!("{e}"));
    // (the S3's chip feature also picks the log's port: `chip-esp32s3-uart` for a UART console)
    let uart_s3 = board.chip.soc == "esp32s3" && board.console.uart.is_some();
    let chip = format!("{}{}", board.chip.soc, if uart_s3 { "-uart" } else { "" });
    assert!(
        env::var(format!("CARGO_FEATURE_CHIP_{}", chip.to_uppercase().replace('-', "_"))).is_ok(),
        "{}: chip.soc {} with its console is not the chip feature board-{id} selects (chip-{chip})",
        toml.display(),
        board.chip.soc
    );
    let mut code = board.firmware().unwrap_or_else(|e| panic!("{}: {e}", toml.display()));
    let quirks = dir.join("quirks.rs");
    println!("cargo:rerun-if-changed={}", quirks.display());
    if quirks.is_file() {
        code.push_str(&format!(
            "\n/// What the descriptor cannot say: boards/{id}/quirks.rs.\n#[path = {:?}]\npub mod quirks;\n",
            quirks.canonicalize().unwrap()
        ));
    }
    (code, board.cfgs().unwrap())
}

/// ... of a shared image: $STATION_IMAGE (`s3-compact`) says which boards it is for.
fn shared_image(root: &Path, soc: &str) -> (String, Vec<(&'static str, String)>) {
    println!("cargo:rerun-if-env-changed=STATION_IMAGE");
    let name = env::var("STATION_IMAGE").unwrap_or_default();
    let image = boarddesc::image::Image::parse(&name).unwrap_or_else(|e| panic!("STATION_IMAGE: {e}"));
    assert_eq!(image.soc, soc, "STATION_IMAGE {name:?} is not for the feature image-{soc}");
    let dir = root.join("boards");
    println!("cargo:rerun-if-changed={}", dir.display());
    let all = boarddesc::all(&dir).unwrap_or_else(|e| panic!("{e}"));
    let boards = image.boards(&all);
    println!("cargo::rustc-cfg=shared");
    println!("cargo:rustc-env=STATION_IMAGE={name}");
    let code = boarddesc::image::firmware(&boards).unwrap_or_else(|e| panic!("{name}: {e}"));
    (code, boarddesc::image::cfgs(&boards).unwrap())
}
