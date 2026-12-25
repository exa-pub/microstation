//! Whole updates on the simulated station: the automatic path, files from the bot, refusals,
//! resuming, rollbacks and what is remembered about them.

mod common;

use common::*;
use fwupdate::otadata::OtaData;
use fwupdate::sim::{self, SimFlash, SimStore, block_on};
use fwupdate::{
    Approved, BoardId, BootReport, ConfirmInstall, FlashOp, Header, HeaderError, InstallRequest,
    Level, ManifestError, NoPacing, Origin, Pacer, PageBuf, Phase, Refusal, RejectReason, Relation,
    Slot, Step, UpdateError, Updater, Version, boot_check,
};

/// A station that has booted `first` once, plus an updater on it.
fn open(st: &mut Station, running: Version) -> Updater<&mut SimFlash, SimStore> {
    let boot = sim::bootloader(&mut st.flash, &LAYOUT, CHIP).unwrap();
    let report = boot_check(&mut st.flash, &LAYOUT, boot.slot).unwrap();
    let cfg = st.config(running);
    block_on(Updater::open(
        &mut st.flash,
        st.store.clone(),
        LAYOUT,
        cfg,
        boot.slot,
        report,
    ))
}

fn reports(st: &Station) -> Vec<(Slot, Version, &'static str)> {
    st.boots
        .iter()
        .map(|b| {
            let what = match b.report {
                Some(BootReport::Normal { rolled_back: None }) => "normal",
                Some(BootReport::Normal {
                    rolled_back: Some(_),
                }) => "normal, rolled back",
                Some(BootReport::Trial { .. }) => "trial",
                Some(BootReport::RollBackNow { .. }) => "roll back now",
                None => "-",
            };
            (b.slot, b.version, what)
        })
        .collect()
}

#[test]
fn automatic_update_end_to_end() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);

    assert_eq!(st.run(&mut site, 5), Outcome::Settled);
    assert_eq!(
        reports(&st),
        [
            (Slot::OTA0, v(1, 0, 0), "normal"),
            (Slot::OTA1, v(1, 1, 0), "trial"),
        ]
    );
    // the trial was confirmed in that boot; the next boot is an ordinary one
    assert_eq!(st.boot(&mut site), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 0));
    // what went over the wire: the manifest per check, the package once, from the start
    let pkg: Vec<_> = site
        .requests
        .iter()
        .filter(|r| r.0.ends_with(".gbfw"))
        .collect();
    assert_eq!(pkg.len(), 1);
    assert_eq!(pkg[0].1, 0);
    // flash traffic: one sector per erase, one page per program, the image written once
    let pages = new.len().div_ceil(4096) as u64;
    assert_eq!(
        st.flash.stats.sectors_erased,
        pages + 1,
        "image pages + one otadata sector"
    );
    assert!(st.flash.stats.bytes_programmed < new.len() as u64 + 4096);
    // the old image is still in the other slot
    assert_eq!(st.version_in(Slot::OTA0).unwrap().0, v(1, 0, 0));
}

#[test]
fn the_automatic_path_never_goes_back_or_sideways() {
    for offered in [v(1, 0, 0), v(0, 9, 0)] {
        let mut st = Station::new(v(1, 0, 0));
        let img = sim::test_image(CHIP, 77, 9000);
        let mut site = Site::new();
        // somebody replays an old manifest (or the same version is published again)
        site.publish(&[(offered, &img)]);
        assert_eq!(st.run(&mut site, 3), Outcome::Settled);
        st.assert_settled_on(v(1, 0, 0));
        assert_eq!(st.last_error, None);
        assert_eq!(st.flash.stats.erases, 0, "nothing was touched");
        assert!(site.requests.iter().all(|r| r.0 == MANIFEST_URL));
    }
}

#[test]
fn check_now_offers_reinstall_and_downgrade_and_the_owner_may_take_it() {
    let mut st = Station::new(v(1, 2, 0));
    let old = st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &old)]);
    let device = st.device_id.clone();
    let mut buf = PageBuf::new();
    let mut up = open(&mut st, v(1, 2, 0));
    block_on(async {
        // the periodic check: nothing
        let auto = up
            .check(&mut site, MANIFEST_URL, Origin::Auto, &device, &mut buf)
            .await
            .unwrap();
        assert_eq!(auto, None);
        // "Check now": the newest available, with its relation to the running firmware
        let offer = up
            .check(&mut site, MANIFEST_URL, Origin::Owner, &device, &mut buf)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(offer.relation, Relation::Older);
        assert_eq!(
            offer.release.url.as_str(),
            "https://microstation.example/fw/core2-v13/core2-v13-1.1.0.gbfw"
        );
        // as an automatic download it is refused even if the service were tricked into it
        assert_eq!(
            up.download(
                &mut site,
                &offer.release,
                Origin::Auto,
                &mut buf,
                &mut NoPacing
            )
            .await,
            Err(UpdateError::Refused(Refusal::NotNewer(v(1, 1, 0))))
        );
        // the owner may
        up.download(
            &mut site,
            &offer.release,
            Origin::Owner,
            &mut buf,
            &mut NoPacing,
        )
        .await
        .unwrap();
        assert_eq!(up.staged(), Some(v(1, 1, 0)));
        up.apply(Level::Wifi, &mut buf, &mut NoPacing)
            .await
            .unwrap();
    });
    drop(up);
    site.files.clear(); // nothing more on offer
    site.down = true;
    assert_eq!(st.boot(&mut site), Outcome::Settled);
    assert_eq!(st.running().version, v(1, 1, 0));
    assert!(matches!(
        st.running().report,
        Some(BootReport::Trial { .. })
    ));
    assert_eq!(st.boot(&mut site), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 0));
}

