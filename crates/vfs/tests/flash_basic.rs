//! Flash-backend specifics that the generic conformance suite cannot
//! cover: format/mount/unmount, persistence, configuration checks,
//! injected I/O errors and bad blocks, cooperative yielding, and
//! regression tests for the littlefs defects the adapter (or the patched
//! copy of littlefs-rust-core) deals with.

#[path = "flash_common/mod.rs"]
mod common;

use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use common::*;
use futures_executor::block_on;
use vfs::flashfs::{ATTR_MTIME, FlashConfig, FlashFs};
use vfs::nor::{BadBlock, BlockDevice, BlockError, FaultOp, RamNor};
use vfs::{Error, FileSystem, NoClock, OpenFlags, SeekFrom};

fn cfg() -> FlashConfig {
    FlashConfig::default()
}

#[test]
fn format_mount_persist() {
    block_on(async {
        let clock = TestClock::new(1_750_000_000);
        // Blank flash is not a filesystem.
        let mut dev = match Flash::mount(RamNor::new(4096, 64), cfg(), clock.clone()) {
            Err((Error::Corrupt, d)) => d,
            other => panic!("{:?}", other.err().map(|e| e.0)),
        };
        assert_eq!(dev.mutations(), 0, "a failed mount must not write");
        Flash::format(&mut dev, &cfg()).unwrap();
        let fs = mount(dev, cfg(), clock.clone());
        assert_eq!(fs.fs_name(), "littlefs");
        assert_eq!(fs.config(), cfg());
        assert_eq!(ls(&fs, "/").await.unwrap(), [] as [&str; 0]);

        fs.mkdir("/etc").await.unwrap();
        put(&fs, "/etc/wifi.conf", b"ssid=station\n").await.unwrap();
        clock.set(1_750_000_100);
        put(&fs, "/blob", &pattern(1, 0, 50_000)).await.unwrap();
        let before = snapshot(&fs).await.unwrap();
        let used = fs.used_blocks().unwrap();
        assert!((13..=20).contains(&used), "{used} blocks for 50 KB");

        let dev = fs.unmount();
        assert_clean(&dev);
        // A clean mount writes nothing.
        let m0 = dev.mutations();
        let fs = mount(dev, cfg(), clock.clone());
        assert_eq!(fs.with_device(|d| d.mutations()), m0);
        assert!(snapshot(&fs).await.unwrap() == before);
        assert_eq!(
            fs.with_device(|d| d.mutations()),
            m0,
            "reading must not write"
        );
        // Times survive.
        assert_eq!(fs.stat("/etc").await.unwrap().mtime, 1_750_000_000);
        assert_eq!(
            fs.stat("/etc/wifi.conf").await.unwrap().mtime,
            1_750_000_000
        );
        assert_eq!(fs.stat("/blob").await.unwrap().mtime, 1_750_000_100);
        assert_eq!(fs.used_blocks().unwrap(), used);

        // mount_or_format keeps an existing filesystem ...
        let dev = fs.unmount();
        let fs = Flash::mount_or_format(dev, cfg(), clock.clone())
            .ok()
            .unwrap();
        assert!(snapshot(&fs).await.unwrap() == before);
        // ... and formatting wipes it.
        let mut dev = fs.unmount();
        Flash::format(&mut dev, &cfg()).unwrap();
        let fs = mount(dev, cfg(), clock);
        assert!(snapshot(&fs).await.unwrap().is_empty());
        assert_clean(&fs.unmount());
    });
}

#[test]
fn mount_or_format_on_blank_and_garbage() {
    block_on(async {
        // Blank.
        let fs = Flash::mount_or_format(RamNor::new(4096, 32), cfg(), Rc::new(NoClock))
            .ok()
            .unwrap();
        put(&fs, "/a", b"1").await.unwrap();
        assert_clean(&fs.unmount());
        // Random garbage, several kinds.
        for seed in 0..20u64 {
            let mut rng = Rng::new(seed);
            let mut dev = RamNor::new(4096, 32);
            let len = dev.image().len();
            match seed % 4 {
                0 => dev.image_mut().copy_from_slice(&rng.bytes(len)),
                1 => dev.image_mut().fill(0),
                2 => dev.image_mut()[..8192].copy_from_slice(&rng.bytes(8192)),
                _ => {
                    // The text "littlefs" at the place of the superblock magic, nothing else.
                    dev.image_mut()[8..16].copy_from_slice(b"littlefs");
                    dev.image_mut()[4096 + 8..4096 + 16].copy_from_slice(b"littlefs");
                }
            }
            let dev = match Flash::mount(dev, cfg(), Rc::new(NoClock)) {
                Err((Error::Corrupt, d)) => d,
                Err((e, _)) => panic!("seed {seed}: {e:?}"),
                Ok(_) => panic!("seed {seed}: garbage mounted"),
            };
            let fs = Flash::mount_or_format(dev, cfg(), Rc::new(NoClock))
                .ok()
                .unwrap();
            put(&fs, "/a", &pattern(seed, 0, 9000)).await.unwrap();
            assert_eq!(get(&fs, "/a").await.unwrap(), pattern(seed, 0, 9000));
            assert_eq!(fs.with_device(|d| d.stats().nor_violations), 0);
        }
    });
}

