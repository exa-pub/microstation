//! `RomFs`: a read-only filesystem over a static table of files that ships
//! inside the firmware image (`/README.md`, `/API.md`, the default apps).
//!
//! The data is never copied: an open file is an index into the table plus a
//! position, so a handle costs one slot of the handle table and nothing else.
//! Directories are not stored; they are implied by the paths in the table
//! (`/apps/clock/main.wasm` makes `/apps` and `/apps/clock` exist). An entry
//! whose path ends in `/` declares an (otherwise empty) directory.
//!
//! Every mutating call fails with [`Error::ReadOnly`]. The usual way to use
//! this backend is as the lower layer of an [`crate::overlay::OverlayFs`].
//!
//! Lookups scan the table linearly and `readdir` de-duplicates by scanning
//! backwards, which is the right trade-off for a table of a few dozen
//! entries read from flash: no index, no RAM.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::cell::RefCell;

use async_trait::async_trait;

use crate::{
    DirEntry, Error, Fh, FileSystem, FileType, FsStats, HandleTable, Metadata, OpenFlags, Result,
    SeekFrom,
};

const MAX_HANDLES: usize = 32;

/// One file of the ROM image. `path` is absolute inside the filesystem
/// (`"/apps/clock/main.wasm"`; a missing leading slash is tolerated).
#[derive(Debug, Clone, Copy)]
pub struct RomFile {
    pub path: &'static str,
    pub data: &'static [u8],
}

#[derive(Clone, Copy)]
enum Handle {
    File {
        idx: usize,
        pos: u64,
    },
    /// `prefix` is the directory path without leading or trailing slash
    /// (empty for the root); `next` is the next table index to look at.
    Dir {
        prefix: &'static str,
        next: usize,
    },
}

enum Found {
    File(usize),
    Dir(&'static str),
}

/// Read-only filesystem over a static file table. See the module docs.
pub struct RomFs {
    files: Cow<'static, [RomFile]>,
    mtime: u64,
    handles: RefCell<HandleTable<Handle>>,
}

/// Table path or query path without its leading slash.
fn rel(p: &str) -> &str {
    p.trim_start_matches('/')
}

/// If the table path `p` lies below the directory `prefix`, return the name
/// of the direct child it belongs to and whether that child is a directory.
fn child_of<'a>(prefix: &str, p: &'a str) -> Option<(&'a str, bool)> {
    let rest = if prefix.is_empty() {
        p
    } else {
        p.strip_prefix(prefix)?.strip_prefix('/')?
    };
    let (name, is_dir) = match rest.find('/') {
        Some(k) => (&rest[..k], true),
        None => (rest, false),
    };
    if name.is_empty() {
        None
    } else {
        Some((name, is_dir))
    }
}

impl RomFs {
    /// A filesystem over a table that lives in the firmware image.
    pub const fn new(files: &'static [RomFile]) -> RomFs {
        RomFs {
            files: Cow::Borrowed(files),
            mtime: 0,
            handles: RefCell::new(HandleTable::new(MAX_HANDLES)),
        }
    }

    /// Like [`RomFs::new`] with a table built at run time (tests, host tools).
    pub fn from_vec(files: Vec<RomFile>) -> RomFs {
        RomFs {
            files: Cow::Owned(files),
            mtime: 0,
            handles: RefCell::new(HandleTable::new(MAX_HANDLES)),
        }
    }

    /// Modification time reported for every node (e.g. the build time).
    pub fn with_mtime(mut self, unix: u64) -> RomFs {
        self.mtime = unix;
        self
    }

    /// Number of open handles (for leak checks in tests).
    pub fn open_handles(&self) -> usize {
        self.handles.borrow().len()
    }

    fn lookup(&self, path: &str) -> Result<Found> {
        let q = rel(path);
        if q.is_empty() {
            return Ok(Found::Dir(""));
        }
        let mut dir = None;
        let mut not_dir = false;
        for (i, f) in self.files.iter().enumerate() {
            let p = rel(f.path);
            if p == q {
                return Ok(Found::File(i));
            }
            if let Some(rest) = p.strip_prefix(q) {
                if rest.starts_with('/') && dir.is_none() {
                    dir = Some(&p[..q.len()]);
                }
            } else if let Some(rest) = q.strip_prefix(p) {
                // A file of the table is used as a directory.
                if rest.starts_with('/') && !p.is_empty() {
                    not_dir = true;
                }
            }
        }
        match dir {
            Some(prefix) => Ok(Found::Dir(prefix)),
            None if not_dir => Err(Error::NotDir),
            None => Err(Error::NotFound),
        }
    }

    fn file_meta(&self, idx: usize) -> Metadata {
        Metadata {
            kind: FileType::File,
            size: self.files[idx].data.len() as u64,
            mtime: self.mtime,
            readonly: true,
        }
    }