#[test]
fn damaged_packages_are_refused_and_nothing_is_switched() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let good = sim::package(BOARD, v(1, 1, 0), Version::NONE, &new);
    let mut up = open(&mut st, v(1, 0, 0));

    // not a package / damaged header / unknown format: refused before anything is erased
    let mut bad = good.clone();
    bad[40] ^= 1;
    for (bytes, expect) in [
        (&b"hello"[..], UpdateError::Header(HeaderError::Short)),
        (&[0u8; 300][..], UpdateError::Header(HeaderError::BadMagic)),
        (&bad[..], UpdateError::Header(HeaderError::BadChecksum)),
    ] {
        assert_eq!(install_file(&mut up, bytes, Origin::Owner), Err(expect));
    }
    // another board, a later step, an image too big for the slot, another chip
    let other = sim::package("epaper-1in54-v2", v(1, 1, 0), Version::NONE, &new);
    assert!(matches!(
        install_file(&mut up, &other, Origin::Owner),
        Err(UpdateError::Refused(Refusal::WrongBoard(_)))
    ));
    let step = sim::package(BOARD, v(2, 0, 0), v(1, 5, 0), &new);
    assert_eq!(
        install_file(&mut up, &step, Origin::Owner),
        Err(UpdateError::Refused(Refusal::NeedsStep(v(1, 5, 0))))
    );
    let big = sim::package(
        BOARD,
        v(1, 1, 0),
        Version::NONE,
        &vec![0xE9; SLOT_LEN as usize + 4],
    );
    assert_eq!(
        install_file(&mut up, &big, Origin::Owner),
        Err(UpdateError::Refused(Refusal::TooLarge(
            SLOT_LEN + 4,
            SLOT_LEN
        )))
    );
    let s3 = sim::test_image(fwupdate::image::CHIP_ESP32S3, 5, 9000);
    let wrong_chip = sim::package(BOARD, v(1, 1, 0), Version::NONE, &s3);
    assert_eq!(
        install_file(&mut up, &wrong_chip, Origin::Owner),
        Err(UpdateError::Refused(Refusal::WrongChip))
    );
    let text = sim::package(BOARD, v(1, 1, 0), Version::NONE, &[b'x'; 5000]);
    assert_eq!(
        install_file(&mut up, &text, Origin::Owner),
        Err(UpdateError::Refused(Refusal::WrongChip))
    );
    assert_eq!(up.state().phase, Phase::Idle);
    drop(up);
    assert_eq!(st.flash.stats.erases, 0, "refused before the first erase");

    // truncated at every kind of place: the slot may be partly written, never selected
    let mut up = open(&mut st, v(1, 0, 0));
    for cut in [128, 129, 5000, good.len() - 4096, good.len() - 1] {
        assert_eq!(
            install_file(&mut up, &good[..cut], Origin::Owner),
            Err(UpdateError::Truncated),
            "cut at {cut}"
        );
        assert_eq!(up.staged(), None);
    }
    // one flipped bit anywhere in the image: caught by the hash of what is in the slot
    for at in [128, 128 + 4095, 128 + 4096, good.len() / 2, good.len() - 1] {
        let mut flipped = good.clone();
        flipped[at] ^= 0x04;
        let got = install_file(&mut up, &flipped, Origin::Owner);
        assert!(
            matches!(
                got,
                Err(UpdateError::HashMismatch | UpdateError::Refused(Refusal::WrongChip))
            ),
            "flip at {at}: {got:?}"
        );
        assert_eq!(up.staged(), None);
        assert_eq!(up.state().phase, Phase::Idle);
    }
    let mut buf = PageBuf::new();
    assert_eq!(
        block_on(up.apply(Level::Ui, &mut buf, &mut NoPacing)),
        Err(UpdateError::NothingStaged)
    );
    drop(up);
    // through all of it the boot choice never moved
    assert_eq!(st.otadata().selected(), Some(Slot::OTA0));
    let mut site = Site::new();
    site.down = true;
    st.boot(&mut site);
    assert_eq!(st.running().version, v(1, 0, 0));
    assert_eq!(st.flash.stats.violations, 0);
}