#[test]
fn configuration_is_checked() {
    let good = cfg();
    assert_eq!(good.check(4096, 3072), Ok(()));
    let bad = [
        FlashConfig {
            read_size: 0,
            ..good
        },
        FlashConfig {
            prog_size: 0,
            ..good
        },
        FlashConfig {
            cache_size: 0,
            ..good
        },
        FlashConfig {
            cache_size: 100,
            read_size: 4,
            prog_size: 4,
            ..good
        }, // does not divide the block
        FlashConfig {
            cache_size: 258,
            ..good
        }, // not a multiple of read/prog size
        FlashConfig {
            cache_size: 128,
            ..good
        }, // smaller than the read size
        FlashConfig {
            read_size: 48,
            ..good
        }, // cache not a multiple
        FlashConfig {
            prog_size: 48,
            ..good
        },
        FlashConfig {
            lookahead_size: 0,
            ..good
        },
        FlashConfig {
            block_cycles: 0,
            ..good
        },
        FlashConfig {
            max_handles: 0,
            ..good
        },
    ];
    for (i, c) in bad.iter().enumerate() {
        assert_eq!(c.check(4096, 64), Err(Error::Invalid), "case {i}");
        let mut dev = RamNor::new(4096, 64);
        assert_eq!(Flash::format(&mut dev, c), Err(Error::Invalid), "case {i}");
        assert_eq!(dev.mutations(), 0);
        match Flash::mount(dev, *c, Rc::new(NoClock)) {
            Err((Error::Invalid, dev)) => assert_eq!(dev.block_count(), 64),
            _ => panic!("case {i}"),
        }
    }
    // Geometry limits.
    assert_eq!(good.check(64, 64), Err(Error::Invalid));
    assert_eq!(good.check(4096, 1), Err(Error::Invalid));
    assert_eq!(
        FlashConfig {
            cache_size: 128,
            read_size: 128,
            ..good
        }
        .check(128, 2),
        Ok(())
    );
    // All the cache sizes one might pick work.
    block_on(async {
        for cache in [16u32, 64, 128, 256, 512, 1024, 4096] {
            for (rs, ps) in [
                (1u32, 1u32),
                (4, 4),
                (16, 16),
                (16, 4),
                (cache, 16),
                (cache, cache),
            ] {
                let c = FlashConfig {
                    cache_size: cache,
                    read_size: rs,
                    prog_size: ps,
                    ..good
                };
                let fs = new_flash(4096, 48, c, Rc::new(NoClock));
                put(&fs, "/small", &pattern(1, 0, 300)).await.unwrap();
                put(&fs, "/large", &pattern(2, 0, 30_000)).await.unwrap();
                let dev = fs.unmount();
                assert_clean(&dev);
                let fs = mount(dev, c, Rc::new(NoClock));
                assert_eq!(get(&fs, "/small").await.unwrap(), pattern(1, 0, 300));
                assert_eq!(get(&fs, "/large").await.unwrap(), pattern(2, 0, 30_000));
            }
        }
    });
}

#[test]
fn geometry_mismatch_is_refused() {
    block_on(async {
        let fs = new_flash(4096, 64, cfg(), Rc::new(NoClock));
        put(&fs, "/a", b"data").await.unwrap();
        let image = fs.unmount().image().to_vec();
        // The same image on a device with another block count or block size.
        let mut bigger = image.clone();
        bigger.resize(4096 * 128, 0xFF);
        for (bs, img) in [
            (4096u32, bigger),
            (4096, image[..4096 * 32].to_vec()),
            (2048, image.clone()),
        ] {
            let dev = RamNor::from_image(bs, img).unwrap();
            match Flash::mount(dev, cfg(), Rc::new(NoClock)) {
                Err((e, _)) => assert!(matches!(e, Error::Invalid | Error::Corrupt), "{e:?}"),
                Ok(_) => panic!("mounted with the wrong geometry"),
            }
        }
        // mount_or_format does not destroy a filesystem it merely cannot use.
        let mut wrong = image.clone();
        wrong.resize(4096 * 128, 0xFF);
        let dev = RamNor::from_image(4096, wrong).unwrap();
        match Flash::mount_or_format(dev, cfg(), Rc::new(NoClock)) {
            Err((Error::Invalid, dev)) => assert_eq!(&dev.image()[..image.len()], &image[..]),
            Err((e, _)) => panic!("{e:?}"),
            Ok(_) => panic!("mounted"),
        }
        // The right geometry still works.
        let fs = mount(
            RamNor::from_image(4096, image).unwrap(),
            cfg(),
            Rc::new(NoClock),
        );
        assert_eq!(get(&fs, "/a").await.unwrap(), b"data");
    });
}

