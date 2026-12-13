//! The release path end to end, on synthetic images: packages and manifests made by `fwpack`
//! as firmware/release.sh makes them, published as the assets of GitHub Releases, found at the
//! address the firmware asks by default
//! (https://github.com/exa-pub/microstation/releases/latest/download/manifest-<board>.json),
//! and a station on the simulated flash that finds the newest release, downloads and checks
//! it, selects it and boots it on trial, and confirms it. (GitHub's redirects are the station's
//! HTTP client's business: crates/station/src/update/http.rs and its tests.)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use embedded_io_async::{ErrorType, Read};
use fwupdate::image::{CHIP_ESP32, CHIP_ESP32S3};
use fwupdate::sim::{Power, SimFlash, SimStore, block_on, bootloader, test_image_versioned};
use fwupdate::{
    BoardId, BootReport, Config, HttpClient, Identity, Layout, Level, NoPacing, Origin, PageBuf,
    Region, Response, Updater, Version, boot_check,
};

/// The project's releases (firmware/src/platform/update.rs: `UPDATE_BASE`; firmware/release.sh:
/// `RELEASES`).
const REPO: &str = "https://github.com/exa-pub/microstation/releases";

const LAYOUT: Layout = Layout {
    otadata: 0xF000,
    slots: [
        Region {
            offset: 0x20000,
            len: 0x10000,
        },
        Region {
            offset: 0x30000,
            len: 0x10000,
        },
    ],
};

/// GitHub Releases as the station's HTTP client sees them once it has followed the redirects:
/// `latest/download/NAME` is the newest release's asset, `download/TAG/NAME` that release's;
/// ranges are honoured; anything else is a 404.
#[derive(Default)]
struct GitHub {
    /// (tag, assets by name), oldest first.
    releases: Vec<(String, HashMap<String, Vec<u8>>)>,
    /// The URLs asked for.
    requests: Vec<String>,
}

impl GitHub {
    /// A release with the files of `dir` as its assets, as the CI uploads them.
    fn publish(&mut self, tag: &str, dir: &Path) {
        let mut assets = HashMap::new();
        for file in std::fs::read_dir(dir).unwrap() {
            let file = file.unwrap().path();
            let name = file.file_name().unwrap().to_str().unwrap().to_string();
            assets.insert(name, std::fs::read(&file).unwrap());
        }
        self.releases.push((tag.to_string(), assets));
    }

    fn asset(&self, url: &str) -> Option<&Vec<u8>> {
        let rest = url.strip_prefix(REPO)?;
        let (tag, name) = match rest.strip_prefix("/latest/download/") {
            Some(name) => (self.releases.last()?.0.as_str(), name),
            None => rest.strip_prefix("/download/")?.split_once('/')?,
        };
        let (_, assets) = self.releases.iter().find(|r| r.0 == tag)?;
        assets.get(name)
    }
}

type Never = core::convert::Infallible;

struct Body<'a>(&'a [u8]);

impl ErrorType for Body<'_> {
    type Error = Never;
}

impl Read for Body<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Never> {
        let n = buf.len().min(self.0.len()).min(1460);
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        Ok(n)
    }
}

impl HttpClient for GitHub {
    type Error = Never;
    type Body<'a> = Body<'a>;

    async fn get<'a>(&'a mut self, url: &str, from: u64) -> Result<Response<Body<'a>>, Never> {
        self.requests.push(url.to_string());
        Ok(match self.asset(url) {
            Some(file) => {
                let from = (from as usize).min(file.len());
                Response {
                    status: if from > 0 { 206 } else { 200 },
                    offset: from as u64,
                    body: Body(&file[from..]),
                }
            }
            None => Response {
                status: 404,
                offset: 0,
                body: Body(b"Not Found"),
            },
        })
    }
}