#[test]
fn a_package_that_is_not_what_the_manifest_announced() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let other = st.add_image(v(1, 3, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    let url = "https://microstation.example/fw/core2-v13/core2-v13-1.1.0.gbfw".to_string();
    // the file behind the URL was replaced by another (valid) package
    site.files.insert(
        url.clone(),
        sim::package(BOARD, v(1, 3, 0), Version::NONE, &other),
    );
    assert_eq!(st.run(&mut site, 3), Outcome::Settled);
    assert_eq!(st.last_error, Some(UpdateError::NotAsAnnounced));
    assert_eq!(st.flash.stats.erases, 0);
    // ... by one with the right version and other contents
    site.files.insert(
        url.clone(),
        sim::package(BOARD, v(1, 1, 0), Version::NONE, &other),
    );
    assert_eq!(st.run(&mut site, 3), Outcome::Settled);
    assert_eq!(st.last_error, Some(UpdateError::NotAsAnnounced));
    // ... the file is gone
    site.files.remove(&url);
    assert_eq!(st.run(&mut site, 3), Outcome::Settled);
    assert_eq!(st.last_error, Some(UpdateError::HttpStatus(404)));
    st.assert_settled_on(v(1, 0, 0));
}

/// The manifest and its package: `image` for `boards`, the package saying `holds` (or nothing).
fn moved(
    site: &mut Site,
    image: &str,
    boards: &str,
    holds: Option<&str>,
    version: Version,
    app: &[u8],
) {
    let trailer = holds.map_or(Vec::new(), sim::boards_trailer);
    let pkg = sim::package_with_trailer(image, version, Version::NONE, app, &trailer);
    let sha: String = Header::parse(&pkg)
        .unwrap()
        .sha256
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let boards = boards.replace(' ', "\",\"");
    let manifest = format!(
        r#"{{"format":1,"releases":[{{"image":"{image}","boards":["{boards}"],"version":"{version}","url":"{image}.gbfw","size":{},"sha256":"{sha}"}}]}}"#,
        pkg.len()
    );
    site.files
        .insert(MANIFEST_URL.into(), manifest.into_bytes());
    site.files.insert(
        format!("https://microstation.example/fw/core2-v13/{image}.gbfw"),
        pkg,
    );
}

#[test]
fn a_board_that_moved_to_another_image_finds_it() {
    let mut st = Station::new(v(1, 0, 0));
    let mut site = Site::new();
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    moved(
        &mut site,
        "esp32-new",
        "core2-v11 core2-v13",
        Some("core2-v11 core2-v13"),
        v(1, 1, 0),
        &new,
    );
    assert_eq!(st.run(&mut site, 4), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 0));
    // and to yet another one: what runs now plays no part
    let newer = st.add_image(v(1, 2, 0), Behaviour::Good);
    moved(
        &mut site,
        "esp32",
        "core2-v13",
        Some("core2-v13"),
        v(1, 2, 0),
        &newer,
    );
    assert_eq!(st.run(&mut site, 4), Outcome::Settled);
    st.assert_settled_on(v(1, 2, 0));
}

#[test]
fn a_board_the_manifest_does_not_name_is_offered_nothing() {
    let mut st = Station::new(v(1, 0, 0));
    let mut site = Site::new();
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    // (the station's own image, without its board)
    moved(
        &mut site,
        BOARD,
        "core2-v10 core2-v11",
        None,
        v(1, 1, 0),
        &new,
    );
    assert_eq!(st.run(&mut site, 1), Outcome::Settled);
    assert_eq!((st.last_error, site.requests.len()), (None, 1));
    st.assert_settled_on(v(1, 0, 0));
}

#[test]
fn an_image_without_the_board_does_not_stay() {
    // the manifest is wrong, the package knows better: refused, nothing erased
    let mut st = Station::new(v(1, 0, 0));
    let mut site = Site::new();
    let bad = st.add_image(v(1, 1, 0), Behaviour::NoBoard);
    moved(
        &mut site,
        "s3-oled",
        "core2-v13",
        Some("bread-s3-oled64"),
        v(1, 1, 0),
        &bad,
    );
    assert_eq!(st.run(&mut site, 1), Outcome::Settled);
    let refused = Refusal::WrongBoard(BoardId::new("s3-oled").unwrap());
    assert_eq!(st.last_error, Some(UpdateError::Refused(refused)));
    assert_eq!(st.flash.stats.erases, 0);
    // the package is wrong too: the image gives itself up at its first boot, and is not tried again
    moved(
        &mut site,
        "s3-oled",
        "core2-v13",
        Some("core2-v13"),
        v(1, 1, 0),
        &bad,
    );
    assert_eq!(st.run(&mut site, 3), Outcome::Settled);
    st.assert_settled_on(v(1, 0, 0));
    let packages = |site: &Site| {
        site.requests
            .iter()
            .filter(|r| r.0.ends_with(".gbfw"))
            .count()
    };
    let (boots, asked) = (st.boots.len(), packages(&site));
    for _ in 0..5 {
        assert_eq!(st.run(&mut site, 1), Outcome::Settled);
        assert_eq!(st.last_error, None);
    }
    assert_eq!((st.boots.len(), packages(&site)), (boots + 5, asked));
    // the corrected release
    let good = st.add_image(v(1, 1, 1), Behaviour::Good);
    moved(
        &mut site,
        "core2",
        "core2-v13",
        Some("core2-v13"),
        v(1, 1, 1),
        &good,
    );
    assert_eq!(st.run(&mut site, 4), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 1));
}

