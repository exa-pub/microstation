//! `MemFs`: a RAM filesystem with a byte quota. Used for `/tmp` and as the
//! reference implementation ("oracle") in tests.
//!
//! File data lives in chunks of at most [`CHUNK`] bytes, so a growing file
//! never needs one large contiguous allocation.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ops::Bound;

use async_trait::async_trait;

use crate::{
    Clock, DirEntry, Error, Fh, FileSystem, FileType, FsStats, HandleTable, Metadata, NoClock,
    OpenFlags, Result, SeekFrom,
};

/// Size of one data chunk.
pub const CHUNK: usize = 1024;
/// Bytes charged against the quota per file or directory, on top of its name and data.
pub const NODE_OVERHEAD: usize = 48;
const MAX_NAME: usize = 255;
const MAX_HANDLES: usize = 64;
const ROOT: u32 = 0;

struct Blob {
    chunks: Vec<Vec<u8>>,
    len: usize,
}

impl Blob {
    const fn new() -> Blob {
        Blob {
            chunks: Vec::new(),
            len: 0,
        }
    }

    /// Allocated bytes (what the quota is charged).
    fn charged(&self) -> usize {
        self.chunks.iter().map(|c| c.capacity()).sum()
    }

    /// Bytes that must be newly allocated to hold `new_len` bytes.
    fn growth_for(&self, new_len: usize) -> usize {
        if new_len <= self.len {
            return 0;
        }
        let full_before = self.chunks.len().saturating_sub(1) * CHUNK
            + self.chunks.last().map_or(0, |c| c.capacity());
        let full_chunks = new_len / CHUNK;
        let tail = new_len % CHUNK;
        let after = full_chunks * CHUNK + tail;
        after.saturating_sub(full_before)
    }

    /// Grow to `new_len` bytes, zero-filled.
    fn extend_to(&mut self, new_len: usize) {
        while self.len < new_len {
            let in_last = self.len % CHUNK;
            if in_last == 0 && self.chunks.len() * CHUNK == self.len {
                self.chunks.push(Vec::new());
            }
            let last = self.chunks.last_mut().expect("chunk");
            let want = (new_len - self.len).min(CHUNK - in_last);
            if last.capacity() < in_last + want {
                last.reserve_exact(in_last + want - last.len());
            }
            last.resize(in_last + want, 0);
            self.len += want;
        }
    }

    fn truncate(&mut self, new_len: usize) {
        if new_len >= self.len {
            return;
        }
        let keep_chunks = new_len.div_ceil(CHUNK);
        self.chunks.truncate(keep_chunks);
        if let Some(last) = self.chunks.last_mut() {
            let tail = new_len - (keep_chunks - 1) * CHUNK;
            last.truncate(tail);
            last.shrink_to_fit();
        }
        self.chunks.shrink_to_fit();
        self.len = new_len;
    }

    fn read_at(&self, pos: usize, buf: &mut [u8]) -> usize {
        if pos >= self.len {
            return 0;
        }
        let n = buf.len().min(self.len - pos);
        let mut done = 0;
        while done < n {
            let p = pos + done;
            let chunk = &self.chunks[p / CHUNK];
            let off = p % CHUNK;
            let k = (n - done).min(chunk.len() - off);
            buf[done..done + k].copy_from_slice(&chunk[off..off + k]);
            done += k;
        }
        n
    }

    /// Overwrite `data` at `pos`; the blob must already be long enough.
    fn write_at(&mut self, pos: usize, data: &[u8]) {
        let mut done = 0;
        while done < data.len() {
            let p = pos + done;
            let chunk = &mut self.chunks[p / CHUNK];
            let off = p % CHUNK;
            let k = (data.len() - done).min(chunk.len() - off);
            chunk[off..off + k].copy_from_slice(&data[done..done + k]);
            done += k;
        }
    }
}

enum NodeKind {
    File(Blob),
    Dir(BTreeMap<String, u32>),
}

struct Node {
    kind: NodeKind,
    mtime: u64,
    /// Number of open handles.
    opens: u32,
    /// False once removed from its directory (the node lives on while open).
    linked: bool,
}

