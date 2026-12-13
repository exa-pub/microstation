//! Helpers shared by the backend test suites.
#![allow(dead_code)]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;

#[cfg(feature = "flash")]
use vfs::flashfs::{FlashConfig, FlashFs};
use vfs::nor::RamNor;
use vfs::{Clock, Error, FileSystem, FileType, OpenFlags};

/// Small deterministic PRNG (splitmix64).
#[derive(Clone)]
pub struct Rng(pub u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x1234_5678_9ABC_DEF1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in `0..n` (`0` for `n == 0`).
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
    /// Uniform in `lo..=hi`.
    pub fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }
    /// True with probability `num / den`.
    pub fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(len);
        while v.len() < len {
            let x = self.next().to_le_bytes();
            let n = (len - v.len()).min(8);
            v.extend_from_slice(&x[..n]);
        }
        v
    }
}

/// Byte `i` of the deterministic test pattern `tag`.
pub fn pattern_byte(tag: u64, i: u64) -> u8 {
    let x = (i / 251)
        .wrapping_mul(0x9E37_79B9)
        .wrapping_add(tag.wrapping_mul(0x85EB_CA6B));
    ((x >> 7) as u8) ^ (i % 251) as u8
}

pub fn pattern(tag: u64, offset: u64, len: usize) -> Vec<u8> {
    (0..len as u64)
        .map(|i| pattern_byte(tag, offset + i))
        .collect()
}

pub fn fnv1a(data: &[u8], mut h: u64) -> u64 {
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}
pub const FNV_INIT: u64 = 0xCBF2_9CE4_8422_2325;

/// A clock the test sets.
pub struct TestClock(pub Cell<u64>);

impl TestClock {
    pub fn new(t: u64) -> Rc<TestClock> {
        Rc::new(TestClock(Cell::new(t)))
    }
    pub fn set(&self, t: u64) {
        self.0.set(t)
    }
}

impl Clock for TestClock {
    fn unix_time(&self) -> u64 {
        self.0.get()
    }
}

#[cfg(feature = "flash")]
pub type Flash = FlashFs<RamNor>;

/// Format a fresh simulated flash and mount it.
#[cfg(feature = "flash")]
pub fn new_flash(block_size: u32, blocks: u32, cfg: FlashConfig, clock: Rc<dyn Clock>) -> Flash {
    let mut dev = RamNor::new(block_size, blocks);
    Flash::format(&mut dev, &cfg).expect("format");
    mount(dev, cfg, clock)
}

#[cfg(feature = "flash")]
pub fn mount(dev: RamNor, cfg: FlashConfig, clock: Rc<dyn Clock>) -> Flash {
    match Flash::mount(dev, cfg, clock) {
        Ok(fs) => fs,
        Err((e, _)) => panic!("mount failed: {e:?}"),
    }
}

/// Assert that the simulated flash never saw an illegal access.
pub fn assert_clean(dev: &RamNor) {
    let s = dev.stats();
    assert_eq!(s.nor_violations, 0, "NOR violations: {s:?}");
    assert_eq!(s.out_of_range, 0, "out-of-range accesses: {s:?}");
}

pub async fn write_all(
    fs: &dyn FileSystem,
    fh: vfs::Fh,
    mut data: &[u8],
) -> Result<(), Error> {
    while !data.is_empty() {
        let n = fs.write(fh, data).await?;
        assert!(
            n > 0 && n <= data.len(),
            "write returned {n} for {} bytes",
            data.len()
        );
        data = &data[n..];
    }
    Ok(())
}

/// Create/replace `path` with `data`.
pub async fn put(fs: &dyn FileSystem, path: &str, data: &[u8]) -> Result<(), Error> {
    let fh = fs.open(path, OpenFlags::CREATE_TRUNC).await?;
    let r = write_all(fs, fh, data).await;
    let c = fs.close(fh).await;
    r.and(c)
}