#[test]
fn unmount_and_drop_commit_open_files() {
    block_on(async {
        let fs = new_flash(4096, 64, cfg(), Rc::new(NoClock));
        let a = fs.open("/a", OpenFlags::CREATE_TRUNC).await.unwrap();
        write_all(&fs, a, &pattern(1, 0, 7000)).await.unwrap();
        let _b = fs.open("/a", OpenFlags::READ).await.unwrap();
        let _d = fs.opendir("/").await.unwrap();
        assert_eq!((fs.open_handles(), fs.open_files()), (3, 1));
        let dev = fs.unmount();
        assert_clean(&dev);
        let fs = mount(dev, cfg(), Rc::new(NoClock));
        assert_eq!(get(&fs, "/a").await.unwrap(), pattern(1, 0, 7000));

        // Dropping the filesystem does the same. The device is borrowed
        // here so that it can be looked at afterwards.
        let mut dev = fs.unmount();
        {
            let fs = match FlashFs::mount(&mut dev, cfg(), Rc::new(NoClock)) {
                Ok(fs) => fs,
                Err(_) => panic!("mount"),
            };
            let c = fs.open("/c", OpenFlags::CREATE_TRUNC).await.unwrap();
            write_all(&fs, c, b"dropped").await.unwrap();
        }
        let fs = mount(dev, cfg(), Rc::new(NoClock));
        assert_eq!(get(&fs, "/c").await.unwrap(), b"dropped");
    });
}

/// The methods finish synchronously, but give other tasks a turn after
/// touching flash: exactly one `Pending` when something was programmed or
/// erased, none otherwise.
#[test]
fn yields_once_after_flash_writes() {
    fn pendings<F: Future>(f: F) -> (usize, F::Output) {
        let mut f = pin!(f);
        let mut cx = Context::from_waker(Waker::noop());
        let mut n = 0;
        loop {
            match f.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return (n, v),
                Poll::Pending => n += 1,
            }
            assert!(n < 10);
        }
    }
    let fs = new_flash(4096, 64, cfg(), Rc::new(NoClock));
    let (n, r) = pendings(fs.mkdir("/d"));
    assert_eq!((n, r), (1, Ok(())));
    let (n, fh) = pendings(fs.open("/d/f", OpenFlags::CREATE_TRUNC | OpenFlags::READ));
    assert_eq!(n, 1, "creating a file commits");
    let fh = fh.unwrap();
    // Small writes stay in the cache: no flash access, no yield.
    assert_eq!(pendings(fs.write(fh, b"tiny")), (0, Ok(4)));
    // A big one programs blocks.
    let data = pattern(1, 0, 20_000);
    let (n, r) = pendings(fs.write(fh, &data));
    assert_eq!((n, r), (1, Ok(20_000)));
    assert_eq!(pendings(fs.sync(fh)).0, 1);
    assert_eq!(pendings(fs.sync(fh)), (0, Ok(())), "nothing left to sync");
    assert_eq!(pendings(fs.seek(fh, SeekFrom::Start(0))), (0, Ok(0)));
    let mut buf = [0u8; 100];
    assert_eq!(pendings(fs.read(fh, &mut buf)), (0, Ok(100)));
    assert_eq!(pendings(fs.fstat(fh)).0, 0);
    assert_eq!(pendings(fs.stat("/d/f")).0, 0);
    assert_eq!(pendings(fs.close(fh)), (0, Ok(())));
    let (n, d) = pendings(fs.opendir("/d"));
    assert_eq!(n, 0);
    assert_eq!(pendings(fs.readdir(d.unwrap())).0, 0);
    assert_eq!(pendings(fs.close(d.unwrap())), (0, Ok(())));
    assert_eq!(pendings(fs.statvfs()).0, 0);
    assert_eq!(pendings(fs.rename("/d/f", "/d/g")), (1, Ok(())));
    assert_eq!(pendings(fs.set_mtime("/d/g", 5)), (1, Ok(())));
    assert_eq!(pendings(fs.remove("/d/g")), (1, Ok(())));
    assert_eq!(pendings(fs.remove("/d/g")), (0, Err(Error::NotFound)));
}

/// Metadata commits must be appended to the metadata block, not rewrite
/// it. This fails with an unpatched littlefs-rust-core 0.1.0, which never
/// writes the forward CRC and therefore erases a block for every commit
/// (see `vendor/littlefs-rust-core` and the crate documentation).
#[test]
fn commits_append_without_erasing() {
    block_on(async {
        let fs = new_flash(4096, 64, cfg(), Rc::new(NoClock));
        fs.mkdir("/d").await.unwrap();
        let s0 = fs.with_device(|d| d.stats());
        for i in 0..30 {
            put(&fs, &format!("/d/f{i}"), &pattern(i, 0, 40))
                .await
                .unwrap();
        }
        let s = fs.with_device(|d| d.stats()).since(&s0);
        assert_eq!(
            s.erases, 0,
            "30 small files cost {} erases: littlefs-rust-core is not patched",
            s.erases
        );
        // 30 creates and 30 commits of inline data, one program each.
        assert!(s.progs <= 70, "{s:?}");
        // The same across a remount: the block is recognised as appendable.
        let dev = fs.unmount();
        let fs = mount(dev, cfg(), Rc::new(NoClock));
        let s0 = fs.with_device(|d| d.stats());
        put(&fs, "/d/after-mount", b"x").await.unwrap();
        fs.remove("/d/f3").await.unwrap();
        fs.rename("/d/f4", "/d/renamed").await.unwrap();
        let s = fs.with_device(|d| d.stats()).since(&s0);
        assert_eq!(s.erases, 0, "{s:?}");
    });
}