struct Handle {
    node: u32,
    pos: u64,
    flags: OpenFlags,
    is_dir: bool,
    /// Directory iteration: the last name returned.
    last: Option<String>,
}

struct Inner {
    nodes: Vec<Option<Node>>,
    handles: HandleTable<Handle>,
    used: usize,
    quota: usize,
}

/// RAM filesystem. See the module docs.
pub struct MemFs {
    inner: RefCell<Inner>,
    clock: Rc<dyn Clock>,
}

impl MemFs {
    /// A filesystem that may hold up to `quota` bytes (data, names and a
    /// small per-node overhead).
    pub fn new(quota: usize) -> MemFs {
        MemFs::with_clock(quota, Rc::new(NoClock))
    }

    pub fn with_clock(quota: usize, clock: Rc<dyn Clock>) -> MemFs {
        let root = Node {
            kind: NodeKind::Dir(BTreeMap::new()),
            mtime: clock.unix_time(),
            opens: 0,
            linked: true,
        };
        MemFs {
            inner: RefCell::new(Inner {
                nodes: alloc::vec![Some(root)],
                handles: HandleTable::new(MAX_HANDLES),
                used: 0,
                quota,
            }),
            clock,
        }
    }

    /// Bytes currently charged against the quota.
    pub fn used_bytes(&self) -> usize {
        self.inner.borrow().used
    }

    /// Number of open handles (for leak checks in tests).
    pub fn open_handles(&self) -> usize {
        self.inner.borrow().handles.len()
    }
}

fn split_parent(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        Err(Error::Invalid)
    } else if name.len() > MAX_NAME {
        Err(Error::NameTooLong)
    } else {
        Ok(())
    }
}

impl Inner {
    fn node(&self, id: u32) -> &Node {
        self.nodes[id as usize].as_ref().expect("live node")
    }

    fn node_mut(&mut self, id: u32) -> &mut Node {
        self.nodes[id as usize].as_mut().expect("live node")
    }

    fn lookup(&self, path: &str) -> Result<u32> {
        let mut cur = ROOT;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            match &self.node(cur).kind {
                NodeKind::Dir(children) => {
                    cur = *children.get(comp).ok_or(Error::NotFound)?;
                }
                NodeKind::File(_) => return Err(Error::NotDir),
            }
        }
        Ok(cur)
    }

    /// Resolve the parent directory of `path` and return it with the leaf name.
    fn lookup_parent<'p>(&self, path: &'p str) -> Result<(u32, &'p str)> {
        let (dir, name) = split_parent(path);
        if name.is_empty() {
            // The root itself.
            return Err(Error::Invalid);
        }
        let parent = self.lookup(dir)?;
        match self.node(parent).kind {
            NodeKind::Dir(_) => Ok((parent, name)),
            NodeKind::File(_) => Err(Error::NotDir),
        }
    }

    fn children(&self, dir: u32) -> &BTreeMap<String, u32> {
        match &self.node(dir).kind {
            NodeKind::Dir(c) => c,
            NodeKind::File(_) => unreachable!("checked directory"),
        }
    }

    fn children_mut(&mut self, dir: u32) -> &mut BTreeMap<String, u32> {
        match &mut self.node_mut(dir).kind {
            NodeKind::Dir(c) => c,
            NodeKind::File(_) => unreachable!("checked directory"),
        }
    }

    fn alloc_node(&mut self, node: Node) -> u32 {
        if let Some(i) = self.nodes.iter().position(|n| n.is_none()) {
            self.nodes[i] = Some(node);
            i as u32
        } else {
            self.nodes.push(Some(node));
            (self.nodes.len() - 1) as u32
        }
    }

    fn create(&mut self, parent: u32, name: &str, kind: NodeKind, mtime: u64) -> Result<u32> {
        check_name(name)?;
        let cost = NODE_OVERHEAD + name.len();
        if self.used + cost > self.quota {
            return Err(Error::NoSpace);
        }
        self.used += cost;
        let id = self.alloc_node(Node {
            kind,
            mtime,
            opens: 0,
            linked: true,
        });
        self.children_mut(parent).insert(name.to_string(), id);
        self.node_mut(parent).mtime = mtime;
        Ok(id)
    }

    /// Free a node's storage if nothing refers to it any more.
    fn maybe_free(&mut self, id: u32) {
        let n = self.node(id);
        if n.linked || n.opens > 0 {
            return;
        }
        if let NodeKind::File(b) = &n.kind {
            self.used -= b.charged();
        }
        self.nodes[id as usize] = None;
    }

    /// Remove `name` from `parent` and release the node (kept alive while open).
    fn unlink(&mut self, parent: u32, name: &str) {
        if let Some(id) = self.children_mut(parent).remove(name) {
            self.used -= NODE_OVERHEAD + name.len();
            self.node_mut(id).linked = false;
            self.maybe_free(id);
        }
    }

    fn meta(&self, id: u32) -> Metadata {
        let n = self.node(id);
        match &n.kind {
            NodeKind::File(b) => Metadata {
                kind: FileType::File,
                size: b.len as u64,
                mtime: n.mtime,
                readonly: false,
            },
            NodeKind::Dir(_) => Metadata {
                kind: FileType::Dir,
                size: 0,
                mtime: n.mtime,
                readonly: false,
            },
        }
    }

    fn close_handle(&mut self, fh: Fh) -> Result<()> {
        let h = self.handles.remove(fh)?;
        let n = self.node_mut(h.node);
        n.opens -= 1;
        self.maybe_free(h.node);
        Ok(())
    }
}

