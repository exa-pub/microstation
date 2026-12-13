//! Power-loss tests of the flash backend.
//!
//! Each scenario is a script of operations. It is run once to count the
//! program/erase operations it performs, then once for *every* index: the
//! power is cut at that operation (which is applied only partially, see
//! `RamNor`), the device is "rebooted" from the torn image and
//!
//! - mounting must succeed,
//! - the whole tree, read back completely, must be one of the states the
//!   interrupted operation may leave (everything completed before the cut
//!   is there; the interrupted operation happened entirely or not at all,
//!   with the documented exception that a newly created file may exist
//!   empty),
//! - the script is then continued to its end on the recovered filesystem
//!   (which shows that it accepts new writes) and the final tree must be
//!   exact,
//! - optionally a second cut hits that continuation (double fault),
//! - the simulated flash must never see a program over non-erased bytes
//!   or an out-of-range access.

#[path = "flash_common/mod.rs"]
mod common;

use std::rc::Rc;

use common::*;
use futures_executor::block_on;
use vfs::flashfs::FlashConfig;
use vfs::nor::RamNor;
use vfs::{FileSystem, NoClock};

struct Scenario {
    name: &'static str,
    block_size: u32,
    blocks: u32,
    cfg: FlashConfig,
    /// Run before the image is snapshotted (never interrupted).
    setup: Vec<Op>,
    script: Vec<Op>,
}

fn small_cfg() -> FlashConfig {
    FlashConfig::default()
}

/// A configuration that makes littlefs move metadata around all the time.
fn churn_cfg(block_cycles: i32) -> FlashConfig {
    FlashConfig {
        cache_size: 64,
        read_size: 16,
        prog_size: 4,
        lookahead_size: 4,
        block_cycles,
        ..FlashConfig::default()
    }
}

#[derive(Default)]
struct Totals {
    cuts: u64,
    double_cuts: u64,
    before: u64,
    after: u64,
    intermediate: u64,
}

/// Outcome of running (part of) a script.
enum Run {
    Done,
    /// Power was lost in step `step`.
    Cut {
        step: usize,
        trace: Trace,
    },
}

async fn run_script(fs: &Flash, model: &mut Tree, script: &[Op], from: usize) -> Run {
    let mut trace = Trace::default();
    for (i, op) in script.iter().enumerate().skip(from) {
        match run_op(fs, model, op, &mut trace).await {
            Ok(()) => {}
            Err(e) => {
                assert!(
                    fs.with_device(|d| d.power_lost()),
                    "step {i} ({}) failed without a power cut: {e:?}",
                    op.summary()
                );
                return Run::Cut { step: i, trace };
            }
        }
    }
    Run::Done
}

/// Reboot `fs`' device, remount, check the tree against `trace` and return
/// the recovered filesystem, its model and the step to continue with.
async fn recover(
    fs: Flash,
    cfg: FlashConfig,
    step: usize,
    trace: &Trace,
    totals: &mut Totals,
    ctx: &str,
) -> (Flash, Tree, usize) {
    let mut dev = fs.unmount();
    assert!(dev.power_lost());
    assert_clean(&dev);
    dev.reboot();
    let fs = match Flash::mount(dev, cfg, Rc::new(NoClock)) {
        Ok(fs) => fs,
        Err((e, _)) => panic!("{ctx}: mount after power loss failed: {e:?}"),
    };
    let actual = match snapshot(&fs).await {
        Ok(t) => t,
        Err(e) => panic!("{ctx}: reading the tree after power loss failed: {e:?}"),
    };
    let which = match_state(&actual, trace, ctx);
    let done = trace.final_pushed && which == trace.allowed.len() - 1 && trace.allowed.len() > 1;
    if which == 0 {
        totals.before += 1;
    } else if done {
        totals.after += 1;
    } else {
        totals.intermediate += 1;
    }
    // Continue with the next step if the interrupted one took effect, else redo it.
    (fs, actual, if done { step + 1 } else { step })
}

