//! Fault injection: the power fails at every flash operation and every state-record store of
//! a whole update — before it, in the middle of it (torn erase, torn program), right after it
//! — and then once more during the recovery. After every cut the station must boot a complete
//! known firmware (`Station::boot` panics with "BRICKED" otherwise), an image on trial must
//! have its predecessor intact, and the scenario must still reach its proper end.

mod common;

use common::*;
use fwupdate::sim::{self, Tear};
use fwupdate::{RejectReason, Version};

struct World {
    st: Station,
    site: Site,
}

/// Run the scenario to its end without faults and return how many operations it took.
fn reference(make: &dyn Fn() -> World, finish: Version) -> u64 {
    let mut w = make();
    let start = w.st.power.ops();
    assert_eq!(w.st.run_through(&mut w.site, 40), Outcome::Settled);
    assert_eq!(w.st.boot(&mut w.site), Outcome::Settled);
    w.st.assert_settled_on(finish);
    w.st.power.ops() - start
}

/// Cut the power at every operation of the scenario, in every way.
fn sweep(make: &dyn Fn() -> World, finish: Version, check: &dyn Fn(&mut World)) -> (u64, u64) {
    let ops = reference(make, finish);
    assert!(ops > 10, "the scenario does something ({ops} operations)");
    let mut runs = 0;
    for cut in 0..ops {
        for tear in tears() {
            let mut w = make();
            w.st.power.cut_at(w.st.power.ops() + cut, tear);
            assert_eq!(
                w.st.run_through(&mut w.site, 60),
                Outcome::Settled,
                "cut {cut} {tear:?}"
            );
            assert_eq!(w.st.boot(&mut w.site), Outcome::Settled);
            w.st.assert_settled_on(finish);
            check(&mut w);
            runs += 1;
        }
    }
    (ops, runs)
}

/// The same with a second cut during the recovery from the first.
fn double_sweep(make: &dyn Fn() -> World, finish: Version, stride: u64) -> u64 {
    let ops = reference(make, finish);
    let mut runs = 0;
    for cut in (0..ops).step_by(stride as usize) {
        for tear in [Tear::Before, Tear::Partial(cut * 31 + 7), Tear::After] {
            for second in 0..14 {
                for tear2 in [Tear::Partial(second * 17 + 3), Tear::After] {
                    let mut w = make();
                    w.st.power.cut_at(w.st.power.ops() + cut, tear);
                    // boot until the first cut has happened
                    let mut boots = 0;
                    while w.st.boot(&mut w.site) != Outcome::PowerLost {
                        boots += 1;
                        assert!(boots < 60, "the first cut never happened");
                    }
                    w.st.power.restore();
                    w.st.power.cut_at(w.st.power.ops() + second, tear2);
                    assert_eq!(
                        w.st.run_through(&mut w.site, 60),
                        Outcome::Settled,
                        "cuts {cut} {tear:?} + {second} {tear2:?}"
                    );
                    assert_eq!(w.st.boot(&mut w.site), Outcome::Settled);
                    w.st.assert_settled_on(finish);
                    runs += 1;
                }
            }
        }
    }
    runs
}

fn good_update() -> World {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), Behaviour::Good);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    World { st, site }
}

fn nothing(_: &mut World) {}

#[test]
fn power_cut_at_every_step_of_a_good_update() {
    let (ops, runs) = sweep(&good_update, v(1, 1, 0), &|w| {
        // the old image is still there to go back to
        assert_eq!(
            w.st.version_in(w.st.running().slot.other()).unwrap().0,
            v(1, 0, 0)
        );
        assert_eq!(w.st.state().failed, None);
    });
    println!("good update: {ops} operations, {runs} cut runs");
}

#[test]
fn power_cut_at_every_step_of_the_second_update() {
    // both otadata sectors are in use, the entry of the old-old image gets rewritten
    let make = || {
        let mut w = good_update();
        assert_eq!(w.st.run(&mut w.site, 10), Outcome::Settled);
        assert_eq!(w.st.boot(&mut w.site), Outcome::Settled);
        let newer = w.st.add_image(v(1, 2, 0), Behaviour::Good);
        let new = w.st.image(v(1, 1, 0)).to_vec();
        w.site.publish(&[(v(1, 1, 0), &new), (v(1, 2, 0), &newer)]);
        w
    };
    let (ops, runs) = sweep(&make, v(1, 2, 0), &|w| {
        assert_eq!(
            w.st.version_in(w.st.running().slot.other()).unwrap().0,
            v(1, 1, 0)
        );
    });
    println!("second update: {ops} operations, {runs} cut runs");
}

#[test]
fn power_cut_at_every_step_of_an_update_that_crashes() {
    let make = || {
        let mut st = Station::new(v(1, 0, 0));
        let bad = st.add_image(v(1, 1, 0), Behaviour::Crashes);
        let mut site = Site::new();
        site.publish(&[(v(1, 1, 0), &bad)]);
        World { st, site }
    };
    let (ops, runs) = sweep(&make, v(1, 0, 0), &|w| {
        let failed = w.st.state().failed.expect("the failure is on record");
        assert_eq!(failed.version, v(1, 1, 0));
        assert_eq!(failed.reason, RejectReason::TriesExhausted);
        // and it stays settled: no further download
        let before = w.site.requests.len();
        assert_eq!(w.st.boot(&mut w.site), Outcome::Settled);
        assert_eq!(w.site.requests.len(), before + 1, "only the manifest");
    });
    println!("crashing update: {ops} operations, {runs} cut runs");
}