/// Regression test for a littlefs-rust-core 0.1.0 defect (fixed in the
/// vendored copy): when a commit of a file with custom attributes split
/// its metadata block, the attribute was written under a wrong entry id,
/// i.e. the mtime was lost or landed on another file.
#[test]
fn mtime_survives_metadata_splits() {
    block_on(async {
        for (block_size, blocks, cache) in
            [(512u32, 256u32, 64u32), (256, 512, 32), (4096, 64, 256)]
        {
            let c = FlashConfig {
                cache_size: cache,
                read_size: cache.min(64),
                ..cfg()
            };
            let clock = TestClock::new(0);
            let fs = new_flash(block_size, blocks, c, clock.clone());
            fs.mkdir("/d").await.unwrap();
            let n = 120u64;
            // Insert in an order that makes the directory split in many places.
            for k in 0..n {
                let i = (k * 37) % n;
                clock.set(1_000_000 + i);
                let name = format!(
                    "/d/{}{i:03}",
                    if i.is_multiple_of(3) {
                        "a-longer-name-"
                    } else {
                        "f"
                    }
                );
                put(&fs, &name, &pattern(i, 0, (i as usize * 5) % 80))
                    .await
                    .unwrap();
                if k % 10 == 9 || k == n - 1 {
                    // Every file written so far has its own time.
                    let d = fs.opendir("/d").await.unwrap();
                    let mut seen = 0;
                    while let Some(e) = fs.readdir(d).await.unwrap() {
                        let i: u64 = e.name[e.name.len() - 3..].parse().unwrap();
                        assert_eq!(
                            e.meta.mtime,
                            1_000_000 + i,
                            "{block_size}: {} after {k} files",
                            e.name
                        );
                        seen += 1;
                    }
                    fs.close(d).await.unwrap();
                    assert_eq!(seen, k + 1);
                }
            }
            // Rewriting (the commit carries the attribute again) and long-lived handles.
            for i in (0..n).step_by(7) {
                clock.set(2_000_000 + i);
                let name = format!(
                    "/d/{}{i:03}",
                    if i % 3 == 0 { "a-longer-name-" } else { "f" }
                );
                let fh = fs
                    .open(&name, OpenFlags::WRITE | OpenFlags::APPEND)
                    .await
                    .unwrap();
                write_all(&fs, fh, b"more").await.unwrap();
                fs.sync(fh).await.unwrap();
                clock.set(3_000_000 + i);
                write_all(&fs, fh, &pattern(i, 0, 100)).await.unwrap();
                fs.close(fh).await.unwrap();
                assert_eq!(fs.stat(&name).await.unwrap().mtime, 3_000_000 + i);
            }
            for i in 0..n {
                let name = format!(
                    "/d/{}{i:03}",
                    if i % 3 == 0 { "a-longer-name-" } else { "f" }
                );
                let want = if i % 7 == 0 {
                    3_000_000 + i
                } else {
                    1_000_000 + i
                };
                assert_eq!(fs.stat(&name).await.unwrap().mtime, want, "{name}");
            }
            assert_clean(&fs.unmount());
        }
    });
}

/// Regression test for a littlefs behaviour (also in C littlefs 2.9): while
/// a rename across directories is half done on disk (power was cut between
/// its two commits) the entry that follows the source in its directory is
/// invisible to `stat`/`readdir` until the first *write* operation repairs
/// the move. `FlashFs` repairs at mount.
#[test]
fn interrupted_move_hides_nothing() {
    block_on(async {
        let fs = new_flash(4096, 32, cfg(), Rc::new(NoClock));
        fs.mkdir("/a").await.unwrap();
        fs.mkdir("/emptydir").await.unwrap();
        put(&fs, "/g", &pattern(2, 0, 5000)).await.unwrap();
        fs.mkdir("/keep").await.unwrap();
        put(&fs, "/keep/file", &pattern(1, 0, 700)).await.unwrap();
        fs.mkdir("/victim").await.unwrap();
        let base = fs.unmount();
        let mut half_done = 0;
        for k in 0..2 {
            for seed in 0..12 {
                let mut dev = base.clone();
                dev.cut_power_after(k, seed);
                let fs = mount(dev, cfg(), Rc::new(NoClock));
                assert_eq!(fs.rename("/g", "/a/g").await, Err(Error::Io));
                let mut dev = fs.unmount();
                dev.reboot();
                let fs = mount(dev, cfg(), Rc::new(NoClock));
                // First access after the reboot is a pure read.
                let root = ls(&fs, "/").await.unwrap();
                let moved = ls(&fs, "/a").await.unwrap() == ["g"];
                if moved {
                    assert_eq!(root, ["a/", "emptydir/", "keep/", "victim/"]);
                    half_done += 1;
                } else {
                    assert_eq!(root, ["a/", "emptydir/", "g", "keep/", "victim/"]);
                }
                assert_eq!(get(&fs, "/keep/file").await.unwrap(), pattern(1, 0, 700));
                let g = if moved { "/a/g" } else { "/g" };
                assert_eq!(get(&fs, g).await.unwrap(), pattern(2, 0, 5000));
                assert_clean(&fs.unmount());
            }
        }
        assert!(half_done > 0);
    });
}