fn run_scenario(sc: &Scenario, second_cuts: usize) -> Totals {
    block_on(async {
        let mut totals = Totals::default();
        // Build the base image.
        let mut dev = RamNor::new(sc.block_size, sc.blocks);
        Flash::format(&mut dev, &sc.cfg).unwrap();
        let fs = mount(dev, sc.cfg, Rc::new(NoClock));
        let mut base_model = Tree::new();
        match run_script(&fs, &mut base_model, &sc.setup, 0).await {
            Run::Done => {}
            Run::Cut { .. } => unreachable!(),
        }
        let base = fs.unmount();
        assert_clean(&base);

        // Dry run: how many program/erase operations does the script take?
        let fs = mount(base.clone(), sc.cfg, Rc::new(NoClock));
        let mut model = base_model.clone();
        assert!(matches!(
            run_script(&fs, &mut model, &sc.script, 0).await,
            Run::Done
        ));
        let final_tree = snapshot(&fs).await.unwrap();
        assert!(
            final_tree == model,
            "{}: model out of step:\n{}",
            sc.name,
            diff(&final_tree, &model)
        );
        let dev = fs.unmount();
        assert_clean(&dev);
        let mutations = dev.mutations() - base.mutations();
        assert!(mutations > 0);

        let mut rng = Rng::new(0xC0FFEE ^ mutations);
        for k in 0..mutations {
            let ctx = format!("{} cut at op {k}/{mutations}", sc.name);
            let mut dev = base.clone();
            dev.cut_power_after(k, k.wrapping_mul(0x9E37) ^ base_seed());
            let fs = mount(dev, sc.cfg, Rc::new(NoClock));
            let mut model = base_model.clone();
            let (step, trace) = match run_script(&fs, &mut model, &sc.script, 0).await {
                Run::Cut { step, trace } => (step, trace),
                Run::Done => panic!("{ctx}: the cut did not happen"),
            };
            totals.cuts += 1;
            let (fs, model, next) = recover(fs, sc.cfg, step, &trace, &mut totals, &ctx).await;

            // Double faults: cut again shortly after the reboot, where
            // littlefs is still cleaning up after the first one.
            for s in 0..second_cuts {
                let j = if s == 0 {
                    rng.below(4) as u64
                } else {
                    rng.below(40) as u64
                };
                let ctx2 = format!("{ctx}, second cut {j} ops after reboot");
                let mut dev2 = fs.with_device(|d| d.clone());
                dev2.cut_power_after(j, j ^ (k << 8) ^ base_seed());
                let fs2 = mount(dev2, sc.cfg, Rc::new(NoClock));
                let mut model2 = model.clone();
                match run_script(&fs2, &mut model2, &sc.script, next).await {
                    Run::Cut { step, trace } => {
                        totals.double_cuts += 1;
                        let (fs3, mut model3, next3) =
                            recover(fs2, sc.cfg, step, &trace, &mut totals, &ctx2).await;
                        finish(&fs3, &mut model3, &sc.script, next3, &ctx2).await;
                        assert_clean(&fs3.unmount());
                    }
                    Run::Done => {
                        // The rest of the script needed fewer than `j` operations.
                        assert_clean(&fs2.unmount());
                    }
                }
            }

            let mut model = model;
            finish(&fs, &mut model, &sc.script, next, &ctx).await;
            assert_clean(&fs.unmount());
        }
        totals
    })
}

/// Complete the script without further faults and verify everything.
async fn finish(fs: &Flash, model: &mut Tree, script: &[Op], from: usize, ctx: &str) {
    match run_script(fs, model, script, from).await {
        Run::Done => {}
        Run::Cut { .. } => panic!("{ctx}: unexpected power cut"),
    }
    // A write that is not part of the script.
    put(fs, "/.probe", b"still writable")
        .await
        .unwrap_or_else(|e| panic!("{ctx}: probe write: {e:?}"));
    assert_eq!(get(fs, "/.probe").await.unwrap(), b"still writable");
    fs.remove("/.probe").await.unwrap();
    let tree = snapshot(fs)
        .await
        .unwrap_or_else(|e| panic!("{ctx}: final snapshot: {e:?}"));
    assert!(
        tree == *model,
        "{ctx}: final tree differs from the model:\n{}",
        diff(&tree, model)
    );
    assert_eq!(fs.open_handles(), 0);
}