#[test]
fn manifest_problems_are_errors_not_updates() {
    let mut st = Station::new(v(1, 0, 0));
    let mut site = Site::new();
    for (body, expect) in [
        (
            &b"<html>captive portal</html>"[..],
            UpdateError::Manifest(ManifestError::Syntax(0)),
        ),
        (
            &br#"{"format":9}"#[..],
            UpdateError::Manifest(ManifestError::UnsupportedFormat),
        ),
        (
            &[b' '; 300_000][..],
            UpdateError::Manifest(ManifestError::TooLarge),
        ),
    ] {
        site.files.insert(MANIFEST_URL.to_string(), body.to_vec());
        assert_eq!(st.run(&mut site, 2), Outcome::Settled);
        assert_eq!(st.last_error, Some(expect));
    }
    site.files.clear();
    assert_eq!(st.run(&mut site, 2), Outcome::Settled);
    assert_eq!(st.last_error, Some(UpdateError::HttpStatus(404)));
    site.down = true;
    assert_eq!(st.run(&mut site, 2), Outcome::Settled);
    assert_eq!(st.last_error, Some(UpdateError::Transfer));
    st.assert_settled_on(v(1, 0, 0));
    assert_eq!(st.flash.stats.erases, 0);
}

#[test]
fn a_broken_connection_resumes_with_a_range_request() {
    for silent in [false, true] {
        let mut st = Station::new(v(1, 0, 0));
        st.checkpoint = 8192;
        let new = st.add_image(v(1, 1, 0), Behaviour::Good);
        let mut site = Site::new();
        site.publish(&[(v(1, 1, 0), &new)]);
        let pkg_len = sim::package(BOARD, v(1, 1, 0), Version::NONE, &new).len();
        // every connection dies after 11 kB
        site.break_after = Some(11_000);
        site.break_silently = silent;
        let mut rounds = 0;
        while st.running_or_none().is_none_or(|b| b.version != v(1, 1, 0)) {
            st.boot(&mut site);
            rounds += 1;
            assert!(rounds < 20, "the download never finishes");
        }
        site.break_after = None;
        assert_eq!(st.run(&mut site, 3), Outcome::Settled);
        st.assert_settled_on(v(1, 1, 0));
        let ranges: Vec<u64> = site
            .requests
            .iter()
            .filter(|r| r.0.ends_with(".gbfw"))
            .map(|r| r.1)
            .collect();
        assert!(ranges.len() >= 4, "{ranges:?}");
        assert_eq!(ranges[0], 0);
        // each later request continues at a checkpoint: header + a multiple of 8 KiB
        for (i, from) in ranges.iter().enumerate().skip(1) {
            assert_eq!((from - 128) % 8192, 0, "{ranges:?}");
            assert!(
                *from > ranges[i - 1],
                "progress with every connection: {ranges:?}"
            );
        }
        // at most one checkpoint interval is transferred twice per break
        let package_bytes: usize = site.served
            - site.requests.iter().filter(|r| r.0 == MANIFEST_URL).count()
                * site.files[MANIFEST_URL].len();
        assert!(
            package_bytes < pkg_len + ranges.len() * 8192,
            "{package_bytes} bytes for a {pkg_len}-byte package"
        );
    }
}

#[test]
fn a_server_without_range_support_still_works() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    site.no_ranges = true;
    site.break_after = Some(30_000);
    st.boot(&mut site);
    assert_eq!(st.last_error, Some(UpdateError::Transfer));
    assert_eq!(st.state().phase, Phase::Downloading);
    assert!(st.state().written >= 24_000);
    site.break_after = None;
    assert_eq!(st.run(&mut site, 4), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 0));
    // the second request asked for a range and got the whole file: skipped, not rewritten
    let pages = new.len().div_ceil(4096) as u64;
    assert!(st.flash.stats.sectors_erased <= pages + 2 + 1);
}

#[test]
fn a_resumed_download_of_a_replaced_file_is_caught() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    site.break_after = Some(20_000);
    st.boot(&mut site);
    assert_eq!(st.state().phase, Phase::Downloading);
    // same URL and manifest, different bytes from here on
    let url = "https://microstation.example/fw/core2-v13/core2-v13-1.1.0.gbfw";
    let file = site.files.get_mut(url).unwrap();
    for b in &mut file[25_000..] {
        *b = !*b;
    }
    site.break_after = None;
    st.boot(&mut site);
    assert_eq!(st.last_error, Some(UpdateError::HashMismatch));
    assert_eq!(
        st.state().phase,
        Phase::Idle,
        "the partial download is dropped"
    );
    assert_eq!(st.otadata().selected(), Some(Slot::OTA0));
    // the right file again: downloaded from the start, installed
    site.publish(&[(v(1, 1, 0), &new)]);
    assert_eq!(st.run(&mut site, 4), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 0));
}

