//! `vfs`: the file systems of the station behind one virtual file system:
//! flash (littlefs), RAM, the ROM overlay, device nodes (`/dev`, `/proc`) and
//! the SD card. See `README.md`.
//!
//! Here: the [`FileSystem`] trait that backends implement, and [`Vfs`], a
//! mount table that routes absolute paths to backends.
//!
//! Everything is streaming: no call takes or returns a whole file.
//!
//! Concurrency model: single-threaded cooperative tasks. All trait methods
//! take `&self`; backends use interior mutability and must tolerate calls
//! from several tasks interleaving at their own await points.
#![cfg_attr(not(any(test, feature = "std")), no_std)]

extern crate alloc;

pub mod devfs;
#[cfg(feature = "flash")]
pub mod flashfs;
pub mod memfs;
pub mod nor;
pub mod overlay;
pub mod path;
pub mod romfs;
pub mod sd;
pub mod setup;

/// Re-export for implementing the async traits of this crate
/// (`#[async_trait(?Send)]`).
pub use async_trait::async_trait;

pub use devfs::{DevConfig, DevFs, DeviceNodes, InputEvent, Key, ProcFs};
#[cfg(feature = "flash")]
pub use flashfs::{FlashConfig, FlashFs};
pub use memfs::MemFs;
pub use nor::{BlockDevice, BlockError, RamNor};
pub use overlay::{Origin, OverlayFs};
pub use romfs::{RomFile, RomFs};
pub use sd::{SectorDevice, SectorStream, SD_MOUNT_POINT};

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;


/// Filesystem error. The `Display` text is the classic `strerror` wording, so
/// shell builtins print the same messages as their Unix counterparts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    NoSpace,
    ReadOnly,
    Invalid,
    BadHandle,
    NameTooLong,
    Io,
    Unsupported,
    Busy,
    CrossDevice,
    TooManyOpen,
    PermissionDenied,
    FileTooBig,
    Corrupt,
}

impl Error {
    pub fn as_str(&self) -> &'static str {
        match self {
            Error::NotFound => "No such file or directory",
            Error::Exists => "File exists",
            Error::NotDir => "Not a directory",
            Error::IsDir => "Is a directory",
            Error::NotEmpty => "Directory not empty",
            Error::NoSpace => "No space left on device",
            Error::ReadOnly => "Read-only file system",
            Error::Invalid => "Invalid argument",
            Error::BadHandle => "Bad file descriptor",
            Error::NameTooLong => "File name too long",
            Error::Io => "Input/output error",
            Error::Unsupported => "Operation not supported",
            Error::Busy => "Device or resource busy",
            Error::CrossDevice => "Invalid cross-device link",
            Error::TooManyOpen => "Too many open files",
            Error::PermissionDenied => "Permission denied",
            Error::FileTooBig => "File too large",
            Error::Corrupt => "Structure needs cleaning",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl core::error::Error for Error {}

impl embedded_io_async::Error for Error {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        use embedded_io_async::ErrorKind as K;
        match self {
            Error::NotFound => K::NotFound,
            Error::Exists => K::AlreadyExists,
            Error::NoSpace => K::OutOfMemory,
            Error::Invalid | Error::NameTooLong => K::InvalidInput,
            Error::PermissionDenied | Error::ReadOnly => K::PermissionDenied,
            Error::Unsupported => K::Unsupported,
            _ => K::Other,
        }
    }
}

pub type Result<T> = core::result::Result<T, Error>;

/// Flags for [`FileSystem::open`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFlags(pub u8);

impl OpenFlags {
    pub const READ: OpenFlags = OpenFlags(1);
    pub const WRITE: OpenFlags = OpenFlags(2);
    /// Create the file if it does not exist.
    pub const CREATE: OpenFlags = OpenFlags(4);
    /// Truncate to zero length on open.
    pub const TRUNCATE: OpenFlags = OpenFlags(8);
    /// Every write goes to the end of the file.
    pub const APPEND: OpenFlags = OpenFlags(16);
    /// With `CREATE`: fail with `Exists` if the file exists.
    pub const EXCL: OpenFlags = OpenFlags(32);