fn check(sc: Scenario) {
    let second = scale(1).min(6);
    let t = run_scenario(&sc, second);
    println!(
        "{:<28} cuts {:>5}  double {:>5}  state: before {:>5} after {:>5} intermediate {:>4}",
        sc.name, t.cuts, t.double_cuts, t.before, t.after, t.intermediate
    );
    // Cuts must land both before and after commit points.
    assert!(
        t.before > 0 && t.after + t.intermediate > 0,
        "{}: suspicious outcome distribution",
        sc.name
    );
}

#[test]
fn create_write_close() {
    check(Scenario {
        name: "create_write_close",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup: vec![],
        script: vec![
            Op::write("/tiny", pattern(1, 0, 10)),
            Op::write("/inline", pattern(2, 0, 200)),
            Op::write("/edge", pattern(3, 0, 256)),
            Op::write("/outline", pattern(4, 0, 257)),
            Op::write("/blocks", pattern(5, 0, 9000)),
            Op::write("/empty", vec![]),
        ],
    });
}

#[test]
fn append_to_log() {
    let mut script = Vec::new();
    for i in 0..25 {
        script.push(Op::append(
            "/log",
            pattern(i, 0, 60 + (i as usize * 37) % 200),
        ));
    }
    check(Scenario {
        name: "append_to_log",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup: vec![Op::write("/log", pattern(99, 0, 3900))],
        script,
    });
}

#[test]
fn append_with_sync() {
    check(Scenario {
        name: "append_with_sync",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup: vec![Op::write("/log", b"start\n".to_vec())],
        script: vec![
            Op::Write {
                path: "/log".into(),
                mode: WMode::Append,
                data: pattern(1, 0, 6050),
                chunk: 100,
                sync_every: 500,
            },
            Op::Write {
                path: "/new".into(),
                mode: WMode::Replace,
                data: pattern(2, 0, 3000),
                chunk: 64,
                sync_every: 250,
            },
            Op::Write {
                path: "/new".into(),
                mode: WMode::Append,
                data: pattern(3, 0, 900),
                chunk: 300,
                sync_every: 0,
            },
        ],
    });
}

/// The safe-update idiom: write a temporary file, rename it over the old
/// one. `/config` must always hold a complete old or new version, which
/// the allowed-state check enforces (there is no state with anything else).
#[test]
fn replace_via_temp_and_rename() {
    let mut script = Vec::new();
    for i in 0..6u64 {
        let len = [1500usize, 100, 5000, 0, 300, 2048][i as usize];
        script.push(Op::write("/config.tmp", pattern(10 + i, 0, len)));
        script.push(Op::rename("/config.tmp", "/config"));
    }
    check(Scenario {
        name: "replace_via_temp_and_rename",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup: vec![
            Op::write("/config", pattern(9, 0, 2000)),
            Op::write("/other", pattern(8, 0, 500)),
        ],
        script,
    });
}

/// Overwriting in place with `CREATE | TRUNCATE` is atomic as well.
#[test]
fn overwrite_in_place() {
    check(Scenario {
        name: "overwrite_in_place",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup: vec![
            Op::write("/a", pattern(1, 0, 3000)),
            Op::write("/b", pattern(2, 0, 100)),
        ],
        script: vec![
            Op::write("/a", pattern(3, 0, 5000)),
            Op::write("/b", pattern(4, 0, 150)),
            Op::write("/a", pattern(5, 0, 20)),
            Op::write("/b", pattern(6, 0, 4096)),
            Op::Patch {
                path: "/b".into(),
                pos: 1000,
                data: pattern(7, 0, 500),
            },
            Op::Patch {
                path: "/a".into(),
                pos: 5,
                data: pattern(8, 0, 5),
            },
            Op::Patch {
                path: "/a".into(),
                pos: 300,
                data: pattern(9, 0, 100),
            },
            Op::Patch {
                path: "/b".into(),
                pos: 4000,
                data: pattern(10, 0, 5000),
            },
        ],
    });
}

