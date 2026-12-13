//! Randomised tests of the flash backend.
//!
//! - `oracle_*`: long random operation sequences run on `FlashFs<RamNor>`
//!   and on `MemFs` side by side. Every result is compared, the complete
//!   trees are compared periodically and after every remount. The devices
//!   are small, so garbage collection, metadata compaction/relocation and
//!   `NoSpace` happen all the time. Running out of space is the one place
//!   where the two backends legitimately differ (MemFs gets a quota it
//!   never reaches); the harness then makes the oracle follow what the
//!   flash filesystem reported, which checks the documented `NoSpace`
//!   semantics (short writes, failed commits lose the uncommitted data,
//!   everything else is unchanged).
//! - `powercut_*`: random operations with the power cut at random
//!   program/erase operations. After each reboot the tree must be the
//!   state before or after the interrupted operation.
//! - `wear_*`: erase-count distribution after many rewrite cycles.
//!
//! `STATIONFS_FUZZ_ITERS=<factor>` scales the amount of work (default 1,
//! about 40 s for the whole file on a desktop); `STATIONFS_FUZZ_SEED=<n>`
//! changes the seeds. A failure prints the seed and the last operations;
//! `STATIONFS_FUZZ_ONLY=<seed>` reruns just that seed, with
//! `STATIONFS_FUZZ_TRACE=1` printing every operation as it happens and
//! `STATIONFS_FUZZ_PARANOID=1` comparing the whole tree after each one.

#[path = "flash_common/mod.rs"]
mod common;

use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use common::*;
use futures_executor::block_on;
use vfs::flashfs::FlashConfig;
use vfs::nor::{BlockDevice, RamNor};
use vfs::{Error, Fh, FileSystem, FileType, MemFs, NoClock, OpenFlags, SeekFrom};

#[derive(Clone, Copy, Debug)]
struct Geometry {
    block_size: u32,
    blocks: u32,
    cfg: FlashConfig,
}

fn geometries() -> Vec<Geometry> {
    let d = FlashConfig::default();
    vec![
        // The real thing, small.
        Geometry {
            block_size: 4096,
            blocks: 64,
            cfg: d,
        },
        Geometry {
            block_size: 4096,
            blocks: 160,
            cfg: FlashConfig {
                cache_size: 512,
                lookahead_size: 8,
                ..d
            },
        },
        // Aggressive wear levelling: metadata relocates every few
        // compactions. Small reads and programs, tiny lookahead window.
        Geometry {
            block_size: 4096,
            blocks: 96,
            cfg: FlashConfig {
                read_size: 4,
                prog_size: 4,
                block_cycles: 3,
                lookahead_size: 4,
                ..d
            },
        },
        // Small blocks: metadata blocks fill, compact and split constantly.
        Geometry {
            block_size: 512,
            blocks: 256,
            cfg: FlashConfig {
                cache_size: 64,
                read_size: 16,
                prog_size: 16,
                lookahead_size: 4,
                block_cycles: 5,
                ..d
            },
        },
        Geometry {
            block_size: 1024,
            blocks: 128,
            cfg: FlashConfig {
                cache_size: 128,
                read_size: 1,
                prog_size: 1,
                lookahead_size: 16,
                block_cycles: -1,
                ..d
            },
        },
        Geometry {
            block_size: 256,
            blocks: 512,
            cfg: FlashConfig {
                cache_size: 32,
                read_size: 4,
                prog_size: 4,
                lookahead_size: 64,
                block_cycles: 20,
                ..d
            },
        },
    ]
}

const NAMES: &[&str] = &[
    "a",
    "b",
    "c",
    "d",
    "file",
    "log.txt",
    "x.bin",
    "données",
    "n0",
    "n1",
    "n2",
    "n3",
    "a-rather-long-file-name-that-takes-some-room-in-the-metadata-block.dat",
];

fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

// ---------------------------------------------------------------------
// Oracle fuzz
// ---------------------------------------------------------------------

struct Held {
    path: String,
    ff: Fh,
    mf: Fh,
    flags: OpenFlags,
}

#[derive(Default, Debug, Clone, Copy)]
struct Counters {
    ops: u64,
    nospace_open: u64,
    nospace_write: u64,
    short_write: u64,
    nospace_commit: u64,
    nospace_other: u64,
    nospace_read: u64,
    busy: u64,
    remounts: u64,
    tree_compares: u64,
    skipped_compares: u64,
    reverted: u64,
    bytes_written: u64,
}

impl Counters {
    fn add(&mut self, o: &Counters) {
        self.ops += o.ops;
        self.nospace_open += o.nospace_open;
        self.nospace_write += o.nospace_write;
        self.short_write += o.short_write;
        self.nospace_commit += o.nospace_commit;
        self.nospace_other += o.nospace_other;
        self.nospace_read += o.nospace_read;
        self.busy += o.busy;
        self.remounts += o.remounts;
        self.tree_compares += o.tree_compares;
        self.skipped_compares += o.skipped_compares;
        self.reverted += o.reverted;
        self.bytes_written += o.bytes_written;
    }
}

struct World {
    flash: Option<Flash>,
    mem: MemFs,
    clock: Rc<TestClock>,
    geo: Geometry,
    rng: Rng,
    seed: u64,
    dirs: Vec<String>,
    files: Vec<String>,
    stale: bool,
    held: Vec<Held>,
    /// Per open path: number of harness handles and the committed
    /// (durable) content and mtime.
    open: BTreeMap<String, (usize, Vec<u8>, u64)>,
    max_file: usize,
    log: VecDeque<String>,
    trace: bool,
    n: Counters,
}

impl World {
    fn new(geo: Geometry, seed: u64) -> World {
        let clock = TestClock::new(1_000_000);
        let flash = new_flash(geo.block_size, geo.blocks, geo.cfg, clock.clone());
        let capacity = geo.block_size as usize * geo.blocks as usize;
        World {
            flash: Some(flash),
            mem: MemFs::with_clock(1 << 30, clock.clone()),
            clock,
            geo,
            rng: Rng::new(seed),
            seed,
            dirs: vec!["/".into()],
            files: Vec::new(),
            stale: false,
            held: Vec::new(),
            open: BTreeMap::new(),
            max_file: (capacity / 4).min(60_000),
            log: VecDeque::new(),
            trace: std::env::var_os("STATIONFS_FUZZ_TRACE").is_some(),
            n: Counters::default(),
        }
    }