/// Regression test for a littlefs defect (also in C littlefs 2.9): a rename
/// across directories notes "entry N is being moved" in RAM before its
/// first commit and does not take that back when the commit fails. The
/// next successful commit anywhere then writes the note to flash and the
/// source file, which was never moved, is deleted as an unfinished move.
/// `FlashFs` rolls the note back.
#[test]
fn failed_rename_keeps_the_source() {
    block_on(async {
        // 256-byte blocks: a 255-byte name cannot fit into a metadata
        // block, so the first commit of the rename fails with `NoSpace`.
        let c = FlashConfig {
            cache_size: 32,
            read_size: 16,
            ..cfg()
        };
        let fs = new_flash(256, 256, c, Rc::new(NoClock));
        fs.mkdir("/d").await.unwrap();
        put(&fs, "/top", &pattern(1, 0, 300)).await.unwrap();
        put(&fs, "/zzz", &pattern(2, 0, 30)).await.unwrap();
        let long = format!("/d/{}", "n".repeat(255));
        assert_eq!(fs.rename("/top", &long).await, Err(Error::NoSpace));
        assert_eq!(fs.mkdir(&long).await, Err(Error::NoSpace));
        assert_eq!(get(&fs, "/top").await.unwrap(), pattern(1, 0, 300));
        // Later commits, in the same and in other directories.
        fs.mkdir("/other").await.unwrap();
        put(&fs, "/d/file", b"x").await.unwrap();
        fs.remove("/zzz").await.unwrap();
        assert_eq!(ls(&fs, "/").await.unwrap(), ["d/", "other/", "top"]);
        assert_eq!(ls(&fs, "/d").await.unwrap(), ["file"]);
        assert_eq!(get(&fs, "/top").await.unwrap(), pattern(1, 0, 300));
        let dev = fs.unmount();
        assert_clean(&dev);
        let fs = mount(dev, c, Rc::new(NoClock));
        put(&fs, "/after", b"y").await.unwrap();
        assert_eq!(
            ls(&fs, "/").await.unwrap(),
            ["after", "d/", "other/", "top"]
        );
        assert_eq!(get(&fs, "/top").await.unwrap(), pattern(1, 0, 300));
        // The rename works with a name that fits.
        fs.rename("/top", "/d/moved").await.unwrap();
        assert_eq!(get(&fs, "/d/moved").await.unwrap(), pattern(1, 0, 300));
    });
}

/// A transient I/O error at any program/erase operation: the call that
/// hits it fails with `Io` (or the filesystem works around it), nothing
/// panics, the tree stays one of the states the interrupted operation may
/// leave, and the filesystem keeps working without a remount.
#[test]
fn transient_io_errors() {
    block_on(async {
        let script = vec![
            Op::mkdir("/d"),
            Op::write("/d/inline", pattern(1, 0, 100)),
            Op::write("/d/file", pattern(2, 0, 9000)),
            Op::append("/d/file", pattern(3, 0, 3000)),
            Op::write("/top", pattern(4, 0, 300)),
            Op::rename("/top", "/d/moved"),
            Op::Patch {
                path: "/d/file".into(),
                pos: 100,
                data: pattern(5, 0, 200),
            },
            Op::Truncate {
                path: "/d/file".into(),
                len: 5000,
            },
            Op::write("/d/inline", pattern(6, 0, 20)),
            Op::remove("/d/moved"),
            Op::mkdir("/e"),
            Op::rename("/d", "/e/d"),
            Op::remove("/e/d/inline"),
        ];
        // Count the mutations of an undisturbed run.
        let fs = new_flash(4096, 48, cfg(), Rc::new(NoClock));
        let mut model = Tree::new();
        let mut trace = Trace::default();
        for op in &script {
            run_op(&fs, &mut model, op, &mut trace).await.unwrap();
        }
        let total = fs.with_device(|d| d.mutations());
        let base = {
            let mut dev = RamNor::new(4096, 48);
            Flash::format(&mut dev, &cfg()).unwrap();
            dev
        };
        let first = base.mutations();
        let mut failures = 0;
        for k in 0..(total - first) {
            for kind in [FaultOp::Mutation, FaultOp::Read] {
                // Reads are far more numerous: spread the fault points.
                let at = if kind == FaultOp::Read { k * 13 } else { k };
                let fs = mount(base.clone(), cfg(), Rc::new(NoClock));
                fs.with_device(|d| d.fail_after(kind, at));
                let mut model = Tree::new();
                let mut trace = Trace::default();
                let mut i = 0;
                let mut guard = 0;
                while i < script.len() {
                    guard += 1;
                    assert!(guard < 100);
                    match run_op(&fs, &mut model, &script[i], &mut trace).await {
                        Ok(()) => i += 1,
                        Err(e) => {
                            failures += 1;
                            let ctx =
                                format!("{kind:?} fault {at}, step {i} ({})", script[i].summary());
                            assert_eq!(e, Error::Io, "{ctx}");
                            assert_eq!(fs.open_handles(), 0, "{ctx}");
                            // Still mounted, still consistent.
                            let actual = snapshot(&fs)
                                .await
                                .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                            let which = match_state(&actual, &trace, &ctx);
                            if trace.final_pushed && which == trace.allowed.len() - 1 && which > 0 {
                                i += 1;
                            }
                            model = actual;
                        }
                    }
                }
                // The fault may not have fired yet (fewer operations than `at`).
                fs.with_device(|d| d.clear_faults());
                let tree = snapshot(&fs).await.unwrap();
                assert!(
                    tree == model,
                    "{kind:?} fault {at}:\n{}",
                    diff(&tree, &model)
                );
                let dev = fs.unmount();
                assert_clean(&dev);
                // And the result is what a remount sees.
                let fs = mount(dev, cfg(), Rc::new(NoClock));
                assert!(snapshot(&fs).await.unwrap() == model);
            }
        }
        assert!(
            failures > (total - first) / 2,
            "only {failures} faults were noticed"
        );
    });
}

