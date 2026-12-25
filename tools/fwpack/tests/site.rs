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
    BoardId, BootReport, Channel, Config, HttpClient, Identity, Layout, Level, NoPacing, Origin,
    PageBuf, Region, Response, Updater, Version, boot_check,
};

/// The project's releases (firmware/src/platform/update.rs and firmware/release.sh: `RELEASES`).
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
/// `latest/download/NAME` is the newest release's asset (never a pre-release's),
/// `download/TAG/NAME` that release's; ranges are honoured; anything else is a 404.
#[derive(Default)]
struct GitHub {
    /// (tag, pre-release, assets by name), oldest first.
    releases: Vec<(String, bool, HashMap<String, Vec<u8>>)>,
    /// The URLs asked for.
    requests: Vec<String>,
}

impl GitHub {
    /// A release with the files of `dir` as its assets, as the CI uploads them.
    fn publish(&mut self, tag: &str, dir: &Path) {
        self.publish_as(tag, false, dir);
    }

    /// A pre-release, or the files of `dir` replacing those of the same name in one (`rc`).
    fn publish_as(&mut self, tag: &str, pre: bool, dir: &Path) {
        if !self.releases.iter().any(|r| r.0 == tag) {
            self.releases.push((tag.to_string(), pre, HashMap::new()));
        }
        let assets = &mut self.releases.iter_mut().find(|r| r.0 == tag).unwrap().2;
        for file in std::fs::read_dir(dir).unwrap() {
            let file = file.unwrap().path();
            let name = file.file_name().unwrap().to_str().unwrap().to_string();
            assets.insert(name, std::fs::read(&file).unwrap());
        }
    }