    fn fs(&self) -> &Flash {
        self.flash.as_ref().expect("mounted")
    }

    fn note(&mut self, s: String) {
        if self.trace {
            // `STATIONFS_FUZZ_TRACE=1`: print as we go (for panics inside the filesystem).
            eprintln!("[{}] {s}", self.n.ops);
        }
        if self.log.len() >= 60 {
            self.log.pop_front();
        }
        self.log.push_back(s);
    }

    fn fail(&self, msg: &str) -> ! {
        let mut out = format!(
            "\noracle fuzz failure: {msg}\nseed {} geometry {:?}\nlast operations:\n",
            self.seed, self.geo
        );
        for l in &self.log {
            out.push_str("  ");
            out.push_str(l);
            out.push('\n');
        }
        panic!("{out}");
    }

    fn expect(&self, cond: bool, msg: impl FnOnce() -> String) {
        if !cond {
            self.fail(&msg());
        }
    }

    /// Rebuild the lists of existing directories and files from the oracle.
    async fn refresh(&mut self) {
        if !self.stale {
            return;
        }
        self.stale = false;
        self.dirs = vec!["/".into()];
        self.files.clear();
        let mut todo = vec![String::from("/")];
        while let Some(dir) = todo.pop() {
            let fh = self.mem.opendir(&dir).await.unwrap();
            while let Some(e) = self.mem.readdir(fh).await.unwrap() {
                let p = join(&dir, &e.name);
                if e.meta.is_dir() {
                    self.dirs.push(p.clone());
                    todo.push(p);
                } else {
                    self.files.push(p);
                }
            }
            self.mem.close(fh).await.unwrap();
        }
        self.dirs.sort();
        self.files.sort();
    }

    fn rand_name(&mut self) -> String {
        match self.rng.below(150) {
            0 => "L".repeat(255),
            1 => "X".repeat(256),
            2 => "Y".repeat(1500),
            _ => self.rng.pick(NAMES).to_string(),
        }
    }

    fn new_path(&mut self) -> String {
        let dir = self.rng.pick(&self.dirs).clone();
        let name = self.rand_name();
        join(&dir, &name)
    }

    fn some_file(&mut self) -> String {
        if self.files.is_empty() || self.rng.chance(1, 12) {
            self.new_path()
        } else {
            self.rng.pick(&self.files).clone()
        }
    }

    fn some_dir(&mut self) -> String {
        if self.rng.chance(1, 15) {
            self.new_path()
        } else {
            self.rng.pick(&self.dirs).clone()
        }
    }

    fn any_path(&mut self) -> String {
        match self.rng.below(10) {
            0..=3 => self.some_file(),
            4..=5 => self.some_dir(),
            6 if !self.files.is_empty() => {
                // A file used as a directory.
                let f = self.rng.pick(&self.files).clone();
                join(&f, "child")
            }
            _ => self.new_path(),
        }
    }

    /// The run alternates between phases that fill the device (large
    /// files, few removals) and phases that drain it.
    fn filling(&self) -> bool {
        (self.n.ops / 200).is_multiple_of(2)
    }

    fn rand_len(&mut self) -> usize {
        let large = if self.filling() { 5 } else { 1 };
        match self.rng.below(10 + large) {
            0 => 0,
            1..=4 => self.rng.range(1, 300),
            5..=7 => self.rng.range(300, 6000),
            _ => self.rng.range(6000, self.max_file),
        }
    }

    async fn mem_state(&self, path: &str) -> Option<(Vec<u8>, u64)> {
        match self.mem.stat(path).await {
            Ok(m) if m.is_file() => Some((get(&self.mem, path).await.unwrap(), m.mtime)),
            _ => None,
        }
    }

    // ---- dual primitives ------------------------------------------------

    async fn open2(&mut self, path: &str, flags: OpenFlags) -> Option<(Fh, Fh)> {
        // The durable state of the file before this open, if nobody has it open yet.
        let baseline = if self.open.contains_key(path) {
            None
        } else {
            Some(self.mem_state(path).await)
        };
        let rf = self.fs().open(path, flags).await;
        self.note(format!("open {path:?} flags {:#x} -> {rf:?}", flags.0));
        match rf {
            Err(Error::NoSpace) => {
                self.n.nospace_open += 1;
                self.expect(
                    flags.contains(OpenFlags::CREATE) || self.open.contains_key(path),
                    || "NoSpace from an open that creates nothing".into(),
                );
                None
            }
            Err(e) => {
                let rm = self.mem.open(path, flags).await;
                self.expect(rm == Err(e), || {
                    format!("open {path:?}: flash {e:?}, oracle {rm:?}")
                });
                None
            }
            Ok(ff) => {
                let fm = match self.mem.open(path, flags).await {
                    Ok(fm) => fm,
                    Err(e) => self.fail(&format!("open {path:?}: flash ok, oracle {e:?}")),
                };
                match self.open.get_mut(path) {
                    Some(entry) => entry.0 += 1,
                    None => {
                        // A file created by this open is durable as an empty file without a time.
                        let (data, mtime) = baseline.flatten().unwrap_or((Vec::new(), 0));
                        self.open.insert(path.to_string(), (1, data, mtime));
                    }
                }
                self.stale = true;
                Some((ff, fm))
            }
        }
    }

    async fn commit_point(&mut self, path: &str) {
        let (data, mtime) = self
            .mem_state(path)
            .await
            .expect("open file exists in the oracle");
        let entry = self.open.get_mut(path).expect("tracked");
        entry.1 = data;
        entry.2 = mtime;
    }

    async fn close2(&mut self, path: &str, ff: Fh, fm: Fh, flags: OpenFlags) {
        let r = self.fs().close(ff).await;
        self.note(format!("close {path:?} -> {r:?}"));
        self.mem.close(fm).await.unwrap();
        match r {
            Ok(()) => {
                if flags.writable() {
                    self.commit_point(path).await;
                }
            }
            Err(Error::NoSpace) => {
                self.n.nospace_commit += 1;
                self.expect(flags.writable(), || {
                    "close of a read-only handle failed".into()
                });
            }
            Err(e) => self.fail(&format!("close {path:?}: {e:?}")),
        }
        let entry = self.open.get_mut(path).expect("tracked");
        entry.0 -= 1;
        if entry.0 == 0 {
            // Fully closed: the flash file is at its last committed state.
            let (_, data, mtime) = self.open.remove(path).unwrap();
            let now = self.mem_state(path).await.expect("file exists");
            if now.0 != data || now.1 != mtime {
                self.n.reverted += 1;
                self.note(format!(
                    "  oracle reverts {path:?} to the committed {} bytes",
                    data.len()
                ));
                put(&self.mem, path, &data).await.unwrap();
                self.mem.set_mtime(path, mtime).await.unwrap();
            }
        }
    }