fn run(cmd: &mut Command) -> std::process::Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn workdir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The release files of `version` for both boards, as firmware/release.sh writes them: each
/// board's package, and its manifest naming the package by the release's own URL.
fn release(dir: &Path, version: &str) -> PathBuf {
    let out = dir.join(format!("v{version}"));
    std::fs::create_dir_all(&out).unwrap();
    for (chip, board) in [(CHIP_ESP32, "core2-v13"), (CHIP_ESP32S3, "epaper-1in54-v2")] {
        let seed = Version::parse(version).unwrap().0 as u64 ^ chip as u64;
        let app = dir.join(format!("{board}-{version}-app.bin"));
        std::fs::write(&app, test_image_versioned(chip, seed, 20_000, version)).unwrap();
        let pkg = out.join(format!("{board}-{version}.gbfw"));
        let manifest = out.join(format!("manifest-{board}.json"));
        let fwpack = env!("CARGO_BIN_EXE_fwpack");
        run(Command::new(fwpack)
            .args(["pack", "--image", app.to_str().unwrap()])
            .args([
                "--board",
                board,
                "--build",
                version,
                "-o",
                pkg.to_str().unwrap(),
            ]));
        let base = format!("{REPO}/download/v{version}");
        run(Command::new(fwpack)
            .args(["manifest", "--base-url", &base, "-o"])
            .args([manifest.to_str().unwrap(), pkg.to_str().unwrap()]));
    }
    out
}