    fn asset(&self, url: &str) -> Option<&Vec<u8>> {
        let rest = url.strip_prefix(REPO)?;
        let (tag, name) = match rest.strip_prefix("/latest/download/") {
            Some(name) => (self.releases.iter().rfind(|r| !r.1)?.0.as_str(), name),
            None => rest.strip_prefix("/download/")?.split_once('/')?,
        };
        let (_, _, assets) = self.releases.iter().find(|r| r.0 == tag)?;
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
    for (chip, soc, board) in [
        (CHIP_ESP32, "esp32", "core2-v13"),
        (CHIP_ESP32S3, "esp32s3", "epaper-1in54-v2"),
    ] {
        let seed = Version::parse(version).unwrap().0 as u64 ^ chip as u64;
        let app = dir.join(format!("{board}-{version}-app.bin"));
        std::fs::write(&app, test_image_versioned(chip, seed, 20_000, version)).unwrap();
        let pkg = out.join(format!("{board}-{version}.gbfw"));
        let manifest = out.join(format!("manifest-{board}.json"));
        let fwpack = env!("CARGO_BIN_EXE_fwpack");
        run(Command::new(fwpack)
            .args(["pack", "--image", app.to_str().unwrap()])
            .args([
                "--chip",
                soc,
                "--for",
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
    let mut names: Vec<_> = github.releases[1].2.keys().cloned().collect();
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
        image: BoardId::new("core2-v13").unwrap(),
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

/// The boards tested on hardware, by their ids (`BoardCaps.id`): those whose descriptor
/// (`boards/<id>/board.toml`) says `verified = "hardware"`.
fn tested(root: &Path) -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(root.join("boards"))
        .unwrap()
        .filter_map(|e| {
            let id = e.unwrap().file_name().into_string().unwrap();
            let desc =
                std::fs::read_to_string(root.join(format!("boards/{id}/board.toml"))).ok()?;
            desc.lines()
                .any(|l| l.trim() == "verified = \"hardware\"")
                .then_some(id)
        })
        .collect();
    ids.sort();
    ids
}

/// Every board with release files: the installer's list (tools/boarddesc writes it).
fn usable(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join("web/flash/public/js/board-data.js"))
        .unwrap()
        .lines()
        .filter_map(|l| {
            Some(
                l.strip_prefix("  {\"id\":\"")?
                    .split_once('"')?
                    .0
                    .to_string(),
            )
        })
        .collect()
}

/// The firmware asks where release.sh publishes, under the names release.sh gives: every name
/// of a board is its id.
#[test]
fn the_firmware_and_the_release_script_name_the_same_releases() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
    let firmware = read("firmware/src/platform/update.rs");
    assert!(
        firmware.contains(&format!("pub const RELEASES: &str = \"{REPO}\";"))
            && firmware.contains("channel.manifest_url(releases, image(), &mut url)")
            && firmware.contains("board: assemble::caps().id,"),
        "firmware/src/platform/update.rs: the manifest and the packages by the board's id"
    );
    let script = read("firmware/release.sh");
    assert!(
        script.contains(&format!("RELEASES={REPO}\n"))
            && script.contains("ID=$1 ")
            && script.contains(r#"BASE="$OUT/$ID-$VERSION""#)
            && script.contains(r#"--chip "$SOC" --for "$ID" --build "$VERSION" -o "$BASE.gbfw""#)
            && script.contains(r#"SOC=$(sed -n 's/^soc *= *"\(.*\)".*/\1/p' "$DESC")"#)
            && script.contains(
                r#"--base-url "$RELEASES/download/v$VERSION" -o "$OUT/manifest-$ID.json""#
            ),
        "firmware/release.sh"
    );

    let cargo = read("firmware/Cargo.toml");
    // the scripts take any id and read the board's chip and flash from its descriptor
    let build = read("firmware/build.sh");
    assert!(
        build.contains("DESC=../boards/$BOARD/board.toml"),
        "build.sh"
    );
    assert!(
        script.contains("DESC=../boards/$ID/board.toml"),
        "release.sh"
    );
    let ci = read(".github/workflows/ci.yml");
    let tested = tested(&root);
    let boards = usable(&root);
    assert!(tested.contains(&"core2-v13".to_string()), "{tested:?}");
    assert!(tested.iter().all(|id| boards.contains(id)), "{boards:?}");
    for id in &boards {
        // the descriptor names the board by its directory (firmware/build.rs reads it by the feature)
        let desc = read(&format!("boards/{id}/board.toml"));
        assert!(
            desc.contains(&format!("\n[station]\nid = \"{id}\"\n")),
            "boards/{id}/board.toml: station.id"
        );
        assert!(
            cargo.contains(&format!("\nboard-{id} = [")),
            "feature board-{id}"
        );
        // fwpack takes the chip from the descriptor (release.sh: `--chip "$SOC"`)
        let soc = desc
            .lines()
            .find_map(|l| l.strip_prefix("soc = \""))
            .and_then(|l| l.strip_suffix('"'))
            .unwrap_or_default();
        assert!(
            fwupdate::image::chip_of_soc(soc).is_some(),
            "boards/{id}: chip {soc:?}"
        );
        assert!(BoardId::new(id).is_some(), "{id} fits a package header");
    }
    // the CI builds the plan's boards: those tested on hardware for every version, the others in
    // the jobs of board-files.yml
    assert!(
        ci.contains("board: ${{ fromJSON(needs.plan.outputs.release) }}")
            && ci.contains("release=\"$(python3 tools/ci/plan.py release)\""),
        ".github/workflows/ci.yml: the release job builds the plan's boards"
    );
    let plan = |what: &str| {
        let out = run(Command::new("python3")
            .arg(root.join("tools/ci/plan.py"))
            .arg(what));
        String::from_utf8(out.stdout).unwrap()
    };
    let quoted: Vec<String> = tested.iter().map(|id| format!("\"{id}\"")).collect();
    assert_eq!(
        plan("release").trim(),
        format!("[{}]", quoted.join(", ")),
        "tools/ci/plan.py release"
    );
    let mut planned: Vec<String> = plan("files")
        .split("\"boards\": \"")
        .skip(1)
        .flat_map(|s| s.split('"').next().unwrap().split(' '))
        .map(str::to_string)
        .chain(tested)
        .collect();
    planned.sort();
    let mut boards = boards;
    boards.sort();
    assert_eq!(planned, boards, "tools/ci/plan.py files");
}

/// The two channels on the releases the CI makes: candidates are pre-releases, their manifests
/// also in the rolling pre-release `rc`; a promoted candidate is the latest release and goes to
/// `rc` as well.
#[test]
fn candidates_follow_the_rolling_rc_release_and_stable_stations_do_not_see_them() {
    let dir = workdir("channels");
    let mut github = GitHub::default();
    github.publish("v0.2.0", &release(&dir, "0.2.0"));
    let rc1 = release(&dir, "0.3.0-rc.1");
    github.publish_as("v0.3.0-rc.1", true, &rc1);
    github.publish_as("rc", true, &rc1);
    let url = |channel: Channel| {
        let mut s = String::new();
        channel.manifest_url(REPO, "core2-v13", &mut s).unwrap();
        s
    };
    let offer = |github: &mut GitHub, channel: Channel, running: &str| {
        let mut flash = SimFlash::new(0x40000);
        flash.load(
            LAYOUT.slots[0].offset,
            &test_image_versioned(CHIP_ESP32, 1, 20_000, running),
        );
        let boot = bootloader(&mut flash, &LAYOUT, CHIP_ESP32).expect("boots");
        let report = boot_check(&mut flash, &LAYOUT, boot.slot).unwrap();
        let me = Identity {
            image: BoardId::new("core2-v13").unwrap(),
            board: BoardId::new("core2-v13").unwrap(),
            chip_id: CHIP_ESP32,
            running: Version::parse(running).unwrap(),
        };
        let mut buf = PageBuf::new();
        block_on(async {
            let mut up = Updater::open(
                &mut flash,
                SimStore::new(Power::new()),
                LAYOUT,
                Config::new(me),
                boot.slot,
                report,
            )
            .await;
            up.check(github, &url(channel), Origin::Auto, b"device", &mut buf)
                .await
                .unwrap()
                .map(|o| {
                    (
                        o.release.version.to_string(),
                        o.release.url.as_str().to_string(),
                    )
                })
        })
    };
    let rc_package = format!("{REPO}/download/v0.3.0-rc.1/core2-v13-0.3.0-rc.1.gbfw");
    // stable stations see the release only; candidate stations the candidate, by its own URL
    assert_eq!(
        offer(&mut github, Channel::Stable, "0.1.0").unwrap().0,
        "0.2.0"
    );
    assert_eq!(
        offer(&mut github, Channel::Candidates, "0.2.0"),
        Some(("0.3.0-rc.1".into(), rc_package))
    );
    // switched off on the candidate: the release is older, nothing is offered
    assert_eq!(offer(&mut github, Channel::Stable, "0.3.0-rc.1"), None);
    // the next candidate, then the promoted release: in `rc` too
    let rc2 = release(&dir, "0.3.0-rc.2");
    github.publish_as("v0.3.0-rc.2", true, &rc2);
    github.publish_as("rc", true, &rc2);
    assert_eq!(
        offer(&mut github, Channel::Candidates, "0.3.0-rc.1")
            .unwrap()
            .0,
        "0.3.0-rc.2"
    );
    let stable = release(&dir, "0.3.0");
    github.publish("v0.3.0", &stable);
    github.publish_as("rc", true, &stable);
    for (channel, running) in [
        (Channel::Candidates, "0.3.0-rc.2"),
        (Channel::Stable, "0.3.0-rc.1"),
        (Channel::Stable, "0.2.0"),
    ] {
        assert_eq!(
            offer(&mut github, channel, running).unwrap().0,
            "0.3.0",
            "{channel:?} from {running}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