    async fn write2(&mut self, ff: Fh, fm: Fh, data: &[u8]) {
        let r = self.fs().write(ff, data).await;
        self.note(format!("  write {} bytes -> {r:?}", data.len()));
        match r {
            Ok(n) => {
                self.expect(n <= data.len() && (n > 0 || data.is_empty()), || {
                    format!("write returned {n}")
                });
                if n < data.len() {
                    self.n.short_write += 1;
                }
                self.n.bytes_written += n as u64;
                if let Err(e) = write_all(&self.mem, fm, &data[..n]).await {
                    self.fail(&format!("write: flash ok, oracle {e:?}"));
                }
            }
            Err(Error::NoSpace) => self.n.nospace_write += 1,
            Err(e) => {
                let rm = self.mem.write(fm, data).await;
                self.expect(rm == Err(e), || {
                    format!("write: flash {e:?}, oracle {rm:?}")
                });
            }
        }
    }

    async fn read2(&mut self, ff: Fh, fm: Fh, len: usize) {
        let mut a = vec![0u8; len];
        let mut b = vec![0u8; len];
        let r = self.fs().read(ff, &mut a).await;
        match r {
            Err(Error::NoSpace) => {
                // An overwrite in the middle of the file is pending and
                // there is no room to complete it (copy-on-write).
                self.note(format!("  read {len} -> NoSpace"));
                self.n.nospace_read += 1;
            }
            Err(e) => {
                let rm = self.mem.read(fm, &mut b).await;
                self.note(format!("  read {len} -> {e:?}"));
                self.expect(rm == Err(e), || format!("read: flash {e:?}, oracle {rm:?}"));
            }
            Ok(n) => {
                let rm = self.mem.read(fm, &mut b).await;
                self.note(format!("  read {len} -> {n}"));
                self.expect(rm == Ok(n), || {
                    format!("read {len}: flash {n}, oracle {rm:?}")
                });
                self.expect(a[..n] == b[..n], || format!("read {len}: data differs"));
            }
        }
    }

    async fn seek2(&mut self, ff: Fh, fm: Fh, pos: SeekFrom) {
        let r = self.fs().seek(ff, pos).await;
        let rm = self.mem.seek(fm, pos).await;
        self.note(format!("  seek {pos:?} -> {r:?}"));
        self.expect(r == rm, || {
            format!("seek {pos:?}: flash {r:?}, oracle {rm:?}")
        });
    }

    async fn truncate2(&mut self, ff: Fh, fm: Fh, len: u64) {
        let r = self.fs().truncate(ff, len).await;
        self.note(format!("  truncate {len} -> {r:?}"));
        match r {
            Err(Error::NoSpace) => self.n.nospace_other += 1,
            _ => {
                let rm = self.mem.truncate(fm, len).await;
                self.expect(r == rm, || {
                    format!("truncate {len}: flash {r:?}, oracle {rm:?}")
                });
            }
        }
    }

    async fn sync2(&mut self, path: &str, ff: Fh, fm: Fh, flags: OpenFlags) {
        let r = self.fs().sync(ff).await;
        self.note(format!("  sync -> {r:?}"));
        match r {
            Ok(()) => {
                self.mem.sync(fm).await.unwrap();
                if flags.writable() {
                    self.commit_point(path).await;
                }
            }
            Err(Error::NoSpace) => self.n.nospace_commit += 1,
            Err(e) => self.fail(&format!("sync: {e:?}")),
        }
    }

    async fn fstat2(&mut self, ff: Fh, fm: Fh) {
        let a = self.fs().fstat(ff).await;
        let b = self.mem.fstat(fm).await;
        self.expect(a == b, || format!("fstat: flash {a:?}, oracle {b:?}"));
    }

    /// Random I/O on an open pair of handles.
    async fn io(&mut self, path: &str, ff: Fh, fm: Fh, flags: OpenFlags, steps: usize) {
        for _ in 0..steps {
            let size = self.mem.fstat(fm).await.unwrap().size;
            match self.rng.below(12) {
                0..=3 => {
                    let len = self.rng.range(0, 3000);
                    let data = self.rng.bytes(len);
                    self.write2(ff, fm, &data).await;
                }
                4..=6 => {
                    let len = self.rng.range(0, 2500);
                    self.read2(ff, fm, len).await;
                }
                7..=8 => {
                    let pos = match self.rng.below(6) {
                        0 => SeekFrom::Start(0),
                        1 => SeekFrom::End(0),
                        2 => SeekFrom::End(-(self.rng.below(size as usize + 1) as i64)),
                        3 => SeekFrom::Current(self.rng.below(2000) as i64 - 1000),
                        4 => SeekFrom::Start(size + self.rng.below(600) as u64),
                        _ => SeekFrom::Start(self.rng.below(size as usize + 1) as u64),
                    };
                    self.seek2(ff, fm, pos).await;
                }
                9 => {
                    let len = match self.rng.below(4) {
                        0 => 0,
                        1 => size + self.rng.below(3000) as u64,
                        _ => self.rng.below(size as usize + 1) as u64,
                    };
                    self.truncate2(ff, fm, len).await;
                }
                10 => self.sync2(path, ff, fm, flags).await,
                _ => self.fstat2(ff, fm).await,
            }
        }
    }

    // ---- operations -----------------------------------------------------