/// A device whose reads start failing for good: every call reports `Io`,
/// nothing panics or hangs, handles can be closed.
#[test]
fn dead_device() {
    block_on(async {
        let fs = new_flash(4096, 48, cfg(), Rc::new(NoClock));
        put(&fs, "/a", &pattern(1, 0, 9000)).await.unwrap();
        fs.mkdir("/d").await.unwrap();
        let fh = fs.open("/a", OpenFlags(3)).await.unwrap();
        let dir = fs.opendir("/").await.unwrap();
        fs.with_device(|d| d.cut_power_after(0, 1));
        // The next program kills it.
        assert_eq!(put(&fs, "/b", b"x").await, Err(Error::Io));
        assert!(fs.with_device(|d| d.power_lost()));
        let mut buf = [0u8; 5000];
        assert_eq!(fs.read(fh, &mut buf).await, Err(Error::Io));
        assert_eq!(fs.write(fh, &buf).await, Err(Error::Io));
        assert_eq!(fs.sync(fh).await, Err(Error::Io));
        assert_eq!(fs.stat("/d").await, Err(Error::Io));
        assert_eq!(fs.mkdir("/e").await, Err(Error::Io));
        assert_eq!(fs.remove("/a").await, Err(Error::Io));
        assert_eq!(fs.remove("/d").await, Err(Error::Io));
        assert_eq!(fs.rename("/d", "/f").await, Err(Error::Io));
        assert_eq!(fs.opendir("/d").await, Err(Error::Io));
        assert!(fs.statvfs().await.is_err());
        assert!(fs.gc().is_err());
        assert_eq!(fs.readdir(dir).await, Err(Error::Io));
        assert_eq!(fs.fstat(fh).await, Err(Error::Io));
        // Nothing uncommitted was lost with this handle, so its close is clean.
        fs.close(fh).await.unwrap();
        fs.close(dir).await.unwrap();
        assert_eq!(fs.open_handles(), 0);
        let mut dev = fs.unmount();
        dev.reboot();
        let fs = mount(dev, cfg(), Rc::new(NoClock));
        assert_eq!(get(&fs, "/a").await.unwrap(), pattern(1, 0, 9000));
    });
}

/// Blocks that fail to program or erase, or that silently store wrong
/// data: littlefs notices (it reads back what it programs) and moves on
/// to another block.
#[test]
fn bad_blocks_are_avoided() {
    block_on(async {
        for kind in [
            BadBlock::ProgError,
            BadBlock::EraseError,
            BadBlock::StuckBits,
        ] {
            let mut dev = RamNor::new(4096, 64);
            Flash::format(&mut dev, &cfg()).unwrap();
            // Every seventh block is bad (not the superblock pair, which cannot move).
            for b in (5..64).step_by(7) {
                dev.set_bad_block(b, Some(kind));
            }
            let fs = mount(dev, cfg(), Rc::new(NoClock));
            fs.mkdir("/d").await.unwrap();
            let mut model = Vec::new();
            let mut rng = Rng::new(3);
            for i in 0..60u64 {
                let path = format!("/d/f{}", i % 12);
                let data = pattern(i, 0, rng.range(0, 12_000));
                put(&fs, &path, &data)
                    .await
                    .unwrap_or_else(|e| panic!("{kind:?}: write {i}: {e:?}"));
                model.retain(|(p, _): &(String, Vec<u8>)| *p != path);
                model.push((path, data));
            }
            for (path, data) in &model {
                assert!(get(&fs, path).await.unwrap() == *data, "{kind:?}: {path}");
            }
            let dev = fs.unmount();
            assert_eq!(dev.stats().out_of_range, 0);
            assert_eq!(dev.stats().nor_violations, 0);
            if kind != BadBlock::StuckBits {
                assert!(
                    dev.stats().failed_ops > 0,
                    "{kind:?}: no bad block was ever hit"
                );
            }
            let fs = mount(dev, cfg(), Rc::new(NoClock));
            for (path, data) in &model {
                assert!(
                    get(&fs, path).await.unwrap() == *data,
                    "{kind:?}: {path} after remount"
                );
            }
        }
    });
}