#[test]
fn an_image_that_crashes_is_rolled_back_and_not_fetched_again() {
    let mut st = Station::new(v(1, 0, 0));
    let bad = st.add_image(v(1, 1, 0), Behaviour::Crashes);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &bad)]);
    assert_eq!(st.run(&mut site, 10), Outcome::Settled);
    assert_eq!(
        reports(&st),
        [
            (Slot::OTA0, v(1, 0, 0), "normal"),
            (Slot::OTA1, v(1, 1, 0), "trial"),
            (Slot::OTA1, v(1, 1, 0), "trial"),
            (Slot::OTA1, v(1, 1, 0), "trial"),
            (Slot::OTA1, v(1, 1, 0), "roll back now"),
            (Slot::OTA0, v(1, 0, 0), "normal, rolled back"),
        ]
    );
    let failed = st.state().failed.unwrap();
    assert_eq!(
        (failed.version, failed.reason, failed.count),
        (v(1, 1, 0), RejectReason::TriesExhausted, 1)
    );
    // later checks see the same release and leave it alone
    let downloads = |site: &Site| {
        site.requests
            .iter()
            .filter(|r| r.0.ends_with(".gbfw"))
            .count()
    };
    assert_eq!(downloads(&site), 1);
    for _ in 0..3 {
        assert_eq!(st.boot(&mut site), Outcome::Settled);
    }
    assert_eq!(downloads(&site), 1);
    st.assert_settled_on(v(1, 0, 0));
    assert_eq!(
        st.running().report,
        Some(BootReport::Normal { rolled_back: None })
    );

    // the owner can still install it by hand ("Check now" offers it)
    let device = st.device_id.clone();
    let mut buf = PageBuf::new();
    let mut up = open(&mut st, v(1, 0, 0));
    let offer = block_on(up.check(&mut site, MANIFEST_URL, Origin::Owner, &device, &mut buf))
        .unwrap()
        .unwrap();
    assert_eq!(offer.release.version, v(1, 1, 0));
    drop(up);

    // a fixed build under a new version is taken automatically, and the old failure is
    // not forgotten because another image succeeded
    let fixed = st.add_image(v(1, 1, 1), Behaviour::Good);
    site.publish(&[(v(1, 1, 0), &bad), (v(1, 1, 1), &fixed)]);
    assert_eq!(st.run(&mut site, 5), Outcome::Settled);
    assert_eq!(st.boot(&mut site), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 1));
    assert_eq!(st.state().failed.unwrap().version, v(1, 1, 0));
}

#[test]
fn a_republished_build_of_the_failed_version_is_tried() {
    let mut st = Station::new(v(1, 0, 0));
    let bad = st.add_image(v(1, 1, 0), Behaviour::Crashes);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &bad)]);
    assert_eq!(st.run(&mut site, 10), Outcome::Settled);
    st.assert_settled_on(v(1, 0, 0));
    // same version number, different image (the hash is what is remembered)
    st.images.retain(|(ver, _, _)| *ver != v(1, 1, 0));
    let rebuilt = sim::test_image(CHIP, 4242, 30_000);
    st.images
        .push((v(1, 1, 0), rebuilt.clone(), Behaviour::Good));
    site.publish(&[(v(1, 1, 0), &rebuilt)]);
    assert_eq!(st.run(&mut site, 5), Outcome::Settled);
    assert_eq!(st.boot(&mut site), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 0));
    assert_eq!(st.state().failed, None, "the version proved itself");
}

#[test]
fn no_network_after_the_update_goes_back_and_is_retried_a_few_times() {
    let mut st = Station::new(v(1, 0, 0));
    let deaf = st.add_image(v(1, 1, 0), Behaviour::NoNetwork);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &deaf)]);
    let downloads = |site: &Site| {
        site.requests
            .iter()
            .filter(|r| r.0.ends_with(".gbfw"))
            .count()
    };
    assert_eq!(st.run(&mut site, 30), Outcome::Settled);
    st.assert_settled_on(v(1, 0, 0));
    // unhealthy (not crashed): three attempts in all, then it is left alone
    assert_eq!(downloads(&site), 3);
    let failed = st.state().failed.unwrap();
    assert_eq!((failed.reason, failed.count), (RejectReason::Unhealthy, 3));
    let trials = st
        .boots
        .iter()
        .filter(|b| matches!(b.report, Some(BootReport::Trial { .. })))
        .count();
    assert_eq!(
        trials, 3,
        "one boot per attempt: rejected at the health deadline"
    );
    for _ in 0..3 {
        st.boot(&mut site);
    }
    assert_eq!(downloads(&site), 3);
}

struct Ask {
    answer: bool,
    asked: Vec<InstallRequest>,
}

impl ConfirmInstall for Ask {
    async fn confirm_install(&mut self, request: &InstallRequest) -> bool {
        self.asked.push(*request);
        self.answer
    }
}

#[test]
fn a_file_from_the_bot_needs_the_owners_yes() {
    let mut st = Station::new(v(1, 2, 0));
    let old = st.add_image(v(1, 1, 0), Behaviour::Good);
    let pkg = sim::package(BOARD, v(1, 1, 0), Version::NONE, &old);
    let mut buf = PageBuf::new();
    let mut up = open(&mut st, v(1, 2, 0));
    block_on(async {
        // declined: nothing happens
        let mut ask = Ask {
            answer: false,
            asked: vec![],
        };
        let mut file = &pkg[..];
        assert_eq!(
            up.install(&mut file, Origin::Bot, &mut ask, &mut buf, &mut NoPacing)
                .await,
            Err(UpdateError::Declined)
        );
        assert_eq!(ask.asked.len(), 1);
        let q = ask.asked[0];
        assert_eq!(
            (q.origin, q.version, q.running, q.relation),
            (Origin::Bot, v(1, 1, 0), v(1, 2, 0), Relation::Older)
        );
        assert_eq!(up.state().phase, Phase::Idle);

        // a bad package never reaches the question
        let mut ask = Ask {
            answer: true,
            asked: vec![],
        };
        let other = sim::package("epaper-1in54-v2", v(9, 0, 0), Version::NONE, &old);
        let mut file = &other[..];
        assert!(
            up.install(&mut file, Origin::Bot, &mut ask, &mut buf, &mut NoPacing)
                .await
                .is_err()
        );
        assert!(ask.asked.is_empty());

        // the owner at the device is not asked (they are the one doing it)
        let mut file = &pkg[..];
        up.install(&mut file, Origin::Owner, &mut ask, &mut buf, &mut NoPacing)
            .await
            .unwrap();
        assert!(ask.asked.is_empty());
        up.cancel().await.unwrap();
        assert_eq!(up.staged(), None);

        // approved: staged, any version (here an older one)
        let mut file = &pkg[..];
        let header = up
            .install(&mut file, Origin::Bot, &mut ask, &mut buf, &mut NoPacing)
            .await
            .unwrap();
        assert_eq!(header.version, v(1, 1, 0));
        assert_eq!(ask.asked.len(), 1);
        assert_eq!(up.staged(), Some(v(1, 1, 0)));
    });
    drop(up);
    assert_eq!(st.flash.stats.violations, 0);
    // staged is not switched: the station still boots what it ran
    assert_eq!(st.otadata().selected(), Some(Slot::OTA0));
}