    async fn op_write_file(&mut self) {
        let path = self.some_file();
        let flags = match self.rng.below(10) {
            0..=5 => OpenFlags::CREATE_TRUNC,
            6 => OpenFlags::WRITE | OpenFlags::CREATE,
            7 => OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCL,
            _ => OpenFlags::CREATE_APPEND,
        };
        let Some((ff, fm)) = self.open2(&path, flags).await else {
            return;
        };
        let len = self.rand_len();
        let data = self.rng.bytes(len);
        let mut done = 0;
        while done < len {
            let n = self.rng.range(1, 3000).min(len - done);
            let before = self.n.nospace_write + self.n.short_write;
            self.write2(ff, fm, &data[done..done + n]).await;
            if self.n.nospace_write + self.n.short_write != before {
                break;
            }
            done += n;
            if self.rng.chance(1, 40) {
                self.sync2(&path, ff, fm, flags).await;
            }
        }
        self.close2(&path, ff, fm, flags).await;
    }

    async fn op_modify_file(&mut self) {
        let path = self.some_file();
        let flags = match self.rng.below(6) {
            0 => OpenFlags::WRITE,
            1 => OpenFlags(1 | 2) | OpenFlags::APPEND,
            2 => OpenFlags(1 | 2) | OpenFlags::TRUNCATE,
            _ => OpenFlags(1 | 2),
        };
        let Some((ff, fm)) = self.open2(&path, flags).await else {
            return;
        };
        let steps = self.rng.range(1, 8);
        self.io(&path, ff, fm, flags, steps).await;
        self.close2(&path, ff, fm, flags).await;
    }

    async fn op_read_file(&mut self) {
        let path = self.any_path();
        let Some((ff, fm)) = self.open2(&path, OpenFlags::READ).await else {
            return;
        };
        for _ in 0..self.rng.range(1, 6) {
            if self.rng.chance(1, 2) {
                let size = self.mem.fstat(fm).await.unwrap().size as usize;
                let pos = self.rng.below(size + 10) as u64;
                self.seek2(ff, fm, SeekFrom::Start(pos)).await;
            }
            let len = self.rng.range(0, 5000);
            self.read2(ff, fm, len).await;
        }
        // A read-only handle cannot write.
        if self.rng.chance(1, 10) {
            self.write2(ff, fm, b"no").await;
            self.truncate2(ff, fm, 0).await;
        }
        self.close2(&path, ff, fm, OpenFlags::READ).await;
    }

    async fn op_stat(&mut self) {
        let path = self.any_path();
        let a = self.fs().stat(&path).await;
        let b = self.mem.stat(&path).await;
        let same = match (&a, &b) {
            (Ok(x), Ok(y)) => {
                x.kind == y.kind && x.size == y.size && (x.is_dir() || x.mtime == y.mtime)
            }
            (Err(x), Err(y)) => x == y,
            _ => false,
        };
        self.note(format!("stat {path:?} -> {a:?}"));
        self.expect(same, || format!("stat {path:?}: flash {a:?}, oracle {b:?}"));
    }

    async fn listing(
        fs: &dyn FileSystem,
        dir: &str,
    ) -> Result<Vec<(String, bool, u64, u64)>, Error> {
        let fh = fs.opendir(dir).await?;
        let mut out = Vec::new();
        let r = loop {
            match fs.readdir(fh).await {
                Ok(None) => break Ok(()),
                Ok(Some(e)) => {
                    let file = e.meta.kind == FileType::File;
                    out.push((
                        e.name,
                        file,
                        e.meta.size,
                        if file { e.meta.mtime } else { 0 },
                    ));
                }
                Err(e) => break Err(e),
            }
        };
        fs.close(fh).await?;
        r?;
        out.sort();
        Ok(out)
    }

    async fn op_readdir(&mut self) {
        let dir = if self.rng.chance(1, 10) {
            self.any_path()
        } else {
            self.some_dir()
        };
        let a = World::listing(self.fs(), &dir).await;
        let b = World::listing(&self.mem, &dir).await;
        self.note(format!(
            "readdir {dir:?} -> {:?}",
            a.as_ref().map(|v| v.len())
        ));
        self.expect(a == b, || {
            format!("readdir {dir:?}:\n flash  {a:?}\n oracle {b:?}")
        });
    }

    async fn op_mkdir(&mut self) {
        let path = self.any_path();
        let r = self.fs().mkdir(&path).await;
        self.note(format!("mkdir {path:?} -> {r:?}"));
        match r {
            Err(Error::NoSpace) => self.n.nospace_other += 1,
            _ => {
                let rm = self.mem.mkdir(&path).await;
                self.expect(r == rm, || {
                    format!("mkdir {path:?}: flash {r:?}, oracle {rm:?}")
                });
                self.stale = true;
            }
        }
    }

    async fn op_remove(&mut self) {
        let path = self.any_path();
        let r = self.fs().remove(&path).await;
        self.note(format!("remove {path:?} -> {r:?}"));
        match r {
            Err(Error::NoSpace) => self.n.nospace_other += 1,
            Err(Error::Busy) if path != "/" => {
                self.n.busy += 1;
                self.expect(self.open.contains_key(&path), || {
                    format!("remove {path:?}: Busy but not open")
                });
            }
            _ => {
                self.expect(!self.open.contains_key(&path), || {
                    format!("remove of open {path:?}: {r:?}")
                });
                let rm = self.mem.remove(&path).await;
                self.expect(r == rm, || {
                    format!("remove {path:?}: flash {r:?}, oracle {rm:?}")
                });
                self.stale = true;
            }
        }
    }

    async fn op_rename(&mut self) {
        let from = self.any_path();
        let to = if self.rng.chance(1, 20) {
            from.clone()
        } else {
            self.any_path()
        };
        let r = self.fs().rename(&from, &to).await;
        self.note(format!("rename {from:?} -> {to:?} -> {r:?}"));
        match r {
            Err(Error::NoSpace) => self.n.nospace_other += 1,
            Err(Error::Busy) if from != "/" => {
                self.n.busy += 1;
                self.expect(
                    self.open.contains_key(&from) || self.open.contains_key(&to),
                    || format!("rename {from:?} -> {to:?}: Busy but neither is open"),
                );
            }
            _ => {
                let rm = self.mem.rename(&from, &to).await;
                self.expect(r == rm, || {
                    format!("rename {from:?} -> {to:?}: flash {r:?}, oracle {rm:?}")
                });
                if r.is_ok() && from != to {
                    // Open files below a renamed directory moved with it.
                    let sub = format!("{from}/");
                    for h in self.held.iter_mut() {
                        if let Some(rest) = h.path.strip_prefix(&sub) {
                            h.path = format!("{to}/{rest}");
                        }
                    }
                    let keys: Vec<String> = self
                        .open
                        .keys()
                        .filter(|k| k.starts_with(&sub))
                        .cloned()
                        .collect();
                    for k in keys {
                        let v = self.open.remove(&k).unwrap();
                        self.open.insert(format!("{to}/{}", &k[sub.len()..]), v);
                    }
                }
                self.stale = true;
            }
        }
    }