/// `gc` compacts full metadata blocks and fills the allocator's lookahead,
/// taking that work away from the next writes.
#[test]
fn gc_does_the_housekeeping() {
    block_on(async {
        let fs = new_flash(4096, 256, cfg(), Rc::new(NoClock));
        for i in 0..40u64 {
            put(&fs, &format!("/f{i}"), &pattern(i, 0, 2000))
                .await
                .unwrap();
        }
        let before = snapshot(&fs).await.unwrap();
        let dev = fs.unmount();
        let fs = mount(dev, cfg(), Rc::new(NoClock));
        // First allocation after mount: littlefs walks the tree to find free blocks.
        let s0 = fs.with_device(|d| d.stats());
        fs.gc().unwrap();
        let gc = fs.with_device(|d| d.stats()).since(&s0);
        assert!(gc.reads > 40, "gc should have scanned the tree: {gc:?}");
        let s0 = fs.with_device(|d| d.stats());
        put(&fs, "/after-gc", &pattern(99, 0, 2000)).await.unwrap();
        let with_gc = fs.with_device(|d| d.stats()).since(&s0);
        // The same write without gc first.
        let dev = fs.unmount();
        let fs = mount(dev, cfg(), Rc::new(NoClock));
        let s0 = fs.with_device(|d| d.stats());
        put(&fs, "/no-gc", &pattern(98, 0, 2000)).await.unwrap();
        let without_gc = fs.with_device(|d| d.stats()).since(&s0);
        assert!(
            with_gc.reads < without_gc.reads,
            "gc did not help: {with_gc:?} vs {without_gc:?}"
        );
        fs.gc().unwrap();
        fs.gc().unwrap();
        fs.remove("/after-gc").await.unwrap();
        fs.remove("/no-gc").await.unwrap();
        assert!(snapshot(&fs).await.unwrap() == before);
        assert_clean(&fs.unmount());
    });
}

/// The mtime is an ordinary littlefs custom attribute (type 0x74, 4 bytes
/// little endian) next to the file's other metadata.
#[test]
fn mtime_attribute_format() {
    block_on(async {
        assert_eq!(ATTR_MTIME, b't');
        let clock = TestClock::new(0x6655_4433);
        let fs = new_flash(4096, 32, cfg(), clock);
        put(&fs, "/stamp", b"x").await.unwrap();
        let dev = fs.unmount();
        // Tag: type 0x300 + 0x74, id of the file, size 4; big endian, XORed
        // with the previous tag on disk - so look for the payload instead.
        let needle = 0x6655_4433u32.to_le_bytes();
        let found = dev.image().windows(4).filter(|w| *w == needle).count();
        assert!(found >= 1, "mtime payload not found in the image");
        // Times beyond 2106 are clamped, not wrapped.
        let fs = mount(dev, cfg(), Rc::new(NoClock));
        fs.set_mtime("/stamp", u64::MAX).await.unwrap();
        assert_eq!(fs.stat("/stamp").await.unwrap().mtime, u32::MAX as u64);
        fs.set_mtime("/", 77).await.unwrap();
        assert_eq!(fs.stat("/").await.unwrap().mtime, 77);
    });
}

/// `BlockDevice` errors map to the documented `vfs::Error`s.
#[test]
fn device_errors_map_to_io() {
    struct Broken(RamNor, bool);
    impl BlockDevice for Broken {
        fn block_size(&self) -> u32 {
            self.0.block_size()
        }
        fn block_count(&self) -> u32 {
            self.0.block_count()
        }
        fn read(&mut self, b: u32, o: u32, buf: &mut [u8]) -> Result<(), BlockError> {
            if self.1 {
                Err(BlockError::OutOfRange)
            } else {
                self.0.read(b, o, buf)
            }
        }
        fn write(&mut self, b: u32, o: u32, d: &[u8]) -> Result<(), BlockError> {
            self.0.write(b, o, d)
        }
        fn erase(&mut self, b: u32) -> Result<(), BlockError> {
            self.0.erase(b)
        }
    }
    block_on(async {
        let mut dev = Broken(RamNor::new(4096, 32), false);
        FlashFs::format(&mut dev, &cfg()).unwrap();
        let fs = match FlashFs::mount(dev, cfg(), Rc::new(NoClock)) {
            Ok(fs) => fs,
            Err(_) => panic!("mount"),
        };
        put(&fs, "/a", b"abc").await.unwrap();
        fs.with_device(|d| d.1 = true);
        assert_eq!(fs.stat("/a").await, Err(Error::Io));
        assert_eq!(fs.open("/a", OpenFlags::READ).await, Err(Error::Io));
        fs.with_device(|d| d.1 = false);
        assert_eq!(get(&fs, "/a").await.unwrap(), b"abc");
        // A device that fails at mount hands itself back.
        let mut dev = fs.unmount();
        dev.1 = true;
        match FlashFs::mount(dev, cfg(), Rc::new(NoClock)) {
            Err((Error::Io, dev)) => assert!(dev.1),
            _ => panic!("mount on a broken device"),
        }
    });
}