    /// `WRITE | CREATE | TRUNCATE`, what `>` does.
    pub const CREATE_TRUNC: OpenFlags = OpenFlags(2 | 4 | 8);
    /// `WRITE | CREATE | APPEND`, what `>>` does.
    pub const CREATE_APPEND: OpenFlags = OpenFlags(2 | 4 | 16);

    pub const fn contains(self, other: OpenFlags) -> bool {
        self.0 & other.0 == other.0
    }
    pub const fn union(self, other: OpenFlags) -> OpenFlags {
        OpenFlags(self.0 | other.0)
    }
    pub const fn readable(self) -> bool {
        self.0 & 1 != 0
    }
    pub const fn writable(self) -> bool {
        self.0 & 2 != 0
    }
}

impl core::ops::BitOr for OpenFlags {
    type Output = OpenFlags;
    fn bitor(self, rhs: OpenFlags) -> OpenFlags {
        self.union(rhs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    File,
    Dir,
    /// A virtual node whose content is produced or consumed by the device
    /// (`/dev/*`, `/proc/*`). Recursive tools do not read these.
    Device,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    pub kind: FileType,
    /// Size in bytes; 0 for directories and for devices of unknown length.
    pub size: u64,
    /// Modification time, Unix seconds; 0 when the backend does not know.
    pub mtime: u64,
    /// The node cannot be written (ROM files, read-only devices).
    pub readonly: bool,
}

impl Metadata {
    pub const fn dir() -> Metadata {
        Metadata {
            kind: FileType::Dir,
            size: 0,
            mtime: 0,
            readonly: false,
        }
    }
    pub const fn file(size: u64) -> Metadata {
        Metadata {
            kind: FileType::File,
            size,
            mtime: 0,
            readonly: false,
        }
    }
    pub fn is_dir(&self) -> bool {
        self.kind == FileType::Dir
    }
    pub fn is_file(&self) -> bool {
        self.kind == FileType::File
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub meta: Metadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsStats {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub block_size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekFrom {
    Start(u64),
    End(i64),
    Current(i64),
}

/// Opaque per-filesystem handle of an open file or directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fh(pub u32);

/// Wall clock used for modification times. The firmware implements it from
/// its RTC / NTP time.
pub trait Clock {
    /// Unix time in seconds, or 0 when the time is not known yet.
    fn unix_time(&self) -> u64;
}

/// A clock that never knows the time.
pub struct NoClock;
impl Clock for NoClock {
    fn unix_time(&self) -> u64 {
        0
    }
}

/// A filesystem backend. Paths are absolute inside the backend (`/` is its
/// root), normalised (see [`crate::path`]), and never empty.
///
/// Contract (checked by the shared conformance suite in `tests/`):
/// - `open` on a directory fails with `IsDir`; `opendir` on a file with `NotDir`.
/// - Missing parents give `NotFound`; a file used as a directory gives `NotDir`.
/// - `write` may be short; `read` returns 0 only at end of file.
/// - Seeking past the end and writing there zero-fills the gap.
/// - `remove` removes a file or an *empty* directory (`NotEmpty` otherwise).
/// - `rename` atomically replaces an existing *file* at the destination;
///   a directory may only replace an empty directory.
/// - `remove`/`rename` of a file that is open may fail with `Busy`; if it
///   succeeds, the open handles stay usable until closed.
/// - `close` commits; `release` is the synchronous best-effort variant used
///   when a task is cancelled (called from `Drop`).
#[async_trait(?Send)]
pub trait FileSystem {
    /// Short type name shown by `df` (`"littlefs"`, `"tmpfs"`, ...).
    fn fs_name(&self) -> &'static str;

    async fn open(&self, path: &str, flags: OpenFlags) -> Result<Fh>;
    async fn read(&self, fh: Fh, buf: &mut [u8]) -> Result<usize>;
    async fn write(&self, fh: Fh, buf: &[u8]) -> Result<usize>;
    async fn seek(&self, fh: Fh, pos: SeekFrom) -> Result<u64>;
    async fn truncate(&self, fh: Fh, len: u64) -> Result<()>;
    /// Make everything written so far durable.
    async fn sync(&self, fh: Fh) -> Result<()>;
    async fn fstat(&self, fh: Fh) -> Result<Metadata>;
    /// Commit and close a file or directory handle. The handle is invalid
    /// afterwards even if an error is returned.
    async fn close(&self, fh: Fh) -> Result<()>;
    /// Drop a handle without awaiting. Backends that can commit
    /// synchronously should do so.
    fn release(&self, fh: Fh);

    async fn stat(&self, path: &str) -> Result<Metadata>;
    async fn opendir(&self, path: &str) -> Result<Fh>;
    /// Next entry (never `.` or `..`), or `None` at the end. Order is
    /// backend-defined.
    async fn readdir(&self, fh: Fh) -> Result<Option<DirEntry>>;
    async fn mkdir(&self, path: &str) -> Result<()>;
    async fn remove(&self, path: &str) -> Result<()>;
    async fn rename(&self, from: &str, to: &str) -> Result<()>;
    async fn statvfs(&self) -> Result<FsStats>;

    /// Set the modification time (`touch`). Optional.
    async fn set_mtime(&self, _path: &str, _unix: u64) -> Result<()> {
        Err(Error::Unsupported)
    }
}

/// An open file. Close it with [`File::close`]; dropping it releases the
/// handle without awaiting (the backend commits if it can).
pub struct File {
    fs: Rc<dyn FileSystem>,
    fh: Fh,
    open: bool,
}

impl File {
    pub async fn read(&self, buf: &mut [u8]) -> Result<usize> {
        self.fs.read(self.fh, buf).await
    }

    /// Read until `buf` is full or end of file; returns the number of bytes read.
    pub async fn read_full(&self, buf: &mut [u8]) -> Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            let k = self.fs.read(self.fh, &mut buf[n..]).await?;
            if k == 0 {
                break;
            }
            n += k;
        }
        Ok(n)
    }

    pub async fn write(&self, buf: &[u8]) -> Result<usize> {
        self.fs.write(self.fh, buf).await
    }

    pub async fn write_all(&self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            let n = self.fs.write(self.fh, buf).await?;
            if n == 0 {
                return Err(Error::Io);
            }
            buf = &buf[n..];
        }
        Ok(())
    }

    pub async fn seek(&self, pos: SeekFrom) -> Result<u64> {
        self.fs.seek(self.fh, pos).await
    }

    pub async fn truncate(&self, len: u64) -> Result<()> {
        self.fs.truncate(self.fh, len).await
    }

    pub async fn sync(&self) -> Result<()> {
        self.fs.sync(self.fh).await
    }

    pub async fn stat(&self) -> Result<Metadata> {
        self.fs.fstat(self.fh).await
    }

    pub async fn close(mut self) -> Result<()> {
        self.open = false;
        self.fs.close(self.fh).await
    }
}

impl Drop for File {
    fn drop(&mut self) {
        if self.open {
            self.fs.release(self.fh);
        }
    }
}

impl embedded_io_async::ErrorType for File {
    type Error = Error;
}

impl embedded_io_async::Read for File {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        File::read(self, buf).await
    }
}

impl embedded_io_async::Write for File {
    async fn write(&mut self, buf: &[u8]) -> Result<usize> {
        File::write(self, buf).await
    }
    async fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

impl embedded_io_async::Seek for File {
    async fn seek(&mut self, pos: embedded_io_async::SeekFrom) -> Result<u64> {
        let pos = match pos {
            embedded_io_async::SeekFrom::Start(n) => SeekFrom::Start(n),
            embedded_io_async::SeekFrom::End(n) => SeekFrom::End(n),
            embedded_io_async::SeekFrom::Current(n) => SeekFrom::Current(n),
        };
        File::seek(self, pos).await
    }
}

/// An open directory: a stream of entries.
pub struct Dir {
    fs: Rc<dyn FileSystem>,
    fh: Fh,
    /// Mount points directly below this directory that have not been
    /// reported yet (they are listed even if the backend has no such entry).
    extra: Vec<String>,
    fs_done: bool,
}

impl Dir {
    /// Next entry, or `None` at the end.
    pub async fn next(&mut self) -> Result<Option<DirEntry>> {
        if !self.fs_done {
            match self.fs.readdir(self.fh).await? {
                Some(mut e) => {
                    if let Some(i) = self.extra.iter().position(|n| *n == e.name) {
                        self.extra.swap_remove(i);
                        e.meta = Metadata::dir();
                    }
                    return Ok(Some(e));
                }
                None => {
                    self.fs_done = true;
                    self.extra.sort_unstable_by(|a, b| b.cmp(a));
                }
            }
        }
        Ok(self.extra.pop().map(|name| DirEntry {
            name,
            meta: Metadata::dir(),
        }))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        self.fs.release(self.fh);
    }
}

struct Mount {
    path: String,
    fs: Rc<dyn FileSystem>,
}

/// Description of one mount, for `df`.
#[derive(Clone)]
pub struct MountInfo {
    pub path: String,
    pub fs_name: &'static str,
}

/// The mount table. Paths given to `Vfs` must be absolute; they are
/// normalised here, so `..` can never escape a mount upwards past `/`.
pub struct Vfs {
    mounts: RefCell<Vec<Mount>>,
}

impl Vfs {
    /// Create a VFS with `root` mounted at `/`.
    pub fn new(root: Rc<dyn FileSystem>) -> Vfs {
        Vfs {
            mounts: RefCell::new(alloc::vec![Mount {
                path: String::from("/"),
                fs: root,
            }]),
        }
    }