#[test]
fn mkdir_remove_rename() {
    check(Scenario {
        name: "mkdir_remove_rename",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup: vec![
            Op::mkdir("/keep"),
            Op::write("/keep/file", pattern(1, 0, 700)),
            Op::mkdir("/victim"),
            Op::mkdir("/emptydir"),
            Op::write("/f", pattern(2, 0, 5000)),
        ],
        script: vec![
            Op::mkdir("/a"),
            Op::mkdir("/a/b"),
            Op::mkdir("/a/b/c"),
            Op::write("/a/b/c/leaf", pattern(3, 0, 300)),
            // file moves: same directory, other directory, replacing a file
            Op::rename("/f", "/g"),
            Op::rename("/g", "/a/g"),
            Op::write("/h", pattern(4, 0, 50)),
            Op::rename("/a/g", "/h"),
            // directory moves: plain, with content, replacing an empty directory
            Op::rename("/a/b", "/moved"),
            Op::rename("/keep", "/a/kept"),
            Op::rename("/moved", "/emptydir"),
            Op::rename("/a", "/victim"),
            // removals
            Op::remove("/emptydir/c/leaf"),
            Op::remove("/emptydir/c"),
            Op::remove("/emptydir"),
            Op::remove("/h"),
            Op::remove("/victim/kept/file"),
            Op::remove("/victim/kept"),
            Op::remove("/victim"),
        ],
    });
}

#[test]
fn many_small_files() {
    let mut script = Vec::new();
    script.push(Op::mkdir("/d"));
    for i in 0..60u64 {
        let dir = if i % 3 == 0 { "/d" } else { "" };
        script.push(Op::write(
            &format!("{dir}/item{i:02}"),
            pattern(i, 0, (i as usize * 13) % 300),
        ));
    }
    for i in (0..60u64).step_by(4) {
        let dir = if i % 3 == 0 { "/d" } else { "" };
        script.push(Op::remove(&format!("{dir}/item{i:02}")));
    }
    for i in (1..60u64).step_by(5) {
        let dir = if i % 3 == 0 { "/d" } else { "" };
        if i % 4 != 0 {
            script.push(Op::write(
                &format!("{dir}/item{i:02}"),
                pattern(100 + i, 0, 40),
            ));
        }
    }
    check(Scenario {
        name: "many_small_files",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup: vec![],
        script,
    });
}

/// Same with 512-byte blocks, so that metadata blocks fill up, get
/// compacted and split while the power is cut.
#[test]
fn many_small_files_small_blocks() {
    let mut script = Vec::new();
    script.push(Op::mkdir("/d"));
    for i in 0..70u64 {
        let dir = if i % 2 == 0 { "/d" } else { "" };
        script.push(Op::write(
            &format!("{dir}/n{i:02}"),
            pattern(i, 0, (i as usize * 7) % 90),
        ));
    }
    for i in (0..70u64).step_by(3) {
        let dir = if i % 2 == 0 { "/d" } else { "" };
        script.push(Op::remove(&format!("{dir}/n{i:02}")));
    }
    check(Scenario {
        name: "small_files_512b_blocks",
        block_size: 512,
        blocks: 128,
        cfg: churn_cfg(500),
        setup: vec![],
        script,
    });
}

#[test]
fn large_file() {
    check(Scenario {
        name: "large_file",
        block_size: 4096,
        blocks: 48,
        cfg: small_cfg(),
        setup: vec![Op::write("/old", pattern(1, 0, 30_000))],
        script: vec![
            Op::Write {
                path: "/big".into(),
                mode: WMode::Replace,
                data: pattern(2, 0, 70_000),
                chunk: 1000,
                sync_every: 0,
            },
            // Replace an existing large file, and a large in-place patch (copy-on-write of the tail).
            Op::Write {
                path: "/old".into(),
                mode: WMode::Replace,
                data: pattern(3, 0, 40_000),
                chunk: 4096,
                sync_every: 0,
            },
            Op::Patch {
                path: "/big".into(),
                pos: 20_000,
                data: pattern(4, 0, 3000),
            },
            Op::remove("/old"),
        ],
    });
}