/// On-disk compatibility with the reference implementation, in both
/// directions. Needs the C tool `tests/c/lfs_check.c` (build instructions
/// in that file); without `STATIONFS_LFS_C_CHECK` this test does nothing.
#[test]
fn c_littlefs_cross_check() {
    let Some(tool) = std::env::var_os("STATIONFS_LFS_C_CHECK") else {
        eprintln!("c_littlefs_cross_check: STATIONFS_LFS_C_CHECK not set, skipped");
        return;
    };
    let c = cfg();
    let image = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("c_cross_check.img");
    let run = |cmd: &str| -> String {
        let out = std::process::Command::new(&tool)
            .arg(&image)
            .args([
                "4096",
                &c.cache_size.to_string(),
                &c.read_size.to_string(),
                &c.prog_size.to_string(),
            ])
            .args([
                &c.lookahead_size.to_string(),
                &c.block_cycles.to_string(),
                cmd,
            ])
            .output()
            .expect("run lfs_check");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success() && !text.contains("ERROR"),
            "lfs_check {cmd}: {text}"
        );
        text
    };
    // What C sees: path -> (size, fnv, mtime) or None for a directory.
    let c_listing = |text: &str| -> std::collections::BTreeMap<String, Option<(u64, u64, u64)>> {
        text.lines()
            .map(|l| {
                let mut tail = l.rsplitn(5, ' ');
                let last = tail.next().unwrap();
                if last == "d" {
                    (
                        tail.collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect::<Vec<_>>()
                            .join(" "),
                        None,
                    )
                } else {
                    let mtime = last.parse().unwrap();
                    let fnv = u64::from_str_radix(tail.next().unwrap(), 16).unwrap();
                    let size = tail.next().unwrap().parse().unwrap();
                    assert_eq!(tail.next(), Some("f"));
                    (tail.next().unwrap().to_string(), Some((size, fnv, mtime)))
                }
            })
            .collect()
    };
    async fn ours(fs: &Flash) -> std::collections::BTreeMap<String, Option<(u64, u64, u64)>> {
        let mut out = std::collections::BTreeMap::new();
        for (path, node) in snapshot(fs).await.unwrap() {
            let v = match node {
                Node::Dir => None,
                Node::File(d) => Some((
                    d.len() as u64,
                    fnv1a(&d, FNV_INIT),
                    fs.stat(&path).await.unwrap().mtime,
                )),
            };
            out.insert(path, v);
        }
        out
    }
    block_on(async {
        // 1. A tree written by FlashFs, with everything littlefs has:
        // inline and block files, directories that were split, renames,
        // removals, attributes, appended commits.
        let clock = TestClock::new(1_700_000_000);
        let fs = new_flash(4096, 256, c, clock.clone());
        fs.mkdir("/etc").await.unwrap();
        fs.mkdir("/data").await.unwrap();
        fs.mkdir("/data/deep").await.unwrap();
        for i in 0..150u64 {
            clock.set(1_700_000_000 + i);
            put(
                &fs,
                &format!("/data/item{i:03}"),
                &pattern(i, 0, (i as usize * 37) % 700),
            )
            .await
            .unwrap();
        }
        for i in (0..150u64).step_by(4) {
            fs.remove(&format!("/data/item{i:03}")).await.unwrap();
        }
        put(&fs, "/etc/config", &pattern(1, 0, 2000)).await.unwrap();
        put(&fs, "/data/deep/big", &pattern(2, 0, 150_000))
            .await
            .unwrap();
        fs.rename("/data/item001", "/etc/moved").await.unwrap();
        let fh = fs.open("/log", OpenFlags::CREATE_APPEND).await.unwrap();
        for i in 0..40 {
            write_all(&fs, fh, &pattern(i, 0, 100)).await.unwrap();
            fs.sync(fh).await.unwrap();
        }
        fs.close(fh).await.unwrap();
        fs.set_mtime("/etc/config", 42).await.unwrap();
        let mine = ours(&fs).await;
        let dev = fs.unmount();
        assert_clean(&dev);
        std::fs::write(&image, dev.image()).unwrap();

        // 2. C littlefs mounts it and sees exactly the same.
        let theirs = c_listing(&run("ls"));
        assert!(
            theirs == mine,
            "C littlefs reads our image differently:\n{theirs:#?}\nvs\n{mine:#?}"
        );

        // 3. C littlefs modifies it (creates, removes, renames, appends,
        // sets an attribute); it checks its own programs for NOR violations.
        run("mutate");
        let after_c = c_listing(&run("ls"));

        // 4. FlashFs mounts what C wrote and sees what C sees.
        let dev = RamNor::from_image(4096, std::fs::read(&image).unwrap()).unwrap();
        let fs = mount(dev, c, clock.clone());
        let mine = ours(&fs).await;
        assert!(
            mine == after_c,
            "we read the image written by C differently:\n{mine:#?}\nvs\n{after_c:#?}"
        );
        assert_eq!(fs.stat("/c-dir/large").await.unwrap().mtime, 1_234_567_890);
        assert_eq!(
            get(&fs, "/c-append").await.unwrap(),
            b"appended by C\n".repeat(30)
        );
        assert_eq!(get(&fs, "/etc/config").await.unwrap(), pattern(1, 0, 2000));

        // 5. ... carries on writing, and C still agrees.
        clock.set(1_800_000_000);
        for i in 0..60u64 {
            put(
                &fs,
                &format!("/c-dir/ours{i:02}"),
                &pattern(i, 5, (i as usize * 91) % 900),
            )
            .await
            .unwrap();
        }
        fs.rename("/c-dir/moved", "/data/back").await.unwrap();
        fs.remove("/c-append").await.unwrap();
        let fh = fs
            .open("/c-dir/large", OpenFlags::WRITE | OpenFlags::APPEND)
            .await
            .unwrap();
        write_all(&fs, fh, b"tail from rust").await.unwrap();
        fs.close(fh).await.unwrap();
        let mine = ours(&fs).await;
        let dev = fs.unmount();
        assert_clean(&dev);
        std::fs::write(&image, dev.image()).unwrap();
        let theirs = c_listing(&run("ls"));
        assert!(
            theirs == mine,
            "C littlefs disagrees after the second round"
        );
        println!(
            "c_littlefs_cross_check: {} entries verified in both directions",
            mine.len()
        );
    });
}
