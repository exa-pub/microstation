//! `OverlayFs`: a writable filesystem (`upper`, the flash) laid over a
//! read-only one (`lower`, the ROM image), so that the built-in files
//! (`/README.md`, `/API.md`, the default apps under `/apps`) are part of the
//! tree without using any flash space until somebody changes them.
//!
//! # Semantics (user-visible)
//!
//! - **Lookup**: upper first, then lower. A node of the upper layer hides
//!   whatever the lower layer has at that path and below it.
//! - **`stat`** of a ROM-only node reports `readonly: false`, because it can
//!   be written (that creates a shadow). [`OverlayFs::origin`] tells where a
//!   path really lives.
//! - **`readdir`** lists the union, each name once; when a name exists in
//!   both layers the upper entry is reported. It streams: first the upper
//!   directory, then the lower entries that the upper layer does not have.
//! - **Reading** a ROM-only file reads the ROM copy in place.
//! - **Writing** a ROM-only file creates a *shadow* in the upper layer.
//!   With `TRUNCATE` an empty file is created; otherwise (append,
//!   read-write) the ROM content is copied up first, in small chunks, into
//!   `<name>.cow~` which is renamed over `<name>` when complete — so a
//!   power cut or a full flash never leaves a half-copied shadow hiding the
//!   ROM file (at worst a stale `.cow~` file, reused by the next attempt).
//! - **Creating** files or directories inside a directory that exists only
//!   in the ROM creates the missing parent directories in the upper layer.
//! - **`remove`**: a ROM-only file or an empty ROM directory gives
//!   `ReadOnly`; a directory that exists in the ROM and has entries gives
//!   `NotEmpty`. Removing a shadow file brings the ROM version back
//!   (a "factory reset" of one built-in file). Directories that exist only
//!   in the upper layer behave as usual.
//! - **`rename`**: the source must not exist in the ROM (`ReadOnly`, also
//!   when it is shadowed: the ROM copy would reappear under the old name).
//!   The destination may shadow a ROM *file*; a directory cannot replace a
//!   ROM directory (`NotEmpty`, or `ReadOnly` if that one is empty).
//! - **`mkdir`** on a path that exists in either layer gives `Exists`.
//! - **`set_mtime`** of a ROM-only node gives `ReadOnly`.
//! - `statvfs` and `fs_name` are those of the upper layer.
//!
//! There are no whiteouts: nothing that is in the ROM can be made to
//! disappear, it can only be shadowed.

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use core::cell::RefCell;

use async_trait::async_trait;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;

use crate::path;
use crate::{
    DirEntry, Error, Fh, FileSystem, FsStats, HandleTable, Metadata, OpenFlags, Result, SeekFrom,
};

const MAX_HANDLES: usize = 64;
/// Chunk size of the copy-up loop.
const COPY_BUF: usize = 512;
/// Suffix of the temporary file a copy-up writes before renaming it.
pub const COW_SUFFIX: &str = ".cow~";

/// Where a path of an [`OverlayFs`] lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Only in the writable layer.
    Upper,
    /// Only in the ROM.
    Rom,
    /// In the writable layer, hiding a ROM node of the same path.
    Shadow,
}

#[derive(Clone)]
enum Handle {
    Upper(Fh),
    Lower(Fh),
    Dir(DirState),
}

#[derive(Clone)]
struct DirState {
    upper: Option<Fh>,
    lower: Option<Fh>,
    /// The upper directory has been listed completely.
    upper_done: bool,
    path: Rc<str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layer {
    Upper,
    Lower,
}

/// A handle of one of the layers that is released if the task is cancelled
/// before the handle has found its owner.
struct Held<'a> {
    fs: &'a dyn FileSystem,
    fh: Option<Fh>,
}