#[test]
fn a_trailer_is_skipped_room_for_a_later_signature() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let trailer = vec![0xA5u8; 5000];
    let pkg = sim::package_with_trailer(BOARD, v(1, 1, 0), Version::NONE, &new, &trailer);
    let mut up = open(&mut st, v(1, 0, 0));
    let header = install_file(&mut up, &pkg, Origin::Owner).unwrap();
    assert_eq!(header.trailer_len, 5000);
    assert_eq!(up.staged(), Some(v(1, 1, 0)));
    drop(up);
    assert_eq!(st.version_in(Slot::OTA1).unwrap().0, v(1, 1, 0));

    // and over HTTP, with a resume in the middle
    let mut st = Station::new(v(1, 0, 0));
    st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    let url = "https://microstation.example/fw/core2-v13/core2-v13-1.1.0.gbfw";
    let manifest = String::from_utf8(site.files[MANIFEST_URL].clone()).unwrap();
    let old_len = site.files[url].len();
    site.files.insert(
        MANIFEST_URL.into(),
        manifest
            .replace(
                &format!("\"size\":{old_len}"),
                &format!("\"size\":{}", pkg.len()),
            )
            .into_bytes(),
    );
    site.files.insert(url.into(), pkg);
    site.break_after = Some(20_000);
    st.boot(&mut site);
    site.break_after = None;
    assert_eq!(st.run(&mut site, 4), Outcome::Settled);
    st.assert_settled_on(v(1, 1, 0));
    let resumed = site.requests.iter().find(|r| r.1 > 0).unwrap();
    assert_eq!(
        (resumed.1 - 128 - 5000) % 8192,
        0,
        "resume offsets count the trailer"
    );
}

#[test]
fn nothing_touches_the_other_slot_while_the_running_image_is_on_trial() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let newer = st.add_image(v(1, 2, 0), Behaviour::Good);
    let pkg = sim::package(BOARD, v(1, 2, 0), Version::NONE, &newer);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    // v1.0.0 downloads, switches, resets
    assert_eq!(st.boot(&mut site), Outcome::Reset);
    // the new image boots: on trial, not yet confirmed
    let boot = sim::bootloader(&mut st.flash, &LAYOUT, CHIP).unwrap();
    assert_eq!(boot.slot, Slot::OTA1);
    let report = boot_check(&mut st.flash, &LAYOUT, boot.slot).unwrap();
    let cfg = st.config(v(1, 1, 0));
    let store = st.store.clone();
    let mut buf = PageBuf::new();
    block_on(async {
        let mut up = Updater::open(&mut st.flash, store, LAYOUT, cfg, boot.slot, report).await;
        let trial = up.trial().unwrap();
        assert_eq!(
            (trial.attempt, trial.of, trial.expect),
            (1, 3, Level::Backend as u8)
        );
        assert_eq!(up.progress().phase, Phase::Activated);
        let mut file = &pkg[..];
        assert_eq!(
            up.install(
                &mut file,
                Origin::Owner,
                &mut Approved,
                &mut buf,
                &mut NoPacing
            )
            .await,
            Err(UpdateError::OnTrial)
        );
        assert_eq!(up.cancel().await, Err(UpdateError::OnTrial));
        assert_eq!(
            up.apply(Level::Ui, &mut buf, &mut NoPacing).await,
            Err(UpdateError::OnTrial)
        );
        up.confirm().await.unwrap();
        assert_eq!(up.trial(), None);
        // now it may
        let mut file = &pkg[..];
        up.install(
            &mut file,
            Origin::Owner,
            &mut Approved,
            &mut buf,
            &mut NoPacing,
        )
        .await
        .unwrap();
    });
    assert_eq!(st.version_in(Slot::OTA0).unwrap().0, v(1, 2, 0));
}

#[test]
fn cancel_takes_back_a_download_a_staged_image_and_a_pending_switch() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let pkg = sim::package(BOARD, v(1, 1, 0), Version::NONE, &new);
    let mut buf = PageBuf::new();
    let mut up = open(&mut st, v(1, 0, 0));
    install_file(&mut up, &pkg, Origin::Owner).unwrap();
    block_on(async {
        up.apply(Level::Ui, &mut buf, &mut NoPacing).await.unwrap();
        assert_eq!(up.progress().phase, Phase::Activated);
        // the owner changes their mind before the restart
        up.cancel().await.unwrap();
        assert_eq!(up.progress().phase, Phase::Idle);
    });
    drop(up);
    let mut site = Site::new();
    site.down = true;
    st.boot(&mut site);
    st.assert_settled_on(v(1, 0, 0));
    assert_eq!(
        st.running().report,
        Some(BootReport::Normal { rolled_back: None }),
        "a cancelled switch is not a failed update"
    );
}