#[async_trait(?Send)]
impl FileSystem for MemFs {
    fn fs_name(&self) -> &'static str {
        "tmpfs"
    }

    async fn open(&self, path: &str, flags: OpenFlags) -> Result<Fh> {
        let now = self.clock.unix_time();
        let mut g = self.inner.borrow_mut();
        let id = match g.lookup(path) {
            Ok(id) => {
                if flags.contains(OpenFlags::CREATE) && flags.contains(OpenFlags::EXCL) {
                    return Err(Error::Exists);
                }
                id
            }
            Err(Error::NotFound) if flags.contains(OpenFlags::CREATE) => {
                let (parent, name) = g.lookup_parent(path)?;
                g.create(parent, name, NodeKind::File(Blob::new()), now)?
            }
            Err(e) => return Err(e),
        };
        if matches!(g.node(id).kind, NodeKind::Dir(_)) {
            return Err(Error::IsDir);
        }
        if flags.contains(OpenFlags::TRUNCATE) && flags.writable() {
            let freed = match &mut g.node_mut(id).kind {
                NodeKind::File(b) => {
                    let before = b.charged();
                    b.truncate(0);
                    before - b.charged()
                }
                NodeKind::Dir(_) => 0,
            };
            g.used -= freed;
            g.node_mut(id).mtime = now;
        }
        let fh = g.handles.insert(Handle {
            node: id,
            pos: 0,
            flags,
            is_dir: false,
            last: None,
        })?;
        g.node_mut(id).opens += 1;
        Ok(fh)
    }

    async fn read(&self, fh: Fh, buf: &mut [u8]) -> Result<usize> {
        let mut g = self.inner.borrow_mut();
        let h = g.handles.get(fh)?;
        if h.is_dir {
            return Err(Error::IsDir);
        }
        if !h.flags.readable() {
            return Err(Error::BadHandle);
        }
        let (node, pos) = (h.node, h.pos);
        let n = match &g.node(node).kind {
            NodeKind::File(b) => b.read_at(pos.min(usize::MAX as u64) as usize, buf),
            NodeKind::Dir(_) => return Err(Error::IsDir),
        };
        g.handles.get_mut(fh)?.pos = pos + n as u64;
        Ok(n)
    }

    async fn write(&self, fh: Fh, buf: &[u8]) -> Result<usize> {
        let now = self.clock.unix_time();
        let mut g = self.inner.borrow_mut();
        let h = g.handles.get(fh)?;
        if h.is_dir || !h.flags.writable() {
            return Err(Error::BadHandle);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let node = h.node;
        let append = h.flags.contains(OpenFlags::APPEND);
        let mut pos = h.pos;
        let avail = g.quota.saturating_sub(g.used);
        let inner = &mut *g;
        let blob = match &mut inner.nodes[node as usize].as_mut().expect("live node").kind {
            NodeKind::File(b) => b,
            NodeKind::Dir(_) => return Err(Error::IsDir),
        };
        if append {
            pos = blob.len as u64;
        }
        let pos_us = usize::try_from(pos).map_err(|_| Error::FileTooBig)?;
        let mut n = buf.len();
        let end = pos_us.checked_add(n).ok_or(Error::FileTooBig)?;
        let mut growth = blob.growth_for(end);
        if growth > avail {
            // Write as much as the quota allows (a short write), or fail.
            let gap = pos_us.saturating_sub(blob.len);
            let slack = blob.charged().saturating_sub(blob.len);
            let fit = (avail + slack).saturating_sub(gap);
            if fit == 0 {
                return Err(Error::NoSpace);
            }
            n = n.min(fit);
            growth = blob.growth_for(pos_us + n);
            if growth > avail {
                return Err(Error::NoSpace);
            }
        }
        let before = blob.charged();
        blob.extend_to(pos_us + n);
        blob.write_at(pos_us, &buf[..n]);
        let after = blob.charged();
        inner.used += after - before;
        inner.nodes[node as usize]
            .as_mut()
            .expect("live node")
            .mtime = now;
        inner.handles.get_mut(fh)?.pos = (pos_us + n) as u64;
        Ok(n)
    }

    async fn seek(&self, fh: Fh, pos: SeekFrom) -> Result<u64> {
        let mut g = self.inner.borrow_mut();
        let h = g.handles.get(fh)?;
        if h.is_dir {
            return Err(Error::IsDir);
        }
        let size = match &g.node(h.node).kind {
            NodeKind::File(b) => b.len as u64,
            NodeKind::Dir(_) => 0,
        };
        let new = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => size.checked_add_signed(d),
            SeekFrom::Current(d) => h.pos.checked_add_signed(d),
        }
        .ok_or(Error::Invalid)?;
        g.handles.get_mut(fh)?.pos = new;
        Ok(new)
    }

    async fn truncate(&self, fh: Fh, len: u64) -> Result<()> {
        let now = self.clock.unix_time();
        let mut g = self.inner.borrow_mut();
        let h = g.handles.get(fh)?;
        if h.is_dir || !h.flags.writable() {
            return Err(Error::BadHandle);
        }
        let node = h.node;
        let len = usize::try_from(len).map_err(|_| Error::FileTooBig)?;
        let avail = g.quota.saturating_sub(g.used);
        let inner = &mut *g;
        let n = inner.nodes[node as usize].as_mut().expect("live node");
        let blob = match &mut n.kind {
            NodeKind::File(b) => b,
            NodeKind::Dir(_) => return Err(Error::IsDir),
        };
        let before = blob.charged();
        if len > blob.len {
            if blob.growth_for(len) > avail {
                return Err(Error::NoSpace);
            }
            blob.extend_to(len);
        } else {
            blob.truncate(len);
        }
        let after = blob.charged();
        n.mtime = now;
        inner.used = inner.used + after - before;
        Ok(())
    }

    async fn sync(&self, fh: Fh) -> Result<()> {
        self.inner.borrow().handles.get(fh).map(|_| ())
    }

    async fn fstat(&self, fh: Fh) -> Result<Metadata> {
        let g = self.inner.borrow();
        let h = g.handles.get(fh)?;
        Ok(g.meta(h.node))
    }

    async fn close(&self, fh: Fh) -> Result<()> {
        self.inner.borrow_mut().close_handle(fh)
    }

    fn release(&self, fh: Fh) {
        let _ = self.inner.borrow_mut().close_handle(fh);
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        let g = self.inner.borrow();
        let id = g.lookup(path)?;
        Ok(g.meta(id))
    }

    async fn opendir(&self, path: &str) -> Result<Fh> {
        let mut g = self.inner.borrow_mut();
        let id = g.lookup(path)?;
        if !matches!(g.node(id).kind, NodeKind::Dir(_)) {
            return Err(Error::NotDir);
        }
        let fh = g.handles.insert(Handle {
            node: id,
            pos: 0,
            flags: OpenFlags::READ,
            is_dir: true,
            last: None,
        })?;
        g.node_mut(id).opens += 1;
        Ok(fh)
    }

    async fn readdir(&self, fh: Fh) -> Result<Option<DirEntry>> {
        let mut g = self.inner.borrow_mut();
        let h = g.handles.get(fh)?;
        if !h.is_dir {
            return Err(Error::NotDir);
        }
        let next = {
            let children = g.children(h.node);
            let mut range = match &h.last {
                Some(last) => {
                    children.range::<str, _>((Bound::Excluded(last.as_str()), Bound::Unbounded))
                }
                None => children.range::<str, _>((Bound::Unbounded, Bound::Unbounded)),
            };
            range.next().map(|(name, id)| (name.clone(), *id))
        };
        match next {
            Some((name, id)) => {
                let meta = g.meta(id);
                g.handles.get_mut(fh)?.last = Some(name.clone());
                Ok(Some(DirEntry { name, meta }))
            }
            None => Ok(None),
        }
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let now = self.clock.unix_time();
        let mut g = self.inner.borrow_mut();
        if g.lookup(path).is_ok() {
            return Err(Error::Exists);
        }
        let (parent, name) = g.lookup_parent(path)?;
        g.create(parent, name, NodeKind::Dir(BTreeMap::new()), now)?;
        Ok(())
    }

    async fn remove(&self, path: &str) -> Result<()> {
        let now = self.clock.unix_time();
        let mut g = self.inner.borrow_mut();
        let id = g.lookup(path)?;
        if id == ROOT {
            return Err(Error::Busy);
        }
        if let NodeKind::Dir(c) = &g.node(id).kind {
            if !c.is_empty() {
                return Err(Error::NotEmpty);
            }
        }
        let (parent, name) = g.lookup_parent(path)?;
        g.unlink(parent, name);
        g.node_mut(parent).mtime = now;
        Ok(())
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let now = self.clock.unix_time();
        let mut g = self.inner.borrow_mut();
        let src = g.lookup(from)?;
        if src == ROOT {
            return Err(Error::Busy);
        }
        let (src_parent, src_name) = g.lookup_parent(from)?;
        let (dst_parent, dst_name) = g.lookup_parent(to)?;
        check_name(dst_name)?;
        if src_parent == dst_parent && src_name == dst_name {
            return Ok(());
        }
        let src_is_dir = matches!(g.node(src).kind, NodeKind::Dir(_));
        if src_is_dir {
            // Refuse to move a directory below itself.
            let mut cur = Some(dst_parent);
            while let Some(c) = cur {
                if c == src {
                    return Err(Error::Invalid);
                }
                cur = g.parent_of(c);
            }
        }
        if let Some(&dst) = g.children(dst_parent).get(dst_name) {
            match (&g.node(dst).kind, src_is_dir) {
                (NodeKind::Dir(c), true) => {
                    if !c.is_empty() {
                        return Err(Error::NotEmpty);
                    }
                }
                (NodeKind::Dir(_), false) => return Err(Error::IsDir),
                (NodeKind::File(_), true) => return Err(Error::NotDir),
                (NodeKind::File(_), false) => {}
            }
            g.unlink(dst_parent, dst_name);
        }
        // The name length may differ; adjust the charge (can only fail when growing).
        let grow = dst_name.len().saturating_sub(src_name.len());
        if g.used + grow > g.quota {
            return Err(Error::NoSpace);
        }
        g.used = g.used + dst_name.len() - src_name.len();
        g.children_mut(src_parent).remove(src_name);
        g.children_mut(dst_parent).insert(dst_name.to_string(), src);
        g.node_mut(src_parent).mtime = now;
        g.node_mut(dst_parent).mtime = now;
        Ok(())
    }

    async fn statvfs(&self) -> Result<FsStats> {
        let g = self.inner.borrow();
        Ok(FsStats {
            total_bytes: g.quota as u64,
            free_bytes: g.quota.saturating_sub(g.used) as u64,
            block_size: CHUNK as u32,
        })
    }

    async fn set_mtime(&self, path: &str, unix: u64) -> Result<()> {
        let mut g = self.inner.borrow_mut();
        let id = g.lookup(path)?;
        g.node_mut(id).mtime = unix;
        Ok(())
    }
}