impl<'a> Held<'a> {
    fn new(fs: &'a dyn FileSystem, fh: Fh) -> Held<'a> {
        Held { fs, fh: Some(fh) }
    }

    fn fh(&self) -> Fh {
        self.fh.expect("held handle")
    }

    /// Give up the guard; the caller owns the handle now.
    fn disarm(mut self) {
        self.fh = None;
    }

    async fn close(mut self) -> Result<()> {
        match self.fh.take() {
            Some(fh) => self.fs.close(fh).await,
            None => Ok(()),
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(fh) = self.fh.take() {
            self.fs.release(fh);
        }
    }
}

/// Union of a writable and a read-only filesystem. See the module docs.
pub struct OverlayFs {
    upper: Rc<dyn FileSystem>,
    lower: Rc<dyn FileSystem>,
    handles: RefCell<HandleTable<Handle>>,
    /// Serialises the creation of shadow files, so two tasks never copy the
    /// same ROM file up at the same time.
    shadow_lock: Mutex<NoopRawMutex, ()>,
}

impl OverlayFs {
    pub fn new(upper: Rc<dyn FileSystem>, lower: Rc<dyn FileSystem>) -> OverlayFs {
        OverlayFs {
            upper,
            lower,
            handles: RefCell::new(HandleTable::new(MAX_HANDLES)),
            shadow_lock: Mutex::new(()),
        }
    }

    /// Number of open handles (for leak checks in tests).
    pub fn open_handles(&self) -> usize {
        self.handles.borrow().len()
    }

    /// Tell which layer(s) hold `path`.
    pub async fn origin(&self, path: &str) -> Result<Origin> {
        match self.find(path).await? {
            (_, Layer::Lower) => Ok(Origin::Rom),
            (_, Layer::Upper) => match self.lower.stat(path).await {
                Ok(_) => Ok(Origin::Shadow),
                Err(_) => Ok(Origin::Upper),
            },
        }
    }

    fn handle(&self, fh: Fh) -> Result<Handle> {
        self.handles.borrow().get(fh).cloned()
    }

    /// Merged lookup: the metadata of `path` and the layer that provides it.
    async fn find(&self, path: &str) -> Result<(Metadata, Layer)> {
        match self.upper.stat(path).await {
            Ok(m) => Ok((m, Layer::Upper)),
            Err(Error::NotFound) => match self.lower.stat(path).await {
                Ok(m) => Ok((m, Layer::Lower)),
                Err(Error::NotDir) => Err(self.missing_or_not_dir(path).await),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        }
    }

    /// The upper layer does not have `path` and the lower layer says that a
    /// file is used as a directory. That is the answer unless an upper
    /// directory hides that file, in which case the path is just missing.
    async fn missing_or_not_dir(&self, path: &str) -> Error {
        let mut p = path;
        while p != "/" {
            p = path::parent(p);
            match self.upper.stat(p).await {
                Ok(m) if m.is_dir() => return Error::NotFound,
                Ok(_) => return Error::NotDir,
                Err(Error::NotFound) => match self.lower.stat(p).await {
                    Ok(m) if m.is_dir() => return Error::NotFound,
                    Ok(_) => return Error::NotDir,
                    Err(Error::NotDir) => {}
                    Err(e) => return e,
                },
                Err(e) => return e,
            }
        }
        Error::NotDir
    }

    /// `path` must be a directory of the merged view.
    async fn require_dir(&self, path: &str) -> Result<()> {
        match self.find(path).await? {
            (m, _) if m.is_dir() => Ok(()),
            _ => Err(Error::NotDir),
        }
    }

    /// Create in the upper layer the ancestors of `path` that so far exist
    /// only in the lower layer. The caller has checked that the parent
    /// exists in the merged view.
    async fn ensure_parents(&self, path: &str) -> Result<()> {
        let parent = path::parent(path);
        if parent == "/" || matches!(self.upper.stat(parent).await, Ok(m) if m.is_dir()) {
            return Ok(());
        }
        for (i, _) in path.match_indices('/').skip(1) {
            let prefix = &path[..i];
            match self.upper.stat(prefix).await {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(Error::NotDir),
                Err(Error::NotFound) => match self.upper.mkdir(prefix).await {
                    Ok(()) | Err(Error::Exists) => {}
                    Err(e) => return Err(e),
                },
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Copy the ROM file `path` into the upper layer (see the module docs).
    async fn copy_up(&self, path: &str) -> Result<()> {
        let _lock = self.shadow_lock.lock().await;
        // Another task may have created the shadow while we waited.
        match self.upper.stat(path).await {
            Ok(_) => return Ok(()),
            Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        self.ensure_parents(path).await?;
        let tmp = format!("{path}{COW_SUFFIX}");
        let res = self.copy_file(path, &tmp).await;
        let res = match res {
            Ok(()) => self.upper.rename(&tmp, path).await,
            Err(e) => Err(e),
        };
        if res.is_err() {
            let _ = self.upper.remove(&tmp).await;
        }
        res
    }

    async fn copy_file(&self, from_lower: &str, to_upper: &str) -> Result<()> {
        let src = Held::new(
            &*self.lower,
            self.lower.open(from_lower, OpenFlags::READ).await?,
        );
        let dst = Held::new(
            &*self.upper,
            self.upper.open(to_upper, OpenFlags::CREATE_TRUNC).await?,
        );
        let mut buf = [0u8; COPY_BUF];
        loop {
            let n = self.lower.read(src.fh(), &mut buf).await?;
            if n == 0 {
                break;
            }
            let mut done = 0;
            while done < n {
                let k = self.upper.write(dst.fh(), &buf[done..n]).await?;
                if k == 0 {
                    return Err(Error::Io);
                }
                done += k;
            }
        }
        let _ = src.close().await;
        dst.close().await
    }

    /// True if the directory `path` of `fs` has no entries.
    async fn dir_is_empty(fs: &dyn FileSystem, path: &str) -> Result<bool> {
        let dir = Held::new(fs, fs.opendir(path).await?);
        let first = fs.readdir(dir.fh()).await?;
        let _ = dir.close().await;
        Ok(first.is_none())
    }

    /// The error for removing or replacing a directory that the ROM has.
    async fn rom_dir_error(&self, path: &str, upper_has_it: bool) -> Error {
        match Self::dir_is_empty(&*self.lower, path).await {
            Ok(false) => return Error::NotEmpty,
            Ok(true) => {}
            Err(e) => return e,
        }
        if upper_has_it {
            match Self::dir_is_empty(&*self.upper, path).await {
                Ok(false) => return Error::NotEmpty,
                Ok(true) => {}
                Err(e) => return e,
            }
        }
        Error::ReadOnly
    }

    fn insert(&self, h: Handle) -> Result<Fh> {
        self.handles.borrow_mut().insert(h)
    }
}

fn writable_view(mut m: Metadata) -> Metadata {
    m.readonly = false;
    m
}

#[async_trait(?Send)]
impl FileSystem for OverlayFs {
    fn fs_name(&self) -> &'static str {
        self.upper.fs_name()
    }

    async fn open(&self, path: &str, flags: OpenFlags) -> Result<Fh> {
        let (held, upper) = match self.find(path).await {
            Ok((_, Layer::Upper)) => (
                Held::new(&*self.upper, self.upper.open(path, flags).await?),
                true,
            ),
            Ok((m, Layer::Lower)) => {
                if m.is_dir() {
                    return Err(Error::IsDir);
                }
                if flags.contains(OpenFlags::CREATE) && flags.contains(OpenFlags::EXCL) {
                    return Err(Error::Exists);
                }
                if !flags.writable() {
                    (
                        Held::new(&*self.lower, self.lower.open(path, OpenFlags::READ).await?),
                        false,
                    )
                } else if flags.contains(OpenFlags::TRUNCATE) {
                    // The old content is not wanted: just create the shadow.
                    let _lock = self.shadow_lock.lock().await;
                    self.ensure_parents(path).await?;
                    let fh = self.upper.open(path, flags | OpenFlags::CREATE).await?;
                    (Held::new(&*self.upper, fh), true)
                } else {
                    // Boxed: the copy buffer should not make the future of
                    // every `open` call that large.
                    Box::pin(self.copy_up(path)).await?;
                    (
                        Held::new(&*self.upper, self.upper.open(path, flags).await?),
                        true,
                    )
                }
            }
            Err(Error::NotFound) if flags.contains(OpenFlags::CREATE) => {
                self.require_dir(path::parent(path)).await?;
                self.ensure_parents(path).await?;
                (
                    Held::new(&*self.upper, self.upper.open(path, flags).await?),
                    true,
                )
            }
            Err(e) => return Err(e),
        };
        let fh = self.insert(if upper {
            Handle::Upper(held.fh())
        } else {
            Handle::Lower(held.fh())
        })?;
        held.disarm();
        Ok(fh)
    }

    async fn read(&self, fh: Fh, buf: &mut [u8]) -> Result<usize> {
        match self.handle(fh)? {
            Handle::Upper(h) => self.upper.read(h, buf).await,
            Handle::Lower(h) => self.lower.read(h, buf).await,
            Handle::Dir(_) => Err(Error::IsDir),
        }
    }

    async fn write(&self, fh: Fh, buf: &[u8]) -> Result<usize> {
        match self.handle(fh)? {
            Handle::Upper(h) => self.upper.write(h, buf).await,
            // Only handles that were opened for reading refer to the ROM.
            Handle::Lower(_) | Handle::Dir(_) => Err(Error::BadHandle),
        }
    }

    async fn seek(&self, fh: Fh, pos: SeekFrom) -> Result<u64> {
        match self.handle(fh)? {
            Handle::Upper(h) => self.upper.seek(h, pos).await,
            Handle::Lower(h) => self.lower.seek(h, pos).await,
            Handle::Dir(_) => Err(Error::IsDir),
        }
    }

    async fn truncate(&self, fh: Fh, len: u64) -> Result<()> {
        match self.handle(fh)? {
            Handle::Upper(h) => self.upper.truncate(h, len).await,
            Handle::Lower(_) | Handle::Dir(_) => Err(Error::BadHandle),
        }
    }

    async fn sync(&self, fh: Fh) -> Result<()> {
        match self.handle(fh)? {
            Handle::Upper(h) => self.upper.sync(h).await,
            Handle::Lower(h) => self.lower.sync(h).await,
            Handle::Dir(_) => Ok(()),
        }
    }

    async fn fstat(&self, fh: Fh) -> Result<Metadata> {
        match self.handle(fh)? {
            Handle::Upper(h) => self.upper.fstat(h).await,
            Handle::Lower(h) => self.lower.fstat(h).await.map(writable_view),
            Handle::Dir(d) => match (d.upper, d.lower) {
                (Some(h), _) => self.upper.fstat(h).await,
                (None, Some(h)) => self.lower.fstat(h).await.map(writable_view),
                (None, None) => Err(Error::BadHandle),
            },
        }
    }

    async fn close(&self, fh: Fh) -> Result<()> {
        let h = self.handles.borrow_mut().remove(fh)?;
        match h {
            Handle::Upper(h) => self.upper.close(h).await,
            Handle::Lower(h) => self.lower.close(h).await,
            Handle::Dir(d) => {
                // If the task is cancelled while the first close is pending,
                // the second handle is still released.
                let lower = d.lower.map(|h| Held::new(&*self.lower, h));
                let first = match d.upper {
                    Some(h) => self.upper.close(h).await,
                    None => Ok(()),
                };
                let second = match lower {
                    Some(l) => l.close().await,
                    None => Ok(()),
                };
                first.and(second)
            }
        }
    }

    fn release(&self, fh: Fh) {
        let Ok(h) = self.handles.borrow_mut().remove(fh) else {
            return;
        };
        match h {
            Handle::Upper(h) => self.upper.release(h),
            Handle::Lower(h) => self.lower.release(h),
            Handle::Dir(d) => {
                if let Some(h) = d.upper {
                    self.upper.release(h);
                }
                if let Some(h) = d.lower {
                    self.lower.release(h);
                }
            }
        }
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        match self.find(path).await? {
            (m, Layer::Upper) => Ok(m),
            (m, Layer::Lower) => Ok(writable_view(m)),
        }
    }

    async fn opendir(&self, path: &str) -> Result<Fh> {
        let (meta, layer) = self.find(path).await?;
        if !meta.is_dir() {
            return Err(Error::NotDir);
        }
        let (upper, lower) = match layer {
            Layer::Upper => {
                let u = Held::new(&*self.upper, self.upper.opendir(path).await?);
                // Merge with the ROM directory of the same path, if any.
                let l = match self.lower.opendir(path).await {
                    Ok(fh) => Some(Held::new(&*self.lower, fh)),
                    Err(Error::NotFound) | Err(Error::NotDir) => None,
                    Err(e) => return Err(e),
                };
                (Some(u), l)
            }
            Layer::Lower => {
                let fh = self.lower.opendir(path).await?;
                (None, Some(Held::new(&*self.lower, fh)))
            }
        };
        let fh = self.insert(Handle::Dir(DirState {
            upper: upper.as_ref().map(Held::fh),
            lower: lower.as_ref().map(Held::fh),
            upper_done: upper.is_none(),
            path: Rc::from(path),
        }))?;
        if let Some(h) = upper {
            h.disarm();
        }
        if let Some(h) = lower {
            h.disarm();
        }
        Ok(fh)
    }

    async fn readdir(&self, fh: Fh) -> Result<Option<DirEntry>> {
        let d = match self.handle(fh)? {
            Handle::Dir(d) => d,
            _ => return Err(Error::NotDir),
        };
        if let (Some(u), false) = (d.upper, d.upper_done) {
            if let Some(e) = self.upper.readdir(u).await? {
                return Ok(Some(e));
            }
            if let Ok(Handle::Dir(st)) = self.handles.borrow_mut().get_mut(fh) {
                st.upper_done = true;
            }
        }
        let Some(l) = d.lower else {
            return Ok(None);
        };
        while let Some(mut e) = self.lower.readdir(l).await? {
            if d.upper.is_some() {
                // Already listed if the upper layer has this name.
                match self.upper.stat(&path::join(&d.path, &e.name)).await {
                    Ok(_) => continue,
                    Err(Error::NotFound) => {}
                    Err(err) => return Err(err),
                }
            }
            e.meta = writable_view(e.meta);
            return Ok(Some(e));
        }
        Ok(None)
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        match self.find(path).await {
            Ok(_) => Err(Error::Exists),
            Err(Error::NotFound) => {
                self.require_dir(path::parent(path)).await?;
                self.ensure_parents(path).await?;
                self.upper.mkdir(path).await
            }
            Err(e) => Err(e),
        }
    }

    async fn remove(&self, path: &str) -> Result<()> {
        match self.upper.stat(path).await {
            Ok(m) if m.is_dir() => {
                if matches!(self.lower.stat(path).await, Ok(lm) if lm.is_dir()) {
                    return Err(self.rom_dir_error(path, true).await);
                }
                self.upper.remove(path).await
            }
            // A plain upper file, or a shadow: the ROM version comes back.
            Ok(_) => self.upper.remove(path).await,
            Err(Error::NotFound) => match self.lower.stat(path).await {
                Ok(m) if m.is_dir() => Err(self.rom_dir_error(path, false).await),
                Ok(_) => Err(Error::ReadOnly),
                Err(Error::NotDir) => Err(self.missing_or_not_dir(path).await),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let (src, _) = self.find(from).await?;
        if self.lower.stat(from).await.is_ok() {
            return Err(Error::ReadOnly);
        }
        match self.find(to).await {
            Ok((dst, layer)) => match (src.is_dir(), dst.is_dir()) {
                (false, true) => return Err(Error::IsDir),
                (true, false) => return Err(Error::NotDir),
                (true, true) => {
                    if matches!(self.lower.stat(to).await, Ok(m) if m.is_dir()) {
                        return Err(self.rom_dir_error(to, layer == Layer::Upper).await);
                    }
                }
                (false, false) => {}
            },
            Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        self.require_dir(path::parent(to)).await?;
        self.ensure_parents(to).await?;
        self.upper.rename(from, to).await
    }

    async fn statvfs(&self) -> Result<FsStats> {
        self.upper.statvfs().await
    }

    async fn set_mtime(&self, path: &str, unix: u64) -> Result<()> {
        match self.find(path).await? {
            (_, Layer::Upper) => self.upper.set_mtime(path, unix).await,
            (_, Layer::Lower) => Err(Error::ReadOnly),
        }
    }
}