#[test]
fn truncate() {
    check(Scenario {
        name: "truncate",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup: vec![
            Op::write("/t", pattern(1, 0, 20_000)),
            Op::write("/u", pattern(2, 0, 300)),
        ],
        script: vec![
            Op::Truncate {
                path: "/t".into(),
                len: 12_345,
            },
            Op::Truncate {
                path: "/t".into(),
                len: 4096,
            },
            Op::Truncate {
                path: "/t".into(),
                len: 9000,
            },
            Op::Truncate {
                path: "/t".into(),
                len: 100,
            },
            Op::Truncate {
                path: "/u".into(),
                len: 5000,
            },
            Op::Truncate {
                path: "/u".into(),
                len: 10,
            },
            Op::Truncate {
                path: "/t".into(),
                len: 0,
            },
            Op::Truncate {
                path: "/u".into(),
                len: 0,
            },
        ],
    });
}

/// The filesystem is filled to the brim first; the script then keeps
/// running into `NoSpace` while removing and rewriting files.
#[test]
fn nearly_full() {
    let mut setup = Vec::new();
    for i in 0..9u64 {
        setup.push(Op::write(&format!("/fill{i}"), pattern(i, 0, 12_000)));
    }
    let mut script = Vec::new();
    for round in 0..4u64 {
        // Does not fit, or only partly.
        script.push(Op::write("/more", pattern(50 + round, 0, 30_000)));
        script.push(Op::append("/log", pattern(60 + round, 0, 400)));
        script.push(Op::remove(&format!("/fill{round}")));
        script.push(Op::write(
            &format!("/fill{}", round + 4),
            pattern(70 + round, 0, 9000),
        ));
        script.push(Op::mkdir(&format!("/dir{round}")));
        script.push(Op::remove("/more"));
    }
    check(Scenario {
        name: "nearly_full",
        block_size: 4096,
        blocks: 32,
        cfg: small_cfg(),
        setup,
        script,
    });
}

/// `block_cycles` of 2: every other compaction of a metadata block moves
/// it to fresh blocks, so cuts land in relocations all the time.
#[test]
fn wear_levelling_relocation() {
    let mut script = Vec::new();
    script.push(Op::mkdir("/sub"));
    for i in 0..90u64 {
        let name = format!("/{}f{}", if i % 2 == 0 { "sub/" } else { "" }, i % 7);
        script.push(Op::write(&name, pattern(i, 0, (i as usize * 11) % 120)));
        if i % 9 == 8 {
            script.push(Op::append("/sub/log", pattern(200 + i, 0, 70)));
        }
        if i % 13 == 12 {
            script.push(Op::rename(&name, "/renamed"));
        }
    }
    check(Scenario {
        name: "wear_levelling_relocation",
        block_size: 512,
        blocks: 64,
        cfg: churn_cfg(2),
        setup: vec![Op::write("/static", pattern(1, 0, 3000))],
        script,
    });
}

/// Directory trees: deep creation and recursive removal.
#[test]
fn directory_tree() {
    let mut script = Vec::new();
    let mut path = String::new();
    for i in 0..8 {
        path.push_str(&format!("/l{i}"));
        script.push(Op::mkdir(&path));
        script.push(Op::write(
            &format!("{path}/f"),
            pattern(i, 0, 100 * i as usize),
        ));
    }
    script.push(Op::rename("/l0/l1/l2", "/top"));
    for i in (3..8).rev() {
        let p = format!(
            "/top{}",
            (3..=i).map(|k| format!("/l{k}")).collect::<String>()
        );
        script.push(Op::remove(&format!("{p}/f")));
        script.push(Op::remove(&p));
    }
    script.push(Op::remove("/top/f"));
    script.push(Op::remove("/top"));
    check(Scenario {
        name: "directory_tree",
        block_size: 4096,
        blocks: 48,
        cfg: small_cfg(),
        setup: vec![],
        script,
    });
}