#[test]
fn a_station_updates_from_the_latest_github_release() {
    let dir = workdir("site");
    let mut github = GitHub::default();
    github.publish("v0.2.0", &release(&dir, "0.2.0"));
    github.publish("v0.3.0", &release(&dir, "0.3.0"));

    // each release: per board a package and a manifest that lists it alone, by its own URL
    let mut names: Vec<_> = github.releases[1].1.keys().cloned().collect();
    names.sort();
    assert_eq!(
        names,
        [
            "core2-v13-0.3.0.gbfw",
            "epaper-1in54-v2-0.3.0.gbfw",
            "manifest-core2-v13.json",
            "manifest-epaper-1in54-v2.json",
        ]
    );
    let paper = github
        .asset(&format!(
            "{REPO}/latest/download/manifest-epaper-1in54-v2.json"
        ))
        .unwrap();
    let paper = String::from_utf8(paper.clone()).unwrap();
    assert!(paper.contains("\"board\": \"epaper-1in54-v2\""), "{paper}");
    assert!(
        paper.contains(&format!(
            "\"url\": \"{REPO}/download/v0.3.0/epaper-1in54-v2-0.3.0.gbfw\""
        )),
        "{paper}"
    );
    assert!(!paper.contains("0.2.0"), "{paper}");

    // a Core2 running 0.1.0, as the firmware is built by default for this board
    let manifest_url = format!("{REPO}/latest/download/manifest-core2-v13.json");
    let package_url = format!("{REPO}/download/v0.3.0/core2-v13-0.3.0.gbfw");
    let power = Power::new();
    let mut flash = SimFlash::with_power(0x40000, power.clone());
    flash.load(
        LAYOUT.slots[0].offset,
        &test_image_versioned(CHIP_ESP32, 1, 20_000, "0.1.0"),
    );
    let store = SimStore::new(power);
    let me = |running| Identity {
        board: BoardId::new("core2-v13").unwrap(),
        chip_id: CHIP_ESP32,
        running,
    };
    let boot = bootloader(&mut flash, &LAYOUT, CHIP_ESP32).expect("boots");
    let report = boot_check(&mut flash, &LAYOUT, boot.slot).unwrap();
    let mut buf = PageBuf::new();
    let staged = block_on(async {
        let mut up = Updater::open(
            &mut flash,
            store.clone(),
            LAYOUT,
            Config::new(me(Version::new(0, 1, 0))),
            boot.slot,
            report,
        )
        .await;
        let offer = up
            .check(
                &mut github,
                &manifest_url,
                Origin::Auto,
                b"device",
                &mut buf,
            )
            .await
            .unwrap()
            .expect("the newest release is offered");
        assert_eq!(offer.release.version, Version::new(0, 3, 0));
        assert_eq!(offer.release.url.as_str(), package_url);
        up.download(
            &mut github,
            &offer.release,
            Origin::Auto,
            &mut buf,
            &mut NoPacing,
        )
        .await
        .unwrap();
        up.apply(Level::Backend, &mut buf, &mut NoPacing)
            .await
            .unwrap()
    });
    assert_eq!(staged, Version::new(0, 3, 0));
    assert_eq!(github.requests, [manifest_url.clone(), package_url]);

    // the next boot: the new image, on trial; it proves healthy and confirms
    let boot = bootloader(&mut flash, &LAYOUT, CHIP_ESP32).expect("boots");
    assert_eq!(boot.slot, LAYOUT.slot_of_address(0x30000).unwrap());
    let report = boot_check(&mut flash, &LAYOUT, boot.slot).unwrap();
    assert!(matches!(report, BootReport::Trial { .. }), "{report:?}");
    block_on(async {
        let mut up = Updater::open(
            &mut flash,
            store.clone(),
            LAYOUT,
            Config::new(me(Version::new(0, 3, 0))),
            boot.slot,
            report,
        )
        .await;
        up.confirm().await.unwrap();
        // and nothing newer is on offer any more
        assert!(
            up.check(
                &mut github,
                &manifest_url,
                Origin::Auto,
                b"device",
                &mut buf
            )
            .await
            .unwrap()
            .is_none()
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The boards by their ids (`BoardCaps.id`, crates/station/src/platform.rs) and the presets
/// that carry them.
const BOARDS: [(&str, &str); 2] = [("core2-v13", "CORE2_V13"), ("epaper-1in54-v2", "EPAPER_1IN54_V2")];

/// The firmware asks where release.sh publishes, under the names release.sh gives: every name
/// of a board is its id.
#[test]
fn the_firmware_and_the_release_script_name_the_same_releases() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
    let firmware = read("firmware/src/platform/update.rs");
    assert!(
        firmware.contains(&format!("\"{REPO}/latest/download\""))
            && firmware.contains(r#""{UPDATE_BASE}/manifest-{}.json", board::CAPS.id"#)
            && firmware.contains("board: board::CAPS.id,"),
        "firmware/src/platform/update.rs: the manifest and the packages by the board's id"
    );
    let script = read("firmware/release.sh");
    assert!(
        script.contains(&format!("RELEASES={REPO}\n"))
            && script.contains("ID=$1 ")
            && script.contains(r#"BASE="$OUT/$ID-$VERSION""#)
            && script.contains(r#"--board "$ID" --build "$VERSION" -o "$BASE.gbfw""#)
            && script.contains(
                r#"--base-url "$RELEASES/download/v$VERSION" -o "$OUT/manifest-$ID.json""#
            ),
        "firmware/release.sh"
    );

    let caps = read("crates/station/src/platform.rs");
    let cargo = read("firmware/Cargo.toml");
    let boards = read("firmware/src/board/mod.rs");
    let build = read("firmware/build.sh");
    let ci = read(".github/workflows/ci.yml");
    for (id, preset) in BOARDS {
        // the preset's id
        let at = caps
            .find(&format!("pub const {preset}: BoardCaps"))
            .unwrap_or_else(|| panic!("BoardCaps::{preset}"));
        assert!(
            caps[at..].contains(&format!("id: \"{id}\",")),
            "BoardCaps::{preset}.id is not {id}"
        );
        // the board module that uses it, behind the board's feature
        let module = id.replace('-', "_");
        let file = ["firmware/src/board/{m}.rs", "firmware/src/board/{m}/mod.rs"]
            .map(|f| f.replace("{m}", &module))
            .into_iter()
            .find(|f| root.join(f).exists())
            .unwrap_or_else(|| panic!("no board module {module}"));
        let src = read(&file);
        assert!(
            src.contains("pub const CAPS: BoardCaps = ") && src.contains(&format!("BoardCaps::{preset}")),
            "{file}: CAPS from BoardCaps::{preset}"
        );
        assert!(
            boards.contains(&format!("#[cfg(feature = \"board-{id}\")]\nmod {module};")),
            "firmware/src/board/mod.rs: {module}"
        );
        assert!(cargo.contains(&format!("\nboard-{id} = [")), "feature board-{id}");
        // the scripts take the id, and the CI builds every board
        assert!(script.contains(&format!("\n    {id}) ")), "release.sh {id}");
        assert!(build.contains(&format!("\n{id})\n")), "build.sh {id}");
        assert!(fwupdate::image::chip_of_board(id).is_some(), "chip of {id}");
        assert!(BoardId::new(id).is_some(), "{id} fits a package header");
    }
    let ids = BOARDS.map(|b| b.0).join(", ");
    assert!(
        ci.contains(&format!("board: [{ids}]")),
        ".github/workflows/ci.yml: the matrix builds {ids}"
    );
}