    async fn op_set_mtime(&mut self) {
        let path = self.any_path();
        let t = self.rng.below(2_000_000_000) as u64;
        let r = self.fs().set_mtime(&path, t).await;
        self.note(format!("set_mtime {path:?} {t} -> {r:?}"));
        match r {
            Err(Error::NoSpace) => self.n.nospace_other += 1,
            _ => {
                let rm = self.mem.set_mtime(&path, t).await;
                self.expect(r == rm, || {
                    format!("set_mtime {path:?}: flash {r:?}, oracle {rm:?}")
                });
                if r.is_ok() {
                    if let Some(entry) = self.open.get_mut(&path) {
                        // The attribute is committed on its own.
                        entry.2 = t;
                    }
                }
            }
        }
    }

    async fn op_hold(&mut self) {
        if self.held.len() >= 5 {
            return self.op_release().await;
        }
        let path = self.some_file();
        let flags = match self.rng.below(8) {
            0..=1 => OpenFlags::READ,
            2 => OpenFlags::CREATE_TRUNC | OpenFlags::READ,
            3 => OpenFlags::CREATE_APPEND | OpenFlags::READ,
            4 => OpenFlags::WRITE,
            _ => OpenFlags(1 | 2) | OpenFlags::CREATE,
        };
        if let Some((ff, mf)) = self.open2(&path, flags).await {
            self.held.push(Held {
                path,
                ff,
                mf,
                flags,
            });
        }
    }

    async fn op_held_io(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let i = self.rng.below(self.held.len());
        let (path, ff, mf, flags) = {
            let h = &self.held[i];
            (h.path.clone(), h.ff, h.mf, h.flags)
        };
        self.note(format!("held i/o on {path:?}"));
        let steps = self.rng.range(1, 5);
        self.io(&path, ff, mf, flags, steps).await;
    }

    async fn op_release(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let i = self.rng.below(self.held.len());
        let h = self.held.swap_remove(i);
        self.close2(&h.path, h.ff, h.mf, h.flags).await;
    }

    async fn compare_trees(&mut self, must: bool) {
        let a = snapshot(self.fs()).await;
        let a = match a {
            Ok(t) => t,
            Err(Error::NoSpace) if !must => {
                // A held file with a pending overwrite cannot be read right now.
                self.n.skipped_compares += 1;
                return;
            }
            Err(e) => self.fail(&format!("reading the flash tree: {e:?}")),
        };
        let b = snapshot(&self.mem).await.unwrap();
        self.n.tree_compares += 1;
        self.expect(a == b, || {
            format!("trees differ (left flash, right oracle):\n{}", diff(&a, &b))
        });
        // The modification times of all files agree as well.
        for (path, node) in &a {
            if *node != Node::Dir {
                let x = self.fs().stat(path).await.unwrap().mtime;
                let y = self.mem.stat(path).await.unwrap().mtime;
                self.expect(x == y, || {
                    format!("mtime of {path:?}: flash {x}, oracle {y}")
                });
            }
        }
    }

    async fn op_remount(&mut self) {
        while let Some(h) = self.held.pop() {
            self.close2(&h.path, h.ff, h.mf, h.flags).await;
        }
        self.expect(self.open.is_empty(), || "open table not empty".into());
        let fs = self.flash.take().unwrap();
        self.expect(fs.open_handles() == 0 && fs.open_files() == 0, || {
            "flash handle leak".into()
        });
        let dev = fs.unmount();
        assert_clean(&dev);
        self.flash = Some(mount(dev, self.geo.cfg, self.clock.clone()));
        self.note("remount".into());
        self.n.remounts += 1;
        self.compare_trees(true).await;
    }

    async fn op_misc(&mut self) {
        match self.rng.below(3) {
            0 => {
                let r = self.fs().gc();
                self.note(format!("gc -> {r:?}"));
                self.expect(matches!(r, Ok(()) | Err(Error::NoSpace)), || {
                    format!("gc: {r:?}")
                });
            }
            1 => {
                let st = self.fs().statvfs().await.unwrap();
                let total = self.geo.block_size as u64 * self.geo.blocks as u64;
                self.expect(st.total_bytes == total && st.free_bytes <= total, || {
                    format!("statvfs {st:?}")
                });
            }
            _ => self.compare_trees(false).await,
        }
    }

    async fn step(&mut self) {
        self.clock.set(self.clock.0.get() + 1);
        self.refresh().await;
        self.n.ops += 1;
        // Remove more when there are many files, and in the draining phases.
        let crowded = self.files.len() > 40;
        let filling = self.filling();
        match self.rng.below(100) {
            0..=21 => self.op_write_file().await,
            22..=31 => self.op_modify_file().await,
            32..=39 => self.op_read_file().await,
            40..=45 => self.op_stat().await,
            46..=50 => self.op_readdir().await,
            51..=56 => self.op_mkdir().await,
            57..=62 => self.op_remove().await,
            63..=69 if filling => self.op_write_file().await,
            63..=69 => self.op_remove().await,
            70..=77 => self.op_rename().await,
            78..=79 => self.op_set_mtime().await,
            80..=84 => self.op_hold().await,
            85..=91 => self.op_held_io().await,
            92..=94 => self.op_release().await,
            95 => self.op_remount().await,
            96..=97 if crowded => self.op_remove().await,
            _ => self.op_misc().await,
        }
        if std::env::var_os("STATIONFS_FUZZ_PARANOID").is_some() {
            // Debugging aid: compare everything after every operation.
            self.compare_trees(false).await;
        }
    }
}

fn run_oracle(geo: Geometry, seed: u64, ops: usize) -> Counters {
    block_on(async {
        let mut w = World::new(geo, seed);
        if w.trace {
            eprintln!("=== oracle seed {seed}");
        }
        for _ in 0..ops {
            w.step().await;
        }
        w.op_remount().await;
        let dev = w.flash.take().unwrap().unmount();
        assert_clean(&dev);
        w.n
    })
}