    /// Mount `fs` at `path` (which need not exist in the parent filesystem).
    /// Mounting over an existing mount point replaces it.
    pub fn mount(&self, mount_path: &str, fs: Rc<dyn FileSystem>) {
        let p = path::normalize(mount_path);
        let mut mounts = self.mounts.borrow_mut();
        if let Some(m) = mounts.iter_mut().find(|m| m.path == p) {
            m.fs = fs;
        } else {
            mounts.push(Mount { path: p, fs });
        }
    }

    /// Remove a mount (e.g. the SD card was pulled). The root cannot be unmounted.
    pub fn unmount(&self, mount_path: &str) -> bool {
        let p = path::normalize(mount_path);
        if p == "/" {
            return false;
        }
        let mut mounts = self.mounts.borrow_mut();
        let n = mounts.len();
        mounts.retain(|m| m.path != p);
        mounts.len() != n
    }

    pub fn mounts(&self) -> Vec<MountInfo> {
        let mut v: Vec<MountInfo> = self
            .mounts
            .borrow()
            .iter()
            .map(|m| MountInfo {
                path: m.path.clone(),
                fs_name: m.fs.fs_name(),
            })
            .collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }

    /// Find the backend for an absolute path. Returns the backend, the path
    /// inside it and the mount path.
    fn route(&self, abs: &str) -> (Rc<dyn FileSystem>, String, String) {
        let p = path::normalize(abs);
        let mounts = self.mounts.borrow();
        let mut best: Option<(&Mount, &str)> = None;
        for m in mounts.iter() {
            if let Some(rest) = path::strip_prefix(&p, &m.path) {
                if best.is_none_or(|(b, _)| m.path.len() > b.path.len()) {
                    best = Some((m, rest));
                }
            }
        }
        // The root mount always matches.
        let (m, rest) = best.expect("root mount");
        (m.fs.clone(), rest.to_string(), m.path.clone())
    }