#[test]
fn a_staged_image_is_hashed_again_when_applied_in_a_later_boot() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let pkg = sim::package(BOARD, v(1, 1, 0), Version::NONE, &new);
    let mut up = open(&mut st, v(1, 0, 0));
    install_file(&mut up, &pkg, Origin::Bot).unwrap();
    drop(up);
    // "Ask" mode: the station is restarted for another reason before the owner answers;
    // meanwhile a bit rots in the staged image
    let at = LAYOUT.slots[1].offset + 9000;
    let b = st.flash.peek(at, 1)[0];
    st.flash.load(at, &[b & 0xFE | (!b & 1)]);
    let mut buf = PageBuf::new();
    let mut up = open(&mut st, v(1, 0, 0));
    assert_eq!(up.staged(), Some(v(1, 1, 0)), "staged survives the reboot");
    assert_eq!(
        block_on(up.apply(Level::Ui, &mut buf, &mut NoPacing)),
        Err(UpdateError::HashMismatch)
    );
    assert_eq!(up.staged(), None);
    drop(up);
    assert_eq!(st.otadata().selected(), Some(Slot::OTA0));

    // untouched, it is applied
    let mut up = open(&mut st, v(1, 0, 0));
    install_file(&mut up, &pkg, Origin::Bot).unwrap();
    drop(up);
    let mut up = open(&mut st, v(1, 0, 0));
    assert_eq!(
        block_on(up.apply(Level::Ui, &mut buf, &mut NoPacing)),
        Ok(v(1, 1, 0))
    );
}

#[derive(Default)]
struct CountingPacer {
    steps: Vec<Step>,
}

impl Pacer for CountingPacer {
    async fn pause(&mut self, step: Step) {
        self.steps.push(step);
    }
}

#[test]
fn the_pacer_runs_between_all_flash_operations_and_sees_the_progress() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let pkg = sim::package(BOARD, v(1, 1, 0), Version::NONE, &new);
    let mut buf = PageBuf::new();
    let mut pacer = CountingPacer::default();
    let mut up = open(&mut st, v(1, 0, 0));
    let mut file = &pkg[..];
    block_on(up.install(
        &mut file,
        Origin::Owner,
        &mut Approved,
        &mut buf,
        &mut pacer,
    ))
    .unwrap();
    drop(up);
    let pages = new.len().div_ceil(4096);
    let count = |op| pacer.steps.iter().filter(|s| s.op == op).count();
    assert_eq!(count(FlashOp::Erase), pages);
    assert_eq!(count(FlashOp::Program), pages);
    assert_eq!(count(FlashOp::Read), pages);
    // erase and program alternate: never two stalls without a pause between them
    for pair in pacer.steps[..2 * pages].chunks(2) {
        assert_eq!((pair[0].op, pair[1].op), (FlashOp::Erase, FlashOp::Program));
    }
    assert_eq!(st.flash.stats.erases as usize, pages);
    assert_eq!(st.flash.stats.max_sectors_per_erase, 1);
    assert_eq!(st.flash.stats.max_bytes_per_program, 4096);
    let total = new.len() as u32;
    assert!(
        pacer
            .steps
            .iter()
            .all(|s| s.total == total && s.done <= total)
    );
    assert_eq!(pacer.steps[2 * pages - 1].done, total);
    assert_eq!(pacer.steps.last().unwrap().done, total);
}

#[test]
fn rollout_holds_the_automatic_path_back_but_not_the_owner() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish_with(&[(v(1, 1, 0), &new)], |_| ",\"rollout\":0".into());
    assert_eq!(st.run(&mut site, 3), Outcome::Settled);
    st.assert_settled_on(v(1, 0, 0));
    assert_eq!(st.last_error, None);
    let device = st.device_id.clone();
    let mut buf = PageBuf::new();
    let mut up = open(&mut st, v(1, 0, 0));
    let offer = block_on(up.check(&mut site, MANIFEST_URL, Origin::Owner, &device, &mut buf))
        .unwrap()
        .unwrap();
    assert_eq!(
        (offer.release.version, offer.relation),
        (v(1, 1, 0), Relation::Newer)
    );
    drop(up);
    site.publish(&[(v(1, 1, 0), &new)]);
    assert_eq!(st.run(&mut site, 4), Outcome::Settled);
    assert_eq!(st.running().version, v(1, 1, 0));
}