/// `STATIONFS_FUZZ_ONLY=<seed>` runs just the seed a failure report named.
fn only_seed() -> Option<u64> {
    std::env::var("STATIONFS_FUZZ_ONLY")
        .ok()
        .and_then(|v| v.parse().ok())
}

fn oracle_runs(geo_index: usize, seeds: usize, ops: usize) {
    let geo = geometries()[geo_index];
    let mut total = Counters::default();
    for s in 0..scale(seeds) {
        let seed = base_seed() * 1_000_003 + (geo_index as u64) * 10_007 + s as u64;
        if only_seed().is_some_and(|only| only != seed) {
            continue;
        }
        total.add(&run_oracle(geo, seed, ops));
    }
    println!(
        "oracle geometry {geo_index} ({}x{}): {total:?}",
        geo.block_size, geo.blocks
    );
    assert!(total.tree_compares > 0 || only_seed().is_some());
}

#[test]
fn oracle_4k_small() {
    oracle_runs(0, 8, 1500);
}

#[test]
fn oracle_4k_big_cache() {
    oracle_runs(1, 6, 1500);
}

#[test]
fn oracle_4k_relocating() {
    oracle_runs(2, 6, 1500);
}

#[test]
fn oracle_512_blocks() {
    oracle_runs(3, 8, 1500);
}

#[test]
fn oracle_1k_blocks_bytewise() {
    oracle_runs(4, 8, 1500);
}

#[test]
fn oracle_256_blocks() {
    oracle_runs(5, 8, 1500);
}

// ---------------------------------------------------------------------
// Power-cut fuzz
// ---------------------------------------------------------------------

#[derive(Default, Debug, Clone, Copy)]
struct CutCounters {
    ops: u64,
    cuts: u64,
    before: u64,
    after: u64,
    intermediate: u64,
    clean_remounts: u64,
    /// Programs on top of the remains of a torn program (see `NorStats`).
    torn_overwrites: u64,
}

fn model_dirs(model: &Tree) -> Vec<String> {
    let mut v = vec![String::from("/")];
    v.extend(
        model
            .iter()
            .filter(|(_, n)| **n == Node::Dir)
            .map(|(k, _)| k.clone()),
    );
    v
}

fn model_files(model: &Tree) -> Vec<String> {
    model
        .iter()
        .filter(|(_, n)| **n != Node::Dir)
        .map(|(k, _)| k.clone())
        .collect()
}

/// A random operation that is applicable to `model`.
fn random_op(rng: &mut Rng, model: &Tree, max_file: usize) -> Op {
    let dirs = model_dirs(model);
    let files = model_files(model);
    for _ in 0..50 {
        let new_path = join(rng.pick(&dirs), rng.pick(NAMES));
        let len = match rng.below(10) {
            0 => 0,
            1..=5 => rng.range(1, 300),
            6..=8 => rng.range(300, 5000),
            _ => rng.range(5000, max_file),
        };
        let crowded = files.len() > 25;
        let op = match rng.below(if crowded { 26 } else { 20 }) {
            0..=5 => Op::Write {
                path: if files.is_empty() || rng.chance(1, 2) {
                    new_path
                } else {
                    rng.pick(&files).clone()
                },
                mode: if rng.chance(1, 4) {
                    WMode::Append
                } else {
                    WMode::Replace
                },
                data: rng.bytes(len),
                chunk: rng.range(1, 4000),
                sync_every: if rng.chance(1, 5) {
                    rng.range(100, 3000)
                } else {
                    0
                },
            },
            6..=7 if !files.is_empty() => {
                let path = rng.pick(&files).clone();
                let size = match &model[&path] {
                    Node::File(d) => d.len(),
                    Node::Dir => 0,
                };
                let n = rng.range(1, 2500);
                Op::Patch {
                    path,
                    pos: rng.below(size + 100) as u64,
                    data: rng.bytes(n),
                }
            }
            8 if !files.is_empty() => {
                let path = rng.pick(&files).clone();
                let size = match &model[&path] {
                    Node::File(d) => d.len(),
                    Node::Dir => 0,
                };
                Op::Truncate {
                    path,
                    len: rng.below(size + size / 2 + 50) as u64,
                }
            }
            9..=10 => Op::Mkdir { path: new_path },
            11..=14 => {
                let from = if rng.chance(1, 3) {
                    rng.pick(&dirs).clone()
                } else if files.is_empty() {
                    continue;
                } else {
                    rng.pick(&files).clone()
                };
                let to = match rng.below(3) {
                    0 if !files.is_empty() => rng.pick(&files).clone(),
                    1 => rng.pick(&dirs).clone(),
                    _ => new_path,
                };
                Op::Rename { from, to }
            }
            _ => {
                let path = if rng.chance(1, 4) {
                    rng.pick(&dirs).clone()
                } else if files.is_empty() {
                    continue;
                } else {
                    rng.pick(&files).clone()
                };
                Op::Remove { path }
            }
        };
        let root_involved = match &op {
            Op::Remove { path } => path == "/",
            Op::Rename { from, to } => from == "/" || to == "/",
            _ => false,
        };
        if !root_involved && applicable(model, &op) {
            return op;
        }
    }
    Op::Write {
        path: "/fallback".into(),
        mode: WMode::Replace,
        data: rng.bytes(10),
        chunk: 10,
        sync_every: 0,
    }
}