    /// Names of mount points that are direct children of `dir`.
    fn child_mounts(&self, dir: &str) -> Vec<String> {
        let mounts = self.mounts.borrow();
        let mut v = Vec::new();
        for m in mounts.iter() {
            if m.path != "/" && path::parent(&m.path) == dir {
                v.push(path::basename(&m.path).to_string());
            }
        }
        v
    }

    /// True if some mount lies strictly below `dir` (so `dir` exists as a
    /// directory even when the backend has no such entry).
    fn is_mount_ancestor(&self, dir: &str) -> bool {
        self.mounts
            .borrow()
            .iter()
            .any(|m| m.path != dir && path::strip_prefix(&m.path, dir).is_some())
    }

    pub async fn open(&self, abs: &str, flags: OpenFlags) -> Result<File> {
        let (fs, rel, _) = self.route(abs);
        let fh = fs.open(&rel, flags).await?;
        Ok(File { fs, fh, open: true })
    }

    pub async fn stat(&self, abs: &str) -> Result<Metadata> {
        let (fs, rel, _) = self.route(abs);
        match fs.stat(&rel).await {
            Err(Error::NotFound) if self.is_mount_ancestor(&path::normalize(abs)) => {
                Ok(Metadata::dir())
            }
            r => r,
        }
    }