#[test]
fn a_lost_state_record_costs_a_download_not_the_device() {
    // lost while downloading
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    site.break_after = Some(20_000);
    st.boot(&mut site);
    st.store.wipe();
    site.break_after = None;
    assert_eq!(st.run(&mut site, 4), Outcome::Settled);
    st.boot(&mut site);
    st.assert_settled_on(v(1, 1, 0));

    // lost between the switch and the first boot of the new image, which then crashes
    let mut st = Station::new(v(1, 0, 0));
    let bad = st.add_image(v(1, 1, 0), Behaviour::Crashes);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &bad)]);
    assert_eq!(st.boot(&mut site), Outcome::Reset);
    st.store.wipe();
    assert_eq!(st.run(&mut site, 10), Outcome::Settled);
    st.assert_settled_on(v(1, 0, 0));
    // the hash is unknown, the version is remembered: not fetched again
    let failed = st.state().failed.unwrap();
    assert_eq!((failed.version, failed.sha8), (v(1, 1, 0), [0; 8]));
    let downloads = site
        .requests
        .iter()
        .filter(|r| r.0.ends_with(".gbfw"))
        .count();
    st.boot(&mut site);
    st.boot(&mut site);
    assert_eq!(
        site.requests
            .iter()
            .filter(|r| r.0.ends_with(".gbfw"))
            .count(),
        downloads
    );
}

#[test]
fn stepping_stone_releases_are_taken_in_order() {
    let mut st = Station::new(v(1, 0, 0));
    let mid = st.add_image(v(1, 5, 0), Behaviour::Good);
    let top = st.add_image(v(2, 0, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish_with(&[(v(1, 5, 0), &mid), (v(2, 0, 0), &top)], |ver| {
        if ver == v(2, 0, 0) {
            ",\"min_from\":\"1.5.0\"".into()
        } else {
            String::new()
        }
    });
    // the package of 2.0.0 itself says so too
    let url = "https://microstation.example/fw/core2-v13/core2-v13-2.0.0.gbfw";
    site.files.insert(
        url.into(),
        sim::package(BOARD, v(2, 0, 0), v(1, 5, 0), &top),
    );
    assert_eq!(st.run(&mut site, 8), Outcome::Settled);
    st.boot(&mut site);
    st.assert_settled_on(v(2, 0, 0));
    let versions: Vec<Version> = st.boots.iter().map(|b| b.version).collect();
    assert!(versions.contains(&v(1, 5, 0)), "{versions:?}");
}

#[test]
fn otadata_after_an_update_is_what_esp_idf_tools_expect() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    st.run(&mut site, 5);
    let data: OtaData = st.otadata();
    // entry 0: written by the bootloader at the first boot; entry 1: ours
    assert_eq!(data.entries[0].seq(), 1);
    assert_eq!(data.entries[1].seq(), 2);
    assert!(data.entries[0].usable() && data.entries[1].usable());
    let t = data.entries[1].trial().unwrap();
    assert!(t.confirmed && t.rejected.is_none());
    assert_eq!((t.version, t.used), (v(1, 1, 0), 1));
}

#[test]
fn a_flash_write_error_stops_the_installation_and_a_retry_completes_it() {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let pkg = sim::package(BOARD, v(1, 1, 0), Version::NONE, &new);
    for nth in [0, 1, 4] {
        let boot = sim::bootloader(&mut st.flash, &LAYOUT, CHIP).unwrap();
        let report = boot_check(&mut st.flash, &LAYOUT, boot.slot).unwrap();
        let cfg = st.config(v(1, 0, 0));
        st.flash.fail_program_in = Some(nth);
        let mut up = block_on(Updater::open(
            &mut st.flash,
            st.store.clone(),
            LAYOUT,
            cfg,
            boot.slot,
            report,
        ));
        assert_eq!(
            install_file(&mut up, &pkg, Origin::Owner),
            Err(UpdateError::Flash),
            "program {nth}"
        );
        assert_eq!(up.staged(), None);
        // the same command again
        assert!(install_file(&mut up, &pkg, Origin::Owner).is_ok());
        assert_eq!(up.staged(), Some(v(1, 1, 0)));
        block_on(up.cancel()).unwrap();
    }
    assert_eq!(st.otadata().selected(), Some(Slot::OTA0));
    assert_eq!(st.flash.stats.violations, 0);
}

#[test]
fn a_package_whose_image_reports_another_version_is_refused() {
    let mut st = Station::new(v(1, 0, 0));
    // the image says 1.1.0 about itself; somebody packed it as 1.2.0
    let img = sim::test_image_versioned(CHIP, 5, 30_000, "1.1.0");
    let mislabelled = sim::package(BOARD, v(1, 2, 0), Version::NONE, &img);
    let mut up = open(&mut st, v(1, 0, 0));
    assert_eq!(
        install_file(&mut up, &mislabelled, Origin::Owner),
        Err(UpdateError::Refused(Refusal::Mislabelled(v(1, 1, 0))))
    );
    assert_eq!(up.state().phase, Phase::Idle);
    // (it would be re-installed at every check otherwise: running 1.1.0, offered 1.2.0)
    let honest = sim::package(BOARD, v(1, 1, 0), Version::NONE, &img);
    assert!(install_file(&mut up, &honest, Origin::Owner).is_ok());
    drop(up);
    // an image without a descriptor is taken at the package's word
    let plain = sim::test_image(CHIP, 6, 30_000);
    let mut up = open(&mut st, v(1, 0, 0));
    assert!(
        install_file(
            &mut up,
            &sim::package(BOARD, v(1, 3, 0), Version::NONE, &plain),
            Origin::Owner
        )
        .is_ok()
    );
    drop(up);
    assert_eq!(st.flash.stats.violations, 0);
}