/// Read up to `buf.len()` bytes, looping over short reads.
pub async fn read_full(
    fs: &dyn FileSystem,
    fh: vfs::Fh,
    buf: &mut [u8],
) -> Result<usize, Error> {
    let mut n = 0;
    while n < buf.len() {
        let k = fs.read(fh, &mut buf[n..]).await?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// Read the whole file in `chunk`-byte reads.
pub async fn get_chunked(fs: &dyn FileSystem, path: &str, chunk: usize) -> Result<Vec<u8>, Error> {
    let fh = fs.open(path, OpenFlags::READ).await?;
    let mut out = Vec::new();
    let mut buf = vec![0u8; chunk.max(1)];
    let r = loop {
        match fs.read(fh, &mut buf).await {
            Ok(0) => break Ok(()),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => break Err(e),
        }
    };
    let c = fs.close(fh).await;
    r.and(c).map(|()| out)
}

pub async fn get(fs: &dyn FileSystem, path: &str) -> Result<Vec<u8>, Error> {
    get_chunked(fs, path, 997).await
}

/// Sorted names (with a trailing `/` for directories) of `dir`.
pub async fn ls(fs: &dyn FileSystem, dir: &str) -> Result<Vec<String>, Error> {
    let fh = fs.opendir(dir).await?;
    let mut out = Vec::new();
    let r = loop {
        match fs.readdir(fh).await {
            Ok(None) => break Ok(()),
            Ok(Some(e)) => {
                assert!(e.name != "." && e.name != ".." && !e.name.is_empty());
                out.push(if e.meta.is_dir() {
                    format!("{}/", e.name)
                } else {
                    e.name
                });
            }
            Err(e) => break Err(e),
        }
    };
    let c = fs.close(fh).await;
    out.sort();
    r.and(c).map(|()| out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Dir,
    File(Vec<u8>),
}

/// The complete content of a filesystem: path -> node (the root is not listed).
pub type Tree = BTreeMap<String, Node>;

/// Walk the whole tree, reading every file completely. Checks on the way
/// that `readdir`, `stat` and the data agree with each other.
pub async fn snapshot(fs: &dyn FileSystem) -> Result<Tree, Error> {
    let mut tree = Tree::new();
    let mut todo = vec![String::from("/")];
    while let Some(dir) = todo.pop() {
        let fh = fs.opendir(&dir).await?;
        let mut entries = Vec::new();
        let r = loop {
            match fs.readdir(fh).await {
                Ok(None) => break Ok(()),
                Ok(Some(e)) => entries.push(e),
                Err(e) => break Err(e),
            }
        };
        fs.close(fh).await?;
        r?;
        for e in entries {
            let path = if dir == "/" {
                format!("/{}", e.name)
            } else {
                format!("{dir}/{}", e.name)
            };
            let st = fs.stat(&path).await?;
            assert_eq!(
                st.kind, e.meta.kind,
                "{path}: stat and readdir disagree on the type"
            );
            match e.meta.kind {
                FileType::Dir => {
                    assert!(
                        tree.insert(path.clone(), Node::Dir).is_none(),
                        "{path} listed twice"
                    );
                    todo.push(path);
                }
                _ => {
                    let data = get(fs, &path).await?;
                    assert_eq!(st.size, data.len() as u64, "{path}: stat size");
                    assert_eq!(e.meta.size, data.len() as u64, "{path}: readdir size");
                    assert_eq!(
                        st.mtime, e.meta.mtime,
                        "{path}: stat and readdir disagree on mtime"
                    );
                    assert!(
                        tree.insert(path.clone(), Node::File(data)).is_none(),
                        "{path} listed twice"
                    );
                }
            }
        }
    }
    Ok(tree)
}

/// A readable summary of the difference between two trees.
pub fn diff(a: &Tree, b: &Tree) -> String {
    let mut out = String::new();
    for (k, v) in a {
        match (v, b.get(k)) {
            (_, None) => out.push_str(&format!("  only left: {k} {}\n", describe(v))),
            (x, Some(y)) if x != y => out.push_str(&format!(
                "  differs: {k}: {} vs {}\n",
                describe(x),
                describe(y)
            )),
            _ => {}
        }
    }
    for (k, v) in b {
        if !a.contains_key(k) {
            out.push_str(&format!("  only right: {k} {}\n", describe(v)));
        }
    }
    out
}

pub fn describe(n: &Node) -> String {
    match n {
        Node::Dir => "dir".into(),
        Node::File(d) => format!("file[{} bytes, fnv {:016x}]", d.len(), fnv1a(d, FNV_INIT)),
    }
}

/// Number of iterations/seeds for the randomised tests: `default`, scaled
/// by the environment variable `STATIONFS_FUZZ_ITERS` (a multiplier).
pub fn scale(default: usize) -> usize {
    match std::env::var("STATIONFS_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
    {
        Some(m) if m > 0.0 => ((default as f64 * m).ceil() as usize).max(1),
        _ => default,
    }
}

/// Base seed for the randomised tests (`STATIONFS_FUZZ_SEED`, default 1).
pub fn base_seed() -> u64 {
    std::env::var("STATIONFS_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

// ---------------------------------------------------------------------
// Model-driven operations for the power-loss tests.
//
// An `Op` is one application-level unit of work that ends with a commit
// (`close`, or the call itself for mkdir/remove/rename). `run_op` executes
// it on the flash filesystem and keeps a `Tree` model in step. While it
// runs it records every state the *durable* filesystem may legitimately be
// in if power is cut right now.
// ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WMode {
    /// `CREATE | TRUNCATE`: replace the content.
    Replace,
    /// `CREATE | APPEND`.
    Append,
}

#[derive(Clone, Debug)]
pub enum Op {
    /// Open, write `data` in `chunk`-byte writes, syncing every
    /// `sync_every` bytes (0 = never), close.
    Write {
        path: String,
        mode: WMode,
        data: Vec<u8>,
        chunk: usize,
        sync_every: usize,
    },
    /// Open an existing file read-write, write `data` at `pos`, close.
    Patch {
        path: String,
        pos: u64,
        data: Vec<u8>,
    },
    /// Open an existing file, set its length, close.
    Truncate {
        path: String,
        len: u64,
    },
    Mkdir {
        path: String,
    },
    Remove {
        path: String,
    },
    Rename {
        from: String,
        to: String,
    },
}

impl Op {
    pub fn write(path: &str, data: Vec<u8>) -> Op {
        Op::Write {
            path: path.into(),
            mode: WMode::Replace,
            data,
            chunk: 700,
            sync_every: 0,
        }
    }
    pub fn append(path: &str, data: Vec<u8>) -> Op {
        Op::Write {
            path: path.into(),
            mode: WMode::Append,
            data,
            chunk: 700,
            sync_every: 0,
        }
    }
    pub fn mkdir(path: &str) -> Op {
        Op::Mkdir { path: path.into() }
    }
    pub fn remove(path: &str) -> Op {
        Op::Remove { path: path.into() }
    }
    pub fn rename(from: &str, to: &str) -> Op {
        Op::Rename {
            from: from.into(),
            to: to.into(),
        }
    }
    pub fn summary(&self) -> String {
        match self {
            Op::Write {
                path,
                mode,
                data,
                chunk,
                sync_every,
            } => {
                format!(
                    "write {path} {mode:?} {} bytes chunk {chunk} sync {sync_every}",
                    data.len()
                )
            }
            Op::Patch { path, pos, data } => format!("patch {path} @{pos} {} bytes", data.len()),
            Op::Truncate { path, len } => format!("truncate {path} to {len}"),
            Op::Mkdir { path } => format!("mkdir {path}"),
            Op::Remove { path } => format!("remove {path}"),
            Op::Rename { from, to } => format!("rename {from} -> {to}"),
        }
    }
}

/// What `run_op` learned about the durable state while running.
#[derive(Default)]
pub struct Trace {
    /// States the filesystem may be in after a power cut at this point.
    /// The first is the state before the operation.
    pub allowed: Vec<Tree>,
    /// The last entry of `allowed` is the state after the *completed*
    /// operation (its final commit was started).
    pub final_pushed: bool,
}

/// The model after a rename of `from` to `to` (which replaces a file or
/// an empty directory).
pub fn model_rename(model: &Tree, from: &str, to: &str) -> Tree {
    let mut out = Tree::new();
    let sub = format!("{from}/");
    for (k, v) in model {
        if k == to {
            continue;
        }
        if k == from {
            out.insert(to.to_string(), v.clone());
        } else if let Some(rest) = k.strip_prefix(&sub) {
            out.insert(format!("{to}/{rest}"), v.clone());
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

fn with_file(model: &Tree, path: &str, data: &[u8]) -> Tree {
    let mut t = model.clone();
    t.insert(path.to_string(), Node::File(data.to_vec()));
    t
}

/// Run `op` on `fs`, updating `model` to the durable state.
///
/// Running out of space is a normal outcome (the model follows what the
/// filesystem accepted). Any other error is returned (the handle, if one
/// is open, is released first): after a simulated power cut or an injected
/// fault that is `Error::Io`, and `trace` then tells which states are
/// acceptable. `model` is not meaningful after an error.
pub async fn run_op(
    fs: &dyn FileSystem,
    model: &mut Tree,
    op: &Op,
    trace: &mut Trace,
) -> Result<(), Error> {
    trace.allowed.clear();
    trace.allowed.push(model.clone());
    trace.final_pushed = false;
    if !applicable(model, op) {
        // After a recovery the tree may not be what a fixed script
        // expects (e.g. a file that did not fit was never created).
        return Ok(());
    }
    match op {
        Op::Write {
            path,
            mode,
            data,
            chunk,
            sync_every,
        } => {
            let existed = model.contains_key(path);
            let flags = match mode {
                WMode::Replace => OpenFlags::CREATE_TRUNC,
                WMode::Append => OpenFlags::CREATE_APPEND,
            };
            if !existed {
                // Creating the file is a commit of its own.
                trace.allowed.push(with_file(model, path, b""));
            }
            let fh = match fs.open(path, flags).await {
                Ok(fh) => fh,
                Err(Error::NoSpace) => return Ok(()),
                Err(e) => return Err(e), // no handle yet
            };
            if !existed {
                *model = with_file(model, path, b"");
            }
            let mut pending = match (mode, model.get(path)) {
                (WMode::Append, Some(Node::File(old))) => old.clone(),
                _ => Vec::new(),
            };
            let mut done = 0;
            let mut since_sync = 0;
            let mut full = false;
            while done < data.len() && !full {
                let n = (*chunk).max(1).min(data.len() - done);
                match fs.write(fh, &data[done..done + n]).await {
                    Ok(k) => {
                        assert!(k > 0 && k <= n);
                        pending.extend_from_slice(&data[done..done + k]);
                        done += k;
                        since_sync += k;
                    }
                    Err(Error::NoSpace) => full = true,
                    Err(e) => {
                        fs.release(fh);
                        return Err(e);
                    }
                }
                if *sync_every > 0 && since_sync >= *sync_every && !full {
                    since_sync = 0;
                    trace.allowed.push(with_file(model, path, &pending));
                    match fs.sync(fh).await {
                        Ok(()) => *model = with_file(model, path, &pending),
                        Err(Error::NoSpace) => {
                            trace.allowed.pop();
                        }
                        Err(e) => {
                            fs.release(fh);
                            return Err(e);
                        }
                    }
                }
            }
            trace.allowed.push(with_file(model, path, &pending));
            trace.final_pushed = true;
            match fs.close(fh).await {
                Ok(()) => *model = with_file(model, path, &pending),
                Err(Error::NoSpace) => {}
                Err(e) => {
                    fs.release(fh);
                    return Err(e);
                }
            }
        }
        Op::Patch { path, pos, data } => {
            let Some(Node::File(old)) = model.get(path) else {
                unreachable!()
            };
            let mut pending = old.clone();
            let fh = fs.open(path, OpenFlags(1 | 2)).await?;
            fs.seek(fh, vfs::SeekFrom::Start(*pos)).await?;
            let mut done = 0;
            while done < data.len() {
                match fs.write(fh, &data[done..]).await {
                    Ok(k) => {
                        assert!(k > 0);
                        let at = *pos as usize + done;
                        if pending.len() < at + k {
                            pending.resize(at + k, 0);
                        }
                        pending[at..at + k].copy_from_slice(&data[done..done + k]);
                        done += k;
                    }
                    Err(Error::NoSpace) => break,
                    Err(e) => {
                        fs.release(fh);
                        return Err(e);
                    }
                }
            }
            trace.allowed.push(with_file(model, path, &pending));
            trace.final_pushed = true;
            match fs.close(fh).await {
                Ok(()) => *model = with_file(model, path, &pending),
                Err(Error::NoSpace) => {}
                Err(e) => {
                    fs.release(fh);
                    return Err(e);
                }
            }
        }
        Op::Truncate { path, len } => {
            let Some(Node::File(old)) = model.get(path) else {
                unreachable!()
            };
            let mut pending = old.clone();
            let fh = fs.open(path, OpenFlags(1 | 2)).await?;
            match fs.truncate(fh, *len).await {
                Ok(()) => pending.resize(*len as usize, 0),
                Err(Error::NoSpace) => {}
                Err(e) => {
                    fs.release(fh);
                    return Err(e);
                }
            }
            trace.allowed.push(with_file(model, path, &pending));
            trace.final_pushed = true;
            match fs.close(fh).await {
                Ok(()) => *model = with_file(model, path, &pending),
                Err(Error::NoSpace) => {}
                Err(e) => {
                    fs.release(fh);
                    return Err(e);
                }
            }
        }
        Op::Mkdir { path } => {
            let mut after = model.clone();
            after.insert(path.clone(), Node::Dir);
            trace.allowed.push(after.clone());
            trace.final_pushed = true;
            match fs.mkdir(path).await {
                Ok(()) => *model = after,
                Err(Error::NoSpace) => {}
                Err(e) => return Err(e),
            }
        }
        Op::Remove { path } => {
            let mut after = model.clone();
            after.remove(path);
            trace.allowed.push(after.clone());
            trace.final_pushed = true;
            match fs.remove(path).await {
                Ok(()) => *model = after,
                Err(Error::NoSpace) => {}
                Err(e) => return Err(e),
            }
        }
        Op::Rename { from, to } => {
            let after = model_rename(model, from, to);
            trace.allowed.push(after.clone());
            trace.final_pushed = true;
            match fs.rename(from, to).await {
                Ok(()) => *model = after,
                Err(Error::NoSpace) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

fn parent_is_dir(model: &Tree, path: &str) -> bool {
    match path.rfind('/') {
        Some(0) | None => true,
        Some(i) => model.get(&path[..i]) == Some(&Node::Dir),
    }
}

fn has_children(model: &Tree, path: &str) -> bool {
    let sub = format!("{path}/");
    model
        .range(sub.clone()..)
        .next()
        .is_some_and(|(k, _)| k.starts_with(&sub))
}

/// Whether `op` is expected to succeed on `model` (apart from `NoSpace`).
pub fn applicable(model: &Tree, op: &Op) -> bool {
    let is_file = |p: &str| matches!(model.get(p), Some(Node::File(_)));
    match op {
        Op::Write { path, .. } => parent_is_dir(model, path) && model.get(path) != Some(&Node::Dir),
        Op::Patch { path, .. } | Op::Truncate { path, .. } => is_file(path),
        Op::Mkdir { path } => parent_is_dir(model, path) && !model.contains_key(path),
        Op::Remove { path } => model.contains_key(path) && !has_children(model, path),
        Op::Rename { from, to } => {
            let Some(src) = model.get(from) else {
                return false;
            };
            if from == to || to.starts_with(&format!("{from}/")) || !parent_is_dir(model, to) {
                return false;
            }
            match (src, model.get(to)) {
                (_, None) => true,
                (Node::File(_), Some(Node::File(_))) => true,
                (Node::Dir, Some(Node::Dir)) => !has_children(model, to),
                _ => false,
            }
        }
    }
}

/// After a reboot: find which of the allowed states the filesystem is in.
/// Panics with a description if it is in none of them.
pub fn match_state(actual: &Tree, trace: &Trace, context: &str) -> usize {
    match trace.allowed.iter().rposition(|t| t == actual) {
        Some(i) => i,
        None => {
            let mut msg = format!(
                "{context}: state after power loss matches none of the {} allowed states\n",
                trace.allowed.len()
            );
            for (i, t) in trace.allowed.iter().enumerate() {
                msg.push_str(&format!(" versus allowed[{i}]:\n{}", diff(actual, t)));
            }
            panic!("{msg}");
        }
    }
}