    fn dir_meta(&self) -> Metadata {
        Metadata {
            kind: FileType::Dir,
            size: 0,
            mtime: self.mtime,
            readonly: true,
        }
    }
}

#[async_trait(?Send)]
impl FileSystem for RomFs {
    fn fs_name(&self) -> &'static str {
        "romfs"
    }

    async fn open(&self, path: &str, flags: OpenFlags) -> Result<Fh> {
        match self.lookup(path) {
            Ok(Found::Dir(_)) => Err(Error::IsDir),
            Ok(Found::File(idx)) => {
                if flags.contains(OpenFlags::CREATE) && flags.contains(OpenFlags::EXCL) {
                    return Err(Error::Exists);
                }
                if flags.writable() {
                    return Err(Error::ReadOnly);
                }
                self.handles
                    .borrow_mut()
                    .insert(Handle::File { idx, pos: 0 })
            }
            Err(Error::NotFound) if flags.contains(OpenFlags::CREATE) => {
                // Creating is refused, but a broken path is reported as such.
                match self.lookup(crate::path::parent(path)) {
                    Ok(Found::Dir(_)) => Err(Error::ReadOnly),
                    Ok(Found::File(_)) => Err(Error::NotDir),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn read(&self, fh: Fh, buf: &mut [u8]) -> Result<usize> {
        let mut g = self.handles.borrow_mut();
        match g.get_mut(fh)? {
            Handle::File { idx, pos } => {
                let data = self.files[*idx].data;
                let start = (*pos).min(data.len() as u64) as usize;
                let n = buf.len().min(data.len() - start);
                buf[..n].copy_from_slice(&data[start..start + n]);
                *pos += n as u64;
                Ok(n)
            }
            Handle::Dir { .. } => Err(Error::IsDir),
        }
    }

    async fn write(&self, fh: Fh, _buf: &[u8]) -> Result<usize> {
        self.handles.borrow().get(fh)?;
        Err(Error::ReadOnly)
    }

    async fn seek(&self, fh: Fh, pos: SeekFrom) -> Result<u64> {
        let mut g = self.handles.borrow_mut();
        match g.get_mut(fh)? {
            Handle::File { idx, pos: cur } => {
                let size = self.files[*idx].data.len() as u64;
                let new = match pos {
                    SeekFrom::Start(n) => Some(n),
                    SeekFrom::End(d) => size.checked_add_signed(d),
                    SeekFrom::Current(d) => cur.checked_add_signed(d),
                }
                .ok_or(Error::Invalid)?;
                *cur = new;
                Ok(new)
            }
            Handle::Dir { .. } => Err(Error::IsDir),
        }
    }

    async fn truncate(&self, fh: Fh, _len: u64) -> Result<()> {
        self.handles.borrow().get(fh)?;
        Err(Error::ReadOnly)
    }

    async fn sync(&self, fh: Fh) -> Result<()> {
        self.handles.borrow().get(fh).map(|_| ())
    }

    async fn fstat(&self, fh: Fh) -> Result<Metadata> {
        match self.handles.borrow().get(fh)? {
            Handle::File { idx, .. } => Ok(self.file_meta(*idx)),
            Handle::Dir { .. } => Ok(self.dir_meta()),
        }
    }

    async fn close(&self, fh: Fh) -> Result<()> {
        self.handles.borrow_mut().remove(fh).map(|_| ())
    }

    fn release(&self, fh: Fh) {
        let _ = self.handles.borrow_mut().remove(fh);
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        match self.lookup(path)? {
            Found::File(idx) => Ok(self.file_meta(idx)),
            Found::Dir(_) => Ok(self.dir_meta()),
        }
    }

    async fn opendir(&self, path: &str) -> Result<Fh> {
        match self.lookup(path)? {
            Found::File(_) => Err(Error::NotDir),
            Found::Dir(prefix) => self
                .handles
                .borrow_mut()
                .insert(Handle::Dir { prefix, next: 0 }),
        }
    }

    async fn readdir(&self, fh: Fh) -> Result<Option<DirEntry>> {
        let mut g = self.handles.borrow_mut();
        let (prefix, next) = match g.get_mut(fh)? {
            Handle::Dir { prefix, next } => (*prefix, next),
            Handle::File { .. } => return Err(Error::NotDir),
        };
        while *next < self.files.len() {
            let i = *next;
            *next += 1;
            let Some((name, is_dir)) = child_of(prefix, rel(self.files[i].path)) else {
                continue;
            };
            // Each name once: skip it if an earlier entry already produced it.
            let seen = self.files[..i]
                .iter()
                .any(|f| child_of(prefix, rel(f.path)).is_some_and(|(n, _)| n == name));
            if seen {
                continue;
            }
            let meta = if is_dir {
                self.dir_meta()
            } else {
                self.file_meta(i)
            };
            return Ok(Some(DirEntry {
                name: name.to_string(),
                meta,
            }));
        }
        Ok(None)
    }

    async fn mkdir(&self, _path: &str) -> Result<()> {
        Err(Error::ReadOnly)
    }

    async fn remove(&self, _path: &str) -> Result<()> {
        Err(Error::ReadOnly)
    }

    async fn rename(&self, _from: &str, _to: &str) -> Result<()> {
        Err(Error::ReadOnly)
    }

    async fn statvfs(&self) -> Result<FsStats> {
        let total: u64 = self.files.iter().map(|f| f.data.len() as u64).sum();
        Ok(FsStats {
            total_bytes: total,
            free_bytes: 0,
            block_size: 1,
        })
    }

    async fn set_mtime(&self, _path: &str, _unix: u64) -> Result<()> {
        Err(Error::ReadOnly)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use futures_executor::block_on;

    static FILES: [RomFile; 6] = [
        RomFile {
            path: "/README.md",
            data: b"# Station\nhello\n",
        },
        RomFile {
            path: "/apps/clock/main.wasm",
            data: b"\0asm-clock",
        },
        RomFile {
            path: "/API.md",
            data: b"api",
        },
        RomFile {
            path: "/apps/clock/icon.bin",
            data: &[1, 2, 3, 4, 5],
        },
        RomFile {
            path: "apps/notes/main.wasm",
            data: b"\0asm-notes",
        },
        RomFile {
            path: "/empty/",
            data: b"",
        },
    ];

    async fn list(fs: &RomFs, path: &str) -> Vec<(String, bool)> {
        let fh = fs.opendir(path).await.unwrap();
        let mut v = Vec::new();
        while let Some(e) = fs.readdir(fh).await.unwrap() {
            assert!(e.meta.readonly);
            v.push((e.name, e.meta.is_dir()));
        }
        fs.close(fh).await.unwrap();
        v
    }

    #[test]
    fn lookups_and_implied_dirs() {
        block_on(async {
            let fs = RomFs::new(&FILES).with_mtime(1234);
            let m = fs.stat("/README.md").await.unwrap();
            assert_eq!(
                (m.kind, m.size, m.mtime, m.readonly),
                (FileType::File, 16, 1234, true)
            );
            for d in ["/", "/apps", "/apps/clock", "/apps/notes", "/empty"] {
                let m = fs.stat(d).await.unwrap();
                assert!(m.is_dir() && m.readonly, "{d}");
            }
            assert_eq!(fs.stat("/apps/notes/main.wasm").await.unwrap().size, 10);
            assert_eq!(fs.stat("/nope").await, Err(Error::NotFound));
            assert_eq!(fs.stat("/app").await, Err(Error::NotFound));
            assert_eq!(fs.stat("/apps/clock/main").await, Err(Error::NotFound));
            assert_eq!(fs.stat("/README.md/x").await, Err(Error::NotDir));
            assert_eq!(
                fs.stat("/apps/clock/main.wasm/x/y").await,
                Err(Error::NotDir)
            );
            assert_eq!(fs.stat("/empty/x").await, Err(Error::NotFound));
            assert_eq!(fs.open("/apps", OpenFlags::READ).await, Err(Error::IsDir));
            assert_eq!(fs.opendir("/README.md").await, Err(Error::NotDir));
            assert_eq!(fs.opendir("/nope").await, Err(Error::NotFound));
            assert_eq!(fs.fs_name(), "romfs");
            let st = fs.statvfs().await.unwrap();
            assert_eq!((st.total_bytes, st.free_bytes), (16 + 10 + 3 + 5 + 10, 0));
        });
    }

    #[test]
    fn readdir_lists_each_name_once() {
        block_on(async {
            let fs = RomFs::new(&FILES);
            assert_eq!(
                list(&fs, "/").await,
                [
                    ("README.md".into(), false),
                    ("apps".into(), true),
                    ("API.md".into(), false),
                    ("empty".into(), true)
                ]
            );
            assert_eq!(
                list(&fs, "/apps").await,
                [("clock".into(), true), ("notes".into(), true)]
            );
            assert_eq!(
                list(&fs, "/apps/clock").await,
                [("main.wasm".into(), false), ("icon.bin".into(), false)]
            );
            assert_eq!(list(&fs, "/empty").await, []);
            assert_eq!(fs.open_handles(), 0);
        });
    }

    #[test]
    fn read_and_seek() {
        block_on(async {
            let fs = RomFs::new(&FILES);
            let fh = fs.open("/README.md", OpenFlags::READ).await.unwrap();
            let mut buf = [0u8; 5];
            assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 5);
            assert_eq!(&buf, b"# Sta");
            assert_eq!(fs.seek(fh, SeekFrom::End(-6)).await.unwrap(), 10);
            let mut buf = [0u8; 32];
            assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 6);
            assert_eq!(&buf[..6], b"hello\n");
            assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 0);
            assert_eq!(fs.seek(fh, SeekFrom::Start(100)).await.unwrap(), 100);
            assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 0);
            assert_eq!(fs.seek(fh, SeekFrom::Current(-98)).await.unwrap(), 2);
            assert_eq!(fs.read(fh, &mut buf[..3]).await.unwrap(), 3);
            assert_eq!(&buf[..3], b"Sta");
            assert_eq!(
                fs.seek(fh, SeekFrom::Current(-6)).await,
                Err(Error::Invalid)
            );
            assert_eq!(fs.seek(fh, SeekFrom::End(-17)).await, Err(Error::Invalid));
            assert_eq!(fs.fstat(fh).await.unwrap().size, 16);
            fs.sync(fh).await.unwrap();

            // A second handle has its own position; handles are validated.
            let fh2 = fs.open("/API.md", OpenFlags::READ).await.unwrap();
            assert_eq!(fs.read(fh2, &mut buf).await.unwrap(), 3);
            fs.close(fh).await.unwrap();
            assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));
            assert_eq!(fs.close(fh).await, Err(Error::BadHandle));
            fs.release(fh2);
            fs.release(fh2);
            assert_eq!(fs.open_handles(), 0);

            let d = fs.opendir("/apps").await.unwrap();
            assert_eq!(fs.read(d, &mut buf).await, Err(Error::IsDir));
            assert_eq!(fs.seek(d, SeekFrom::Start(0)).await, Err(Error::IsDir));
            assert_eq!(fs.readdir(fh2).await, Err(Error::BadHandle));
            assert!(fs.fstat(d).await.unwrap().is_dir());
            fs.release(d);
        });
    }

    #[test]
    fn mutations_are_refused() {
        block_on(async {
            let fs = RomFs::from_vec(FILES.to_vec());
            let ro = Err(Error::ReadOnly);
            assert_eq!(fs.open("/README.md", OpenFlags::WRITE).await, ro);
            assert_eq!(fs.open("/README.md", OpenFlags::CREATE_TRUNC).await, ro);
            assert_eq!(fs.open("/README.md", OpenFlags::CREATE_APPEND).await, ro);
            assert_eq!(fs.open("/new", OpenFlags::CREATE_TRUNC).await, ro);
            assert_eq!(fs.open("/apps/new", OpenFlags::CREATE_TRUNC).await, ro);
            assert_eq!(
                fs.open(
                    "/README.md",
                    OpenFlags::READ | OpenFlags::CREATE | OpenFlags::EXCL
                )
                .await,
                Err(Error::Exists)
            );
            assert_eq!(
                fs.open("/new", OpenFlags::WRITE).await,
                Err(Error::NotFound)
            );
            assert_eq!(
                fs.open("/no/new", OpenFlags::CREATE_TRUNC).await,
                Err(Error::NotFound)
            );
            assert_eq!(
                fs.open("/README.md/new", OpenFlags::CREATE_TRUNC).await,
                Err(Error::NotDir)
            );
            assert_eq!(fs.mkdir("/d").await, Err(Error::ReadOnly));
            assert_eq!(fs.remove("/README.md").await, Err(Error::ReadOnly));
            assert_eq!(fs.remove("/nope").await, Err(Error::ReadOnly));
            assert_eq!(fs.rename("/README.md", "/x").await, Err(Error::ReadOnly));
            assert_eq!(fs.set_mtime("/README.md", 5).await, Err(Error::ReadOnly));
            // READ | CREATE on an existing file is a plain read.
            let fh = fs
                .open("/README.md", OpenFlags::READ | OpenFlags::CREATE)
                .await
                .unwrap();
            assert_eq!(fs.write(fh, b"x").await, Err(Error::ReadOnly));
            assert_eq!(fs.truncate(fh, 0).await, Err(Error::ReadOnly));
            fs.close(fh).await.unwrap();
            assert_eq!(fs.stat("/README.md").await.unwrap().size, 16);
        });
    }

    #[test]
    fn handle_limit() {
        block_on(async {
            let fs = RomFs::new(&FILES);
            let mut v = Vec::new();
            for _ in 0..MAX_HANDLES {
                v.push(fs.open("/API.md", OpenFlags::READ).await.unwrap());
            }
            assert_eq!(
                fs.open("/API.md", OpenFlags::READ).await,
                Err(Error::TooManyOpen)
            );
            for fh in v {
                fs.close(fh).await.unwrap();
            }
            assert_eq!(fs.open_handles(), 0);
        });
    }
}