fn run_powercut(geo: Geometry, seed: u64, cycles: usize) -> CutCounters {
    block_on(async {
        let mut n = CutCounters::default();
        let mut rng = Rng::new(seed ^ 0xABCD_EF01);
        let mut dev = RamNor::new(geo.block_size, geo.blocks);
        Flash::format(&mut dev, &geo.cfg).unwrap();
        let mut model = Tree::new();
        let max_file = (geo.block_size as usize * geo.blocks as usize / 6).min(40_000);
        let mut history: VecDeque<String> = VecDeque::new();
        for cycle in 0..cycles {
            // Mostly cut soon; sometimes right after the reboot, where the
            // recovery of the previous cut is still going on.
            let after = match rng.below(10) {
                0..=2 => rng.below(4),
                3..=7 => rng.below(60),
                _ => rng.below(600),
            } as u64;
            dev.cut_power_after(after, seed.wrapping_add(cycle as u64));
            let fs = match Flash::mount(dev, geo.cfg, Rc::new(NoClock)) {
                Ok(fs) => fs,
                Err((e, _)) => {
                    panic!("seed {seed} cycle {cycle}: mount failed: {e:?}\n{history:#?}")
                }
            };
            let mut trace = Trace::default();
            trace.allowed.push(model.clone());
            let mut cut = false;
            for _ in 0..40 {
                let op = random_op(&mut rng, &model, max_file);
                if history.len() >= 30 {
                    history.pop_front();
                }
                history.push_back(format!("cycle {cycle}: {}", op.summary()));
                if let Some(dir) = std::env::var_os("STATIONFS_FUZZ_DUMP") {
                    // Debugging aid: the image before every operation and
                    // how many program/erase operations it has left.
                    let (image, left) =
                        fs.with_device(|d| (d.image().to_vec(), d.power_cut_pending()));
                    let dir = std::path::Path::new(&dir);
                    std::fs::write(dir.join("before-op.img"), image).unwrap();
                    std::fs::write(
                        dir.join("before-op.txt"),
                        format!("cycle {cycle}\n{}\ncut after {left:?}\n", op.summary()),
                    )
                    .unwrap();
                }
                n.ops += 1;
                match run_op(&fs, &mut model, &op, &mut trace).await {
                    Ok(()) => {}
                    Err(e) => {
                        assert!(
                            fs.with_device(|d| d.power_lost()),
                            "seed {seed} cycle {cycle}: {} failed without a power cut: {e:?}\n{history:#?}",
                            op.summary()
                        );
                        cut = true;
                        break;
                    }
                }
            }
            if !cut && fs.with_device(|d| d.power_lost()) {
                // The cut hit an operation that reported `NoSpace`-like
                // success paths, or the mount-time recovery: nothing of
                // the last operation is known to be durable or not.
                cut = true;
                trace.allowed.clear();
                trace.allowed.push(model.clone());
            }
            let ctx = format!("seed {seed} geometry {geo:?} cycle {cycle}\n{history:#?}");
            dev = fs.unmount();
            assert_clean(&dev);
            if let Some(dir) = std::env::var_os("STATIONFS_FUZZ_DUMP") {
                std::fs::write(
                    std::path::Path::new(&dir).join("after-cut.img"),
                    dev.image(),
                )
                .unwrap();
            }
            if cut {
                n.cuts += 1;
                dev.reboot();
            } else {
                dev.cancel_power_cut();
                n.clean_remounts += 1;
                trace.allowed.clear();
                trace.allowed.push(model.clone());
            }
            // Look at the result with a filesystem that cannot be cut.
            let fs = match Flash::mount(dev, geo.cfg, Rc::new(NoClock)) {
                Ok(fs) => fs,
                Err((e, _)) => panic!("mount after power loss failed: {e:?}\n{ctx}"),
            };
            let actual = match snapshot(&fs).await {
                Ok(t) => t,
                Err(e) => panic!("reading the tree after power loss failed: {e:?}\n{ctx}"),
            };
            let which = match_state(&actual, &trace, &ctx);
            if cut {
                if which == 0 {
                    n.before += 1;
                } else if trace.final_pushed && which == trace.allowed.len() - 1 {
                    n.after += 1;
                } else {
                    n.intermediate += 1;
                }
            }
            model = actual;
            dev = fs.unmount();
            assert_clean(&dev);
        }
        n.torn_overwrites = dev.stats().torn_overwrites;
        n
    })
}

fn powercut_runs(geo_index: usize, seeds: usize, cycles: usize) {
    let geo = geometries()[geo_index];
    let mut total = CutCounters::default();
    for s in 0..scale(seeds) {
        let seed = base_seed() * 7_000_003 + (geo_index as u64) * 30_011 + s as u64;
        if only_seed().is_some_and(|only| only != seed) {
            continue;
        }
        let n = run_powercut(geo, seed, cycles);
        total.ops += n.ops;
        total.cuts += n.cuts;
        total.before += n.before;
        total.after += n.after;
        total.intermediate += n.intermediate;
        total.clean_remounts += n.clean_remounts;
        total.torn_overwrites += n.torn_overwrites;
    }
    println!(
        "powercut geometry {geo_index} ({}x{}): {total:?}",
        geo.block_size, geo.blocks
    );
    assert!(
        only_seed().is_some()
            || (total.cuts > 0 && total.before > 0 && total.after + total.intermediate > 0)
    );
}

#[test]
fn powercut_4k_small() {
    powercut_runs(0, 6, 150);
}

#[test]
fn powercut_4k_relocating() {
    powercut_runs(2, 6, 150);
}

#[test]
fn powercut_512_blocks() {
    powercut_runs(3, 6, 150);
}

#[test]
fn powercut_1k_blocks_bytewise() {
    powercut_runs(4, 6, 150);
}

#[test]
fn powercut_256_blocks() {
    powercut_runs(5, 6, 150);
}

/// Seeds that once failed (found by long runs), kept as fixed cases:
///
/// - oracle 1050091 (256-byte blocks): a rename to a name that cannot fit
///   into a metadata block failed after littlefs had already noted the
///   move in a block it then never linked; the source file was deleted
///   by the "repair" (`FlashFs` now rereads the global state from flash
///   after a failed commit).
/// - oracle 1040114: a commit of an open file wrote a stale mtime over
///   the one `set_mtime` had just stored.
/// - powercut 7060037 (4 KiB blocks, `block_cycles` 3): a rename across
///   directories on a full filesystem, destination directory due for
///   wear-levelling relocation, power cut between the two commits: the
///   file existed under both names afterwards. A defect of littlefs
///   itself (reproduced with C littlefs 2.9), fixed in the vendored copy.
/// - oracle 3050068 (256-byte blocks) and 3030030 (512-byte blocks): two
///   assertions inside littlefs (a dirty program cache after a failed
///   split; a missing parent pointer when a relocation deletes the last
///   entry of a metadata block). Both are in lfs.c as well and fixed in
///   the vendored copy.
#[test]
fn regression_seeds() {
    let g = geometries();
    run_oracle(g[5], 1_050_091, 1500);
    run_oracle(g[4], 1_040_114, 1500);
    run_oracle(g[5], 3_050_068, 1500);
    run_oracle(g[3], 3_030_030, 1500);
    run_powercut(g[2], 7_060_037, 150);
}

// ---------------------------------------------------------------------
// Wear
// ---------------------------------------------------------------------