    pub async fn exists(&self, abs: &str) -> bool {
        self.stat(abs).await.is_ok()
    }

    pub async fn read_dir(&self, abs: &str) -> Result<Dir> {
        let norm = path::normalize(abs);
        let (fs, rel, _) = self.route(&norm);
        let extra = self.child_mounts(&norm);
        match fs.opendir(&rel).await {
            Ok(fh) => Ok(Dir {
                fs,
                fh,
                extra,
                fs_done: false,
            }),
            Err(Error::NotFound) if !extra.is_empty() || self.is_mount_ancestor(&norm) => {
                // A purely virtual directory that only holds mount points.
                let fh = fs.opendir("/").await?;
                let mut extra = extra;
                extra.sort_unstable_by(|a, b| b.cmp(a));
                Ok(Dir {
                    fs,
                    fh,
                    extra,
                    fs_done: true,
                })
            }
            Err(e) => Err(e),
        }
    }

    pub async fn mkdir(&self, abs: &str) -> Result<()> {
        let norm = path::normalize(abs);
        let (fs, rel, _) = self.route(&norm);
        if rel == "/" || self.is_mount_ancestor(&norm) {
            return Err(Error::Exists);
        }
        fs.mkdir(&rel).await
    }

    /// Create a directory and all missing parents. Existing directories are fine.
    pub async fn mkdir_all(&self, abs: &str) -> Result<()> {
        let norm = path::normalize(abs);
        let mut end = 0;
        loop {
            end = match norm[end + 1..].find('/') {
                Some(i) => end + 1 + i,
                None => norm.len(),
            };
            let prefix = &norm[..end];
            if !prefix.is_empty() {
                match self.stat(prefix).await {
                    Ok(m) if m.is_dir() => {}
                    Ok(_) => return Err(Error::NotDir),
                    Err(Error::NotFound) => match self.mkdir(prefix).await {
                        Ok(()) | Err(Error::Exists) => {}
                        Err(e) => return Err(e),
                    },
                    Err(e) => return Err(e),
                }
            }
            if end >= norm.len() {
                return Ok(());
            }
        }
    }

    /// Remove a file or an empty directory. Mount points cannot be removed.
    pub async fn remove(&self, abs: &str) -> Result<()> {
        let norm = path::normalize(abs);
        let (fs, rel, _) = self.route(&norm);
        if rel == "/" || self.is_mount_ancestor(&norm) {
            return Err(Error::Busy);
        }
        fs.remove(&rel).await
    }