#[test]
fn power_cut_at_every_step_of_an_update_without_network() {
    let make = || {
        let mut st = Station::new(v(1, 0, 0));
        let deaf = st.add_image(v(1, 1, 0), Behaviour::NoNetwork);
        let mut site = Site::new();
        site.publish(&[(v(1, 1, 0), &deaf)]);
        World { st, site }
    };
    let (ops, runs) = sweep(&make, v(1, 0, 0), &|w| {
        let failed = w.st.state().failed.expect("the failure is on record");
        assert_eq!(failed.version, v(1, 1, 0));
        assert_eq!(failed.reason, RejectReason::Unhealthy);
    });
    println!("update without network: {ops} operations, {runs} cut runs");
}

#[test]
fn power_cut_at_every_step_of_an_update_the_bootloader_refuses() {
    let make = || {
        let st = Station::new(v(1, 0, 0));
        // right package hash, wrong image checksum: the bootloader will not start it
        let mut broken = sim::test_image(CHIP, 99, 24_000);
        let n = broken.len();
        broken[n - 40] ^= 0x80;
        let mut site = Site::new();
        site.publish(&[(v(1, 1, 0), &broken)]);
        World { st, site }
    };
    let (ops, runs) = sweep(&make, v(1, 0, 0), &|w| {
        let failed = w.st.state().failed.expect("the failure is on record");
        assert_eq!(failed.reason, RejectReason::NotBootable);
    });
    println!("refused image: {ops} operations, {runs} cut runs");
}

#[test]
fn power_cut_at_every_step_of_a_download_over_a_bad_connection() {
    let make = || {
        let mut w = good_update();
        w.site.break_after = Some(13_000);
        w
    };
    let (ops, runs) = sweep(&make, v(1, 1, 0), &nothing);
    println!("resumed download: {ops} operations, {runs} cut runs");
}

#[test]
fn two_power_cuts_in_a_row() {
    let good = double_sweep(&good_update, v(1, 1, 0), 1);
    let crash = double_sweep(
        &|| {
            let mut st = Station::new(v(1, 0, 0));
            let bad = st.add_image(v(1, 1, 0), Behaviour::Crashes);
            let mut site = Site::new();
            site.publish(&[(v(1, 1, 0), &bad)]);
            World { st, site }
        },
        v(1, 0, 0),
        1,
    );
    println!("double faults: {good} runs of the good update, {crash} of the crashing one");
}

#[test]
fn power_cut_while_a_file_from_the_bot_is_installed() {
    use fwupdate::sim::block_on;
    use fwupdate::{Approved, Level, NoPacing, Origin, PageBuf, Updater, boot_check};

    // the bot's command: install the file, then apply
    fn command(st: &mut Station, pkg: &[u8]) -> bool {
        let Some(boot) = sim::bootloader(&mut st.flash, &LAYOUT, CHIP) else {
            panic!("BRICKED");
        };
        let version = st.version_in(boot.slot).expect("known image").0;
        let Ok(report) = boot_check(&mut st.flash, &LAYOUT, boot.slot) else {
            return false;
        };
        let cfg = st.config(version);
        let store = st.store.clone();
        let mut buf = PageBuf::new();
        block_on(async {
            let mut up = Updater::open(&mut st.flash, store, LAYOUT, cfg, boot.slot, report).await;
            if up.trial().is_some() {
                return up.confirm().await.is_ok();
            }
            if version == v(1, 1, 0) {
                return true;
            }
            let mut file = pkg;
            if up.staged().is_none()
                && up
                    .install(
                        &mut file,
                        Origin::Bot,
                        &mut Approved,
                        &mut buf,
                        &mut NoPacing,
                    )
                    .await
                    .is_err()
            {
                return false;
            }
            up.apply(Level::Backend, &mut buf, &mut NoPacing)
                .await
                .is_ok()
        })
    }

    let make = || {
        let mut st = Station::new(v(1, 0, 0));
        let new = st.add_image(v(1, 1, 0), Behaviour::Good);
        (st, sim::package(BOARD, v(1, 1, 0), Version::NONE, &new))
    };
    let (mut st, pkg) = make();
    assert!(command(&mut st, &pkg));
    let ops = st.power.ops();
    let mut runs = 0;
    for cut in 0..ops + 4 {
        for tear in tears() {
            let (mut st, pkg) = make();
            st.power.cut_at(cut, tear);
            let mut site = Site::new();
            site.down = true;
            // the bot repeats its command after the station is back, until it took
            let mut tries = 0;
            loop {
                if st.power.is_dead() {
                    st.power.restore();
                }
                let done = command(&mut st, &pkg);
                if done && !st.power.is_dead() && st.version_in_running() == Some(v(1, 1, 0)) {
                    break;
                }
                tries += 1;
                assert!(tries < 12, "cut {cut} {tear:?}: never installed");
            }
            st.run(&mut site, 10);
            st.boot(&mut site);
            st.assert_settled_on(v(1, 1, 0));
            runs += 1;
        }
    }
    println!("file install: {ops} operations, {runs} cut runs");
}