impl Inner {
    /// Parent directory of a directory node (linear scan; only used by the
    /// rename cycle check).
    fn parent_of(&self, id: u32) -> Option<u32> {
        if id == ROOT {
            return None;
        }
        for (i, n) in self.nodes.iter().enumerate() {
            if let Some(Node {
                kind: NodeKind::Dir(c),
                ..
            }) = n
            {
                if c.values().any(|&v| v == id) {
                    return Some(i as u32);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_executor::block_on;

    #[test]
    fn blob_roundtrip() {
        let mut b = Blob::new();
        assert_eq!(b.growth_for(10), 10);
        b.extend_to(10);
        b.write_at(0, b"0123456789");
        assert_eq!(b.growth_for(CHUNK + 5), CHUNK + 5 - 10);
        b.extend_to(3 * CHUNK + 7);
        b.write_at(CHUNK - 2, b"abcd");
        let mut buf = [0u8; 6];
        assert_eq!(b.read_at(CHUNK - 3, &mut buf), 6);
        assert_eq!(&buf, b"\0abcd\0");
        assert_eq!(b.charged(), 3 * CHUNK + 7);
        b.truncate(CHUNK);
        assert_eq!(b.charged(), CHUNK);
        b.truncate(0);
        assert_eq!(b.charged(), 0);
    }

    #[test]
    fn basic_and_quota() {
        block_on(async {
            let fs = MemFs::new(4096);
            let fh = fs.open("/a", OpenFlags::CREATE_TRUNC).await.unwrap();
            assert_eq!(fs.write(fh, b"hello").await.unwrap(), 5);
            fs.close(fh).await.unwrap();
            assert_eq!(fs.stat("/a").await.unwrap().size, 5);
            fs.mkdir("/d").await.unwrap();
            assert_eq!(fs.mkdir("/d").await, Err(Error::Exists));
            assert_eq!(fs.open("/d", OpenFlags::READ).await, Err(Error::IsDir));
            assert_eq!(
                fs.open("/x/y", OpenFlags::CREATE_TRUNC).await,
                Err(Error::NotFound)
            );
            assert_eq!(
                fs.open("/a/y", OpenFlags::CREATE_TRUNC).await,
                Err(Error::NotDir)
            );

            // Fill up: short write, then NoSpace.
            let fh = fs.open("/big", OpenFlags::CREATE_TRUNC).await.unwrap();
            let data = [7u8; 3000];
            let mut total = 0;
            loop {
                match fs.write(fh, &data).await {
                    Ok(n) => total += n,
                    Err(Error::NoSpace) => break,
                    Err(e) => panic!("{e}"),
                }
            }
            assert!(total > 3000 && total < 4096, "{total}");
            assert!(fs.used_bytes() <= 4096);
            fs.close(fh).await.unwrap();
            fs.remove("/big").await.unwrap();
            fs.remove("/a").await.unwrap();
            fs.remove("/d").await.unwrap();
            assert_eq!(fs.used_bytes(), 0);
            assert_eq!(fs.open_handles(), 0);
        });
    }

    #[test]
    fn unlink_while_open_and_rename() {
        block_on(async {
            let fs = MemFs::new(1 << 16);
            let fh = fs
                .open("/a", OpenFlags::CREATE_TRUNC | OpenFlags::READ)
                .await
                .unwrap();
            fs.write(fh, b"data").await.unwrap();
            fs.remove("/a").await.unwrap();
            assert_eq!(fs.stat("/a").await, Err(Error::NotFound));
            fs.seek(fh, SeekFrom::Start(0)).await.unwrap();
            let mut buf = [0u8; 8];
            assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 4);
            fs.close(fh).await.unwrap();
            assert_eq!(fs.used_bytes(), 0);

            fs.mkdir("/d").await.unwrap();
            fs.mkdir("/d/e").await.unwrap();
            assert_eq!(fs.rename("/d", "/d/e/f").await, Err(Error::Invalid));
            fs.rename("/d", "/z").await.unwrap();
            assert!(fs.stat("/z/e").await.unwrap().is_dir());
        });
    }
}