    /// Rename within one mount; `CrossDevice` across mounts (callers copy).
    pub async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let nf = path::normalize(from);
        let nt = path::normalize(to);
        let (fs_a, rel_a, mount_a) = self.route(&nf);
        let (_, rel_b, mount_b) = self.route(&nt);
        if rel_a == "/"
            || rel_b == "/"
            || self.is_mount_ancestor(&nf)
            || self.is_mount_ancestor(&nt)
        {
            return Err(Error::Busy);
        }
        if mount_a != mount_b {
            return Err(Error::CrossDevice);
        }
        if nf == nt {
            return fs_a.stat(&rel_a).await.map(|_| ());
        }
        if path::strip_prefix(&nt, &nf).is_some() {
            // Moving a directory into itself.
            return Err(Error::Invalid);
        }
        fs_a.rename(&rel_a, &rel_b).await
    }

    pub async fn set_mtime(&self, abs: &str, unix: u64) -> Result<()> {
        let (fs, rel, _) = self.route(abs);
        fs.set_mtime(&rel, unix).await
    }

    /// Statistics of the filesystem that holds `abs`, and its mount path.
    pub async fn statvfs(&self, abs: &str) -> Result<(FsStats, MountInfo)> {
        let (fs, _, mount) = self.route(abs);
        let st = fs.statvfs().await?;
        Ok((
            st,
            MountInfo {
                path: mount,
                fs_name: fs.fs_name(),
            },
        ))
    }

    /// Mount path of the filesystem that holds `abs`.
    pub fn mount_of(&self, abs: &str) -> String {
        self.route(abs).2
    }
}

/// A small slab of open handles with generation counters, shared by the
/// backends in this crate. Handle value = `generation << 16 | index`.
pub(crate) struct HandleTable<T> {
    slots: Vec<(u16, Option<T>)>,
    max: usize,
}

impl<T> HandleTable<T> {
    pub(crate) const fn new(max: usize) -> Self {
        HandleTable {
            slots: Vec::new(),
            max,
        }
    }

    pub(crate) fn insert(&mut self, value: T) -> Result<Fh> {
        let idx = match self.slots.iter().position(|s| s.1.is_none()) {
            Some(i) => i,
            None => {
                if self.slots.len() >= self.max {
                    return Err(Error::TooManyOpen);
                }
                self.slots.push((0, None));
                self.slots.len() - 1
            }
        };
        let slot = &mut self.slots[idx];
        slot.0 = slot.0.wrapping_add(1);
        slot.1 = Some(value);
        Ok(Fh(((slot.0 as u32) << 16) | idx as u32))
    }

    fn index(&self, fh: Fh) -> Option<usize> {
        let idx = (fh.0 & 0xFFFF) as usize;
        let generation = (fh.0 >> 16) as u16;
        match self.slots.get(idx) {
            Some((g, Some(_))) if *g == generation => Some(idx),
            _ => None,
        }
    }

    pub(crate) fn get(&self, fh: Fh) -> Result<&T> {
        let i = self.index(fh).ok_or(Error::BadHandle)?;
        self.slots[i].1.as_ref().ok_or(Error::BadHandle)
    }

    pub(crate) fn get_mut(&mut self, fh: Fh) -> Result<&mut T> {
        let i = self.index(fh).ok_or(Error::BadHandle)?;
        self.slots[i].1.as_mut().ok_or(Error::BadHandle)
    }

    pub(crate) fn remove(&mut self, fh: Fh) -> Result<T> {
        let i = self.index(fh).ok_or(Error::BadHandle)?;
        self.slots[i].1.take().ok_or(Error::BadHandle)
    }

    #[allow(dead_code)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.slots.iter().filter_map(|s| s.1.as_ref())
    }

    #[allow(dead_code)]
    pub(crate) fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.1.is_some()).count()
    }
}