/// A cut during `format` leaves either no filesystem (mount reports
/// `Corrupt`, `mount_or_format` then formats) or a complete empty one.
#[test]
fn power_loss_during_format() {
    block_on(async {
        let cfg = FlashConfig::default();
        let mut probe = RamNor::new(4096, 16);
        // Not blank: an old filesystem with content is being reformatted.
        Flash::format(&mut probe, &cfg).unwrap();
        let fs = mount(probe, cfg, Rc::new(NoClock));
        put(&fs, "/old", &pattern(1, 0, 9000)).await.unwrap();
        let base = fs.unmount();
        let mut dry = base.clone();
        Flash::format(&mut dry, &cfg).unwrap();
        let n = dry.mutations() - base.mutations();
        assert!(n >= 2);
        let (mut blank, mut old, mut fresh) = (0, 0, 0);
        for k in 0..n {
            for seed in 0..8 {
                let mut dev = base.clone();
                dev.cut_power_after(k, seed);
                assert!(Flash::format(&mut dev, &cfg).is_err());
                dev.reboot();
                let fs = match Flash::mount(dev, cfg, Rc::new(NoClock)) {
                    Ok(fs) => {
                        // Either the old filesystem (intact) or the new empty one.
                        let tree = snapshot(&fs).await.unwrap();
                        if tree.is_empty() {
                            fresh += 1;
                        } else {
                            assert_eq!(tree.len(), 1);
                            assert!(tree["/old"] == Node::File(pattern(1, 0, 9000)));
                            old += 1;
                        }
                        fs
                    }
                    Err((e, dev)) => {
                        assert_eq!(e, vfs::Error::Corrupt);
                        blank += 1;
                        match Flash::mount_or_format(dev, cfg, Rc::new(NoClock)) {
                            Ok(fs) => {
                                assert!(snapshot(&fs).await.unwrap().is_empty());
                                fs
                            }
                            Err((e, _)) => panic!("mount_or_format: {e:?}"),
                        }
                    }
                };
                put(&fs, "/new", b"works").await.unwrap();
                assert_eq!(get(&fs, "/new").await.unwrap(), b"works");
                assert_clean(&fs.unmount());
            }
        }
        println!("format: {n} ops; after cut: old fs {old}, unformatted {blank}, new fs {fresh}");
    });
}

/// Unsynced data of a handle that is still open when the power fails is
/// gone, synced data is there, and other files are untouched.
#[test]
fn open_handles_at_power_loss() {
    block_on(async {
        let cfg = FlashConfig::default();
        let fs = new_flash(4096, 32, cfg, Rc::new(NoClock));
        put(&fs, "/stable", &pattern(1, 0, 5000)).await.unwrap();
        put(&fs, "/rewritten", &pattern(2, 0, 3000)).await.unwrap();
        let a = fs
            .open("/synced", vfs::OpenFlags::CREATE_TRUNC)
            .await
            .unwrap();
        write_all(&fs, a, &pattern(3, 0, 6000)).await.unwrap();
        fs.sync(a).await.unwrap();
        write_all(&fs, a, &pattern(4, 0, 6000)).await.unwrap();
        let b = fs
            .open("/rewritten", vfs::OpenFlags::CREATE_TRUNC)
            .await
            .unwrap();
        write_all(&fs, b, &pattern(5, 0, 10_000)).await.unwrap();
        let c = fs
            .open("/never-closed", vfs::OpenFlags::CREATE_TRUNC)
            .await
            .unwrap();
        write_all(&fs, c, &pattern(6, 0, 100)).await.unwrap();
        // Power fails now: take the image without closing anything.
        let image = fs.with_device(|d| d.clone());
        drop(fs);
        let fs = mount(image, cfg, Rc::new(NoClock));
        let tree = snapshot(&fs).await.unwrap();
        let mut want = Tree::new();
        want.insert("/stable".into(), Node::File(pattern(1, 0, 5000)));
        want.insert("/rewritten".into(), Node::File(pattern(2, 0, 3000)));
        want.insert("/synced".into(), Node::File(pattern(3, 0, 6000)));
        want.insert("/never-closed".into(), Node::File(vec![]));
        assert!(tree == want, "{}", diff(&tree, &want));
        // The blocks of the lost writes are free again.
        put(&fs, "/big", &pattern(7, 0, 80_000)).await.unwrap();
        assert_clean(&fs.unmount());
    });
}