/// Rewrite files for many cycles on a small device and look at the erase
/// counters (wear statistics of `RamNor`).
///
/// littlefs levels wear *dynamically*: file data is copy-on-write and new
/// blocks are handed out round-robin, metadata blocks are moved to fresh
/// blocks every `block_cycles` compactions. Blocks under data that never
/// changes are not rotated (no static wear levelling).
#[test]
fn wear_levelling_spreads_erases() {
    block_on(async {
        let blocks = 64u32;
        let static_blocks = 16usize;
        let mut lines = Vec::new();

        // Workload A: what the station does. A config file rewritten in
        // place, a state file replaced via rename, a log that grows and is
        // rotated; a quarter of the device holds data that never changes.
        let cycles = scale(1500);
        for block_cycles in [-1, 500] {
            let cfg = FlashConfig {
                block_cycles,
                ..FlashConfig::default()
            };
            let fs = new_flash(4096, blocks, cfg, Rc::new(NoClock));
            put(&fs, "/static.bin", &pattern(1, 0, static_blocks * 4000))
                .await
                .unwrap();
            fs.mkdir("/etc").await.unwrap();
            let mut rng = Rng::new(42);
            let mut log_len = 0usize;
            for i in 0..cycles as u64 {
                put(&fs, "/etc/config", &pattern(i, 0, rng.range(1500, 2500)))
                    .await
                    .unwrap();
                if i % 3 == 0 {
                    put(&fs, "/etc/state.tmp", &pattern(i, 7, rng.range(10, 200)))
                        .await
                        .unwrap();
                    fs.rename("/etc/state.tmp", "/etc/state").await.unwrap();
                }
                let fh = fs.open("/log", OpenFlags::CREATE_APPEND).await.unwrap();
                let line = pattern(i, 3, rng.range(40, 120));
                write_all(&fs, fh, &line).await.unwrap();
                fs.close(fh).await.unwrap();
                log_len += line.len();
                if log_len > 30_000 {
                    fs.rename("/log", "/log.old").await.unwrap();
                    log_len = 0;
                }
            }
            assert_eq!(
                get(&fs, "/static.bin").await.unwrap(),
                pattern(1, 0, static_blocks * 4000)
            );
            let dev = fs.unmount();
            assert_clean(&dev);
            let line = wear_line("mixed", block_cycles, cycles, &dev);
            // Everything that is not pinned by the static file took part ...
            let w = dev.wear();
            assert!(w.untouched as usize <= static_blocks + 2, "{line}");
            // ... and evenly: no block is far ahead of the others.
            let (_, _, max, mean) = worn(&dev);
            assert!((max as f64) < 3.0 * mean + 20.0, "uneven wear: {line}");
            lines.push(line);
        }

        // Workload B: metadata only. One small (inline) file rewritten over
        // and over: every rewrite is a commit to the same metadata pair,
        // which is compacted (one erase) whenever it is full.
        let cycles = scale(30_000);
        let mut max_by_cycles = Vec::new();
        for block_cycles in [-1, 500, 50] {
            let cfg = FlashConfig {
                block_cycles,
                ..FlashConfig::default()
            };
            let fs = new_flash(4096, blocks, cfg, Rc::new(NoClock));
            fs.mkdir("/etc").await.unwrap();
            for i in 0..cycles as u64 {
                put(&fs, "/etc/counter", &pattern(i, 0, 60)).await.unwrap();
            }
            let dev = fs.unmount();
            assert_clean(&dev);
            let (touched, _, max, _) = worn(&dev);
            lines.push(wear_line("metadata only", block_cycles, cycles, &dev));
            max_by_cycles.push((block_cycles, touched, max, dev.stats().erases));
        }
        for line in &lines {
            println!("wear: {line}");
        }
        let (_, touched_off, max_off, _) = max_by_cycles[0];
        let (_, touched_50, max_50, erases_50) = max_by_cycles[2];
        // Without wear levelling two blocks take all the erases; with it
        // the pair moves on every 50 compactions.
        assert!(
            touched_off <= 6,
            "block_cycles -1 touched {touched_off} blocks"
        );
        if erases_50 > 400 {
            assert!(
                touched_50 >= 12,
                "block_cycles 50: only {touched_50} blocks took part"
            );
            assert!(
                max_50 * 3 < max_off,
                "block_cycles 50 did not reduce the peak: {max_50} vs {max_off}"
            );
        }
    });
}

/// (blocks erased at least once, min, max, mean) over the erased blocks.
fn worn(dev: &RamNor) -> (usize, u32, u32, f64) {
    let used: Vec<u32> = dev
        .erase_counts()
        .iter()
        .copied()
        .filter(|&c| c > 0)
        .collect();
    let sum: f64 = used.iter().map(|&c| c as f64).sum();
    (
        used.len(),
        used.iter().copied().min().unwrap_or(0),
        used.iter().copied().max().unwrap_or(0),
        sum / used.len().max(1) as f64,
    )
}

fn wear_line(workload: &str, block_cycles: i32, cycles: usize, dev: &RamNor) -> String {
    let w = dev.wear();
    let (touched, min, max, mean) = worn(dev);
    format!(
        "{workload:<13} block_cycles {block_cycles:>4}: {cycles} cycles, {} erases; all {} blocks: min {} max {} mean {:.1}; \
         {touched} blocks erased at least once: min {min} max {max} mean {mean:.1}",
        dev.stats().erases,
        dev.block_count(),
        w.min,
        w.max,
        w.mean,
    )
}

/// The simulator's own accounting, as used by all the tests above.
#[test]
fn simulator_counts_what_the_filesystem_does() {
    block_on(async {
        let fs = new_flash(4096, 32, FlashConfig::default(), Rc::new(NoClock));
        let s0 = fs.with_device(|d| d.stats());
        put(&fs, "/f", &pattern(1, 0, 10_000)).await.unwrap();
        let s1 = fs.with_device(|d| d.stats()).since(&s0);
        // 10000 bytes of data are programmed at least once, in 3 blocks that were erased first.
        assert!(s1.prog_bytes >= 10_000 && s1.erases >= 3, "{s1:?}");
        assert_eq!(get(&fs, "/f").await.unwrap().len(), 10_000);
        let dev = fs.unmount();
        assert_eq!(dev.block_count(), 32);
        assert_clean(&dev);
    });
}
