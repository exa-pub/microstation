//! `FlashFs`: the flash filesystem backend. littlefs v2 (on-disk compatible
//! with the C implementation) on top of a [`BlockDevice`], through the
//! pure-Rust port `littlefs-rust-core`.
//!
//! # Semantics beyond the [`FileSystem`] contract
//!
//! - **Power-loss safety** is littlefs': every metadata update is an atomic
//!   commit and file data is copy-on-write. A file's new content (and its
//!   new size and mtime) becomes durable *in one step* at `sync`/`close`;
//!   after a power cut a file is either as of its last completed
//!   `sync`/`close` or, for the operation that was interrupted, as of that
//!   one. In particular `open(CREATE|TRUNCATE)`, write, `close` replaces
//!   the content atomically: a cut before `close` returns leaves the old
//!   content (a newly created file is left empty). `rename` is atomic,
//!   also when it replaces a file.
//! - **Shared open files.** All handles of one file share one littlefs file
//!   object; each handle only has its own position and access mode. A
//!   reader therefore sees what a concurrent writer has written
//!   immediately, like on Unix (and like `MemFs`), not just the last synced
//!   state; `stat` and `readdir` report the current size of an open file.
//!   Durability is unchanged: only `sync`/`close` of a *writable* handle
//!   commits.
//! - **`remove`/`rename` of an open file** (as source or as the replaced
//!   destination) fail with `Busy`. Directories that contain open files
//!   can be renamed; an open directory handle whose directory is removed
//!   simply reports end of directory.
//! - **No space.** A `write` that runs out of space is short (`Ok(n)` with
//!   the first `n` bytes stored) or fails with `NoSpace` without changing
//!   the file; what was written before stays valid and is committed by
//!   `close`. If `sync`/`close` of the last writable handle itself fails
//!   (`NoSpace` while committing, `Io`), the changes since the last
//!   successful `sync` are lost and the file keeps its last committed
//!   content. Overwriting in the middle of a file needs free space for
//!   the rewritten tail (copy-on-write); until that space is there even
//!   reads of such a half-rewritten open file can fail with `NoSpace`.
//! - **I/O errors.** When the block device reports an error (other than a
//!   bad block, which littlefs routes around) what littlefs holds in RAM
//!   can no longer be trusted. The failing call returns `Io` and the
//!   filesystem remounts itself from flash, which is consistent as after
//!   a power cut. Handles that were open at that moment only report `Io`
//!   from then on and must be closed; their uncommitted data is lost.
//!   Everything else carries on. While the device keeps failing, every
//!   call fails with `Io`.
//! - **Modification times** are stored as Unix seconds (u32, little
//!   endian) in the littlefs custom attribute `0x74` (`'t'`), written in
//!   the same commit as the file content, and for directories at `mkdir`.
//!   A directory's mtime does not change when entries are added or
//!   removed. Files written by other littlefs tools have mtime 0.
//! - **Limits**: names up to 255 bytes, files up to 2 GiB - 1. (An entry
//!   must fit into one metadata block: with blocks much smaller than the
//!   4 KiB of the real device, long names fail with `NoSpace`.)
//!
//! # Memory
//!
//! See [`FlashConfig`]. Everything is allocated from the global allocator
//! (buffers of `cache_size` bytes; the firmware's allocator may place them
//! in PSRAM, see the buffer note on [`BlockDevice`]).
//!
//! # littlefs underneath
//!
//! The filesystem code is `littlefs-rust-core` 0.1.0, a function-by-function
//! Rust port of C littlefs 2.9, vendored in `vendor/littlefs-rust-core`
//! with a handful of fixes (`vendor/littlefs-rust-core.patch` lists
//! them). Images are interchangeable with the C implementation
//! (`tests/c/lfs_check.c`).
//! This adapter also works around behaviour of littlefs itself, each at
//! the place marked in the code:
//!
//! - a rename interrupted between its two commits hides the *next* entry
//!   of the source directory until the first write (`heal`);
//! - a rename whose first commit fails leaves a note in RAM that makes a
//!   later commit delete the source file (`scrub`, `rescan_gstate`);
//! - a failed commit leaves the global program cache dirty (`scrub`);
//! - after an I/O error the state in RAM is unreliable (`recover`);
//! - a failed `lfs_file_close` leaves the file linked (port only,
//!   `drop_ref`);
//! - "no space" while creating a file is reported as "name too long";
//!   a directory can be renamed into itself.
//!
//! # Cooperation
//!
//! The block device is synchronous, so every trait method completes
//! without waiting. A method that programmed or erased flash yields to the
//! executor once before returning, so that a long copy does not starve
//! other tasks. No lock is held across that yield.

use alloc::alloc::{alloc_zeroed, dealloc, Layout};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ffi::c_void;
use core::ptr::{self, addr_of_mut, NonNull};

use async_trait::async_trait;
use littlefs_rust_core as lfs;
use littlefs_rust_core::lfs_type::lfs_open_flags::{
    LFS_F_DIRTY, LFS_F_ERRED, LFS_O_CREAT, LFS_O_EXCL, LFS_O_RDWR, LFS_O_TRUNC,
};
use littlefs_rust_core::lfs_type::lfs_type::{LFS_TYPE_DIR, LFS_TYPE_USERATTR};
use littlefs_rust_core::lfs_type::lfs_whence_flags::LFS_SEEK_SET;
use littlefs_rust_core::{Lfs, LfsAttr, LfsConfig, LfsDir, LfsFile, LfsFileConfig, LfsInfo};

use crate::nor::{BlockDevice, BlockError};
use crate::{
    Clock, DirEntry, Error, Fh, FileSystem, FileType, FsStats, HandleTable, Metadata, OpenFlags,
    Result, SeekFrom,
};

/// littlefs custom attribute type that holds the modification time.
pub const ATTR_MTIME: u8 = 0x74;
/// Longest file name in bytes.
pub const NAME_MAX: usize = 255;

// Error codes littlefs-rust-core does not re-export.
const LFS_ERR_BADF: i32 = -9;
const LFS_ERR_FBIG: i32 = -27;

/// Tuning of a [`FlashFs`]. The geometry (block size and count) comes from
/// the [`BlockDevice`].
///
/// RAM use, with the defaults in parentheses (measured with `examples/flash_metrics.rs`):
/// - mounted, idle: `2 * cache_size + lookahead_size` bytes of buffers in
///   one allocation, plus about 250 bytes of state (**~900 bytes**);
/// - per open file (not per handle): `cache_size` plus about 150 bytes and
///   the path (**~420 bytes**); further handles on the same file are free;
/// - per handle: 24 bytes in the handle table; a directory handle about
///   60 bytes plus its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashConfig {
    /// Granularity of reads in bytes. Offsets and lengths passed to
    /// `BlockDevice::read` are multiples of it, and a cache is filled
    /// with at least this much at a time. Where a read call is expensive
    /// compared to the bytes it transfers (SPI flash), make it large.
    pub read_size: u32,
    /// Granularity of programs in bytes. Every metadata commit is padded
    /// to a multiple of it, so small values waste less of a metadata block
    /// per commit (fewer compactions and erases); it is also the number
    /// of bytes after the last commit that are checked for being erased.
    pub prog_size: u32,
    /// Size of each cache (one for reading, one for programming, one per
    /// open file). A multiple of `read_size` and `prog_size` and a divisor
    /// of the block size. Files up to `min(cache_size, block_size / 8)`
    /// bytes are stored inline in their directory's metadata block and
    /// need no data block; it is also the largest single program.
    pub cache_size: u32,
    /// Bytes of the free-block bitmap; each byte tracks 8 blocks. When the
    /// window is used up the whole filesystem tree is walked once to fill
    /// the next one.
    pub lookahead_size: u32,
    /// Erase cycles of a metadata block before its content is moved to a
    /// fresh block (wear levelling); -1 disables that. Smaller spreads
    /// wear more evenly but moves metadata more often.
    pub block_cycles: i32,
    /// Maximum number of open handles (files and directories together).
    pub max_handles: u16,
}

impl FlashConfig {
    /// Defaults for the 4 KiB-sector SPI NOR flash of the ESP32, chosen
    /// with `examples/flash_metrics.rs` (run it for the numbers).
    ///
    /// - `cache_size` 256: one flash page, so one page program per cache
    ///   flush; files up to 256 bytes are inline. 512 would make files up
    ///   to 512 bytes inline at twice the RAM and no other gain.
    /// - `read_size` 256 (= `cache_size`): littlefs walks metadata logs
    ///   backwards tag by tag; with a small read size every tag is one
    ///   device call, and a flash read costs about the same for 4 bytes
    ///   as for 256 (the call overhead dominates). 256 cuts the number of
    ///   calls by 8 compared to 4, for 1.7 times the bytes.
    /// - `prog_size` 16: commits are padded to it (1 % more programmed
    ///   bytes than with 4) and littlefs checks that many bytes after the
    ///   last commit for being erased before appending, i.e. it is the
    ///   window in which the remains of a commit torn by a power cut are
    ///   detected without relying on the read-back check.
    /// - `lookahead_size` 128: a window of 1024 blocks (4 MiB) per walk of
    ///   the tree; a nearly full 12 MiB partition needs 3 walks to find
    ///   its free blocks instead of 12. Clamped to what the device needs.
    /// - `block_cycles` 500: within the 100-1000 littlefs recommends; a
    ///   metadata block is erased about once per 150 commits, so a pair
    ///   stays in place for some 150 000 commits before it moves on.
    pub const fn esp32_nor() -> FlashConfig {
        FlashConfig {
            read_size: 256,
            prog_size: 16,
            cache_size: 256,
            lookahead_size: 128,
            block_cycles: 500,
            max_handles: 24,
        }
    }

    /// Check the configuration against a device geometry.
    pub fn check(&self, block_size: u32, block_count: u32) -> Result<()> {
        let ok = self.read_size > 0
            && self.prog_size > 0
            && self.cache_size > 0
            && self.cache_size.is_multiple_of(self.read_size)
            && self.cache_size.is_multiple_of(self.prog_size)
            && (128..=1 << 24).contains(&block_size)
            && block_size.is_multiple_of(self.cache_size)
            && (2..=1 << 24).contains(&block_count)
            && self.lookahead_size > 0
            && self.lookahead_size <= 1 << 16
            && self.block_cycles != 0
            && self.max_handles > 0;
        if ok {
            Ok(())
        } else {
            Err(Error::Invalid)
        }
    }
}

impl Default for FlashConfig {
    fn default() -> FlashConfig {
        FlashConfig::esp32_nor()
    }
}

fn map_err(code: i32) -> Error {
    match code {
        lfs::LFS_ERR_IO => Error::Io,
        lfs::LFS_ERR_CORRUPT => Error::Corrupt,
        lfs::LFS_ERR_NOENT => Error::NotFound,
        lfs::LFS_ERR_EXIST => Error::Exists,
        lfs::LFS_ERR_NOTDIR => Error::NotDir,
        lfs::LFS_ERR_ISDIR => Error::IsDir,
        lfs::LFS_ERR_NOTEMPTY => Error::NotEmpty,
        LFS_ERR_BADF => Error::BadHandle,
        LFS_ERR_FBIG => Error::FileTooBig,
        lfs::LFS_ERR_INVAL => Error::Invalid,
        lfs::LFS_ERR_NOSPC => Error::NoSpace,
        // Only raised when littlefs cannot allocate a file buffer, which
        // this adapter always supplies; `vfs::Error` has no ENOMEM.
        lfs::LFS_ERR_NOMEM => Error::TooManyOpen,
        lfs::LFS_ERR_NAMETOOLONG => Error::NameTooLong,
        lfs::LFS_ERR_NOATTR => Error::NotFound,
        _ => Error::Io,
    }
}

/// Errors that can strike a multi-commit operation (rename, removal of a
/// directory) after its first commit, i.e. when it may already have taken
/// effect. Everything else is detected before anything is written.
fn failed_midway(code: i32) -> bool {
    matches!(
        code,
        lfs::LFS_ERR_IO | lfs::LFS_ERR_NOSPC | lfs::LFS_ERR_CORRUPT
    )
}

/// A heap buffer with a stable address that is only ever accessed through
/// raw pointers (littlefs keeps pointers into it).
struct RawBuf {
    ptr: NonNull<u8>,
    len: usize,
}

impl RawBuf {
    fn new(len: usize) -> Option<RawBuf> {
        let layout = Layout::from_size_align(len.max(1), 4).ok()?;
        // SAFETY: the layout has a non-zero size.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
        Some(RawBuf { ptr, len })
    }
}

impl Drop for RawBuf {
    fn drop(&mut self) {
        if let Ok(layout) = Layout::from_size_align(self.len.max(1), 4) {
            // SAFETY: allocated in `new` with this very layout.
            unsafe { dealloc(self.ptr.as_ptr(), layout) }
        }
    }
}

/// What the block-device callbacks get through `LfsConfig::context`.
struct Ctx<D> {
    dev: D,
    /// Number of program and erase calls, to know when to yield.
    mutations: u32,
    /// The device reported an I/O error since this was last cleared.
    io_failed: bool,
}

impl<D> Ctx<D> {
    fn code(&mut self, r: core::result::Result<(), BlockError>) -> i32 {
        match r {
            Ok(()) => 0,
            // littlefs treats CORRUPT from prog/erase as "bad block": it
            // moves the data elsewhere and retries.
            Err(BlockError::BadBlock) => lfs::LFS_ERR_CORRUPT,
            Err(BlockError::Io | BlockError::OutOfRange) => {
                self.io_failed = true;
                lfs::LFS_ERR_IO
            }
        }
    }
}

/// Everything littlefs holds pointers to. Lives in one heap allocation
/// that is created by `Core::create`, only accessed through the raw
/// pointer, and freed by `Core::destroy`.
struct Core<D> {
    lfs: Lfs,
    cfg: LfsConfig,
    ctx: Ctx<D>,
    /// Read cache, program cache and lookahead bitmap, in this order.
    _bufs: RawBuf,
}

// The four callbacks. SAFETY (all): littlefs calls them with the `cfg`
// pointer it was mounted with, whose `context` is the `Ctx<D>` inside the
// live `Core<D>`; no other reference to that `Ctx` exists while a littlefs
// call is running (see `Inner::with_device`). The buffer is valid for
// `size` bytes by littlefs' contract.

unsafe extern "C" fn cb_read<D: BlockDevice>(
    cfg: *const LfsConfig,
    block: u32,
    off: u32,
    buffer: *mut u8,
    size: u32,
) -> i32 {
    let ctx = &mut *((*cfg).context as *mut Ctx<D>);
    let buf = core::slice::from_raw_parts_mut(buffer, size as usize);
    let r = ctx.dev.read(block, off, buf);
    ctx.code(r)
}

unsafe extern "C" fn cb_prog<D: BlockDevice>(
    cfg: *const LfsConfig,
    block: u32,
    off: u32,
    buffer: *const u8,
    size: u32,
) -> i32 {
    let ctx = &mut *((*cfg).context as *mut Ctx<D>);
    ctx.mutations = ctx.mutations.wrapping_add(1);
    let data = core::slice::from_raw_parts(buffer, size as usize);
    let r = ctx.dev.write(block, off, data);
    ctx.code(r)
}

unsafe extern "C" fn cb_erase<D: BlockDevice>(cfg: *const LfsConfig, block: u32) -> i32 {
    let ctx = &mut *((*cfg).context as *mut Ctx<D>);
    ctx.mutations = ctx.mutations.wrapping_add(1);
    let r = ctx.dev.erase(block);
    ctx.code(r)
}

unsafe extern "C" fn cb_sync<D: BlockDevice>(cfg: *const LfsConfig) -> i32 {
    let ctx = &mut *((*cfg).context as *mut Ctx<D>);
    let r = ctx.dev.sync();
    ctx.code(r)
}

impl<D: BlockDevice> Core<D> {
    /// Allocate the core for `dev`. The configuration must have passed
    /// `FlashConfig::check` (littlefs only debug-asserts it).
    fn create(dev: D, cfg: &FlashConfig) -> core::result::Result<NonNull<Core<D>>, (Error, D)> {
        let cache = cfg.cache_size as usize;
        // No point in a bitmap larger than the device.
        let lookahead = cfg
            .lookahead_size
            .min(dev.block_count().div_ceil(8).next_multiple_of(4));
        let Some(bufs) = RawBuf::new(2 * cache + lookahead as usize) else {
            return Err((Error::TooManyOpen, dev));
        };
        let base = bufs.ptr.as_ptr();
        let lfs_cfg = LfsConfig {
            context: ptr::null_mut(),
            read: Some(cb_read::<D>),
            prog: Some(cb_prog::<D>),
            erase: Some(cb_erase::<D>),
            sync: Some(cb_sync::<D>),
            read_size: cfg.read_size,
            prog_size: cfg.prog_size,
            block_size: dev.block_size(),
            block_count: dev.block_count(),
            block_cycles: cfg.block_cycles,
            cache_size: cfg.cache_size,
            lookahead_size: lookahead,
            // 0 = littlefs default (compact when a metadata block is ~88% full).
            compact_thresh: 0,
            read_buffer: base as *mut c_void,
            // SAFETY: both offsets are inside the allocation made above.
            prog_buffer: unsafe { base.add(cache) } as *mut c_void,
            lookahead_buffer: unsafe { base.add(2 * cache) } as *mut c_void,
            name_max: NAME_MAX as u32,
            file_max: 0,
            attr_max: 0,
            metadata_max: 0,
            inline_max: 0,
        };
        let core = Box::into_raw(Box::new(Core {
            // SAFETY: `Lfs` is a plain C struct of integers and raw
            // pointers; all-zero is a valid value (littlefs' own tests
            // start from it) and `lfs_mount`/`lfs_format` initialise it.
            lfs: unsafe { core::mem::zeroed() },
            cfg: lfs_cfg,
            ctx: Ctx {
                dev,
                mutations: 0,
                io_failed: false,
            },
            _bufs: bufs,
        }));
        // SAFETY: `core` was just produced by `Box::into_raw`.
        unsafe {
            (*core).cfg.context = addr_of_mut!((*core).ctx) as *mut c_void;
            Ok(NonNull::new_unchecked(core))
        }
    }

    /// Free the core and give the device back.
    ///
    /// SAFETY: `core` must come from `create`, must not be used afterwards
    /// and no littlefs object may still point into it.
    unsafe fn destroy(core: NonNull<Core<D>>) -> D {
        let core = Box::from_raw(core.as_ptr());
        let Core { ctx, .. } = *core;
        ctx.dev
    }
}

/// One open file, shared by all handles that have it open.
struct OpenFile {
    file: LfsFile,
    fcfg: LfsFileConfig,
    attr: LfsAttr,
    /// Storage of the mtime attribute `attr` points to.
    mtime_le: [u8; 4],
    _cache: RawBuf,
    /// Canonical path, to find the file again and to refuse its removal.
    path: String,
    /// Number of handles.
    refs: u32,
    /// There are changes that have not been committed yet.
    modified: bool,
    /// Time of the last modification (valid while `modified`).
    mtime: u32,
    /// The filesystem was remounted after an I/O error: the littlefs
    /// object is void, the handles only remain to be closed.
    dead: bool,
}

impl OpenFile {
    fn alloc(cache_size: u32, path: &str) -> Option<NonNull<OpenFile>> {
        let cache = RawBuf::new(cache_size as usize)?;
        let buffer = cache.ptr.as_ptr() as *mut c_void;
        let of = Box::into_raw(Box::new(OpenFile {
            // SAFETY: all-zero is a valid `LfsFile` (integers, bools and
            // null pointers); `lfs_file_opencfg` initialises it.
            file: unsafe { core::mem::zeroed() },
            fcfg: LfsFileConfig {
                buffer,
                attrs: ptr::null_mut(),
                // 0 until the first modification, so that a handle that
                // never writes does not commit anything on close.
                attr_count: 0,
            },
            attr: LfsAttr {
                type_: ATTR_MTIME,
                buffer: ptr::null_mut(),
                size: 4,
            },
            mtime_le: [0; 4],
            _cache: cache,
            path: String::from(path),
            refs: 0,
            modified: false,
            mtime: 0,
            dead: false,
        }));
        // SAFETY: `of` was just produced by `Box::into_raw`; the pointers
        // stored stay inside that allocation, which never moves.
        unsafe {
            (*of).attr.buffer = addr_of_mut!((*of).mtime_le) as *mut c_void;
            (*of).fcfg.attrs = addr_of_mut!((*of).attr);
            Some(NonNull::new_unchecked(of))
        }
    }
}

/// One open directory handle.
struct OpenDir {
    /// Null when the slot is free, the directory has been removed, or
    /// the handle was lost to an I/O error (`failed`).
    dir: *mut LfsDir,
    path: String,
    used: bool,
    failed: bool,
}

#[derive(Clone, Copy)]
enum Handle {
    File {
        /// Index into `Inner::files`.
        slot: usize,
        pos: u64,
        flags: OpenFlags,
    },
    Dir {
        /// Index into `Inner::dirs`.
        slot: usize,
    },
}

/// A canonical absolute path (no empty, `.` or `..` components, no
/// trailing slash except for the root) with a terminating NUL.
struct CPath {
    bytes: Vec<u8>,
    /// Canonical prefix length before the first over-long component, and
    /// whether that component is the last one.
    long: Option<(usize, bool)>,
}

impl CPath {
    fn parse(path: &str) -> Result<CPath> {
        let mut bytes = Vec::with_capacity(path.len() + 2);
        let mut long = None;
        let mut comps = path.split('/').filter(|c| !c.is_empty()).peekable();
        while let Some(comp) = comps.next() {
            if comp == "." || comp == ".." || comp.as_bytes().contains(&0) {
                return Err(Error::Invalid);
            }
            if comp.len() > NAME_MAX && long.is_none() {
                long = Some((bytes.len(), comps.peek().is_none()));
            }
            bytes.push(b'/');
            bytes.extend_from_slice(comp.as_bytes());
        }
        if bytes.is_empty() {
            bytes.push(b'/');
        }
        bytes.push(0);
        Ok(CPath { bytes, long })
    }

    fn from_prefix(bytes: &[u8]) -> CPath {
        let mut v = Vec::with_capacity(bytes.len() + 2);
        v.extend_from_slice(bytes);
        if v.is_empty() {
            v.push(b'/');
        }
        v.push(0);
        CPath {
            bytes: v,
            long: None,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.bytes.len() - 1]
    }

    fn as_str(&self) -> &str {
        // Built from pieces of a `&str` cut at '/' boundaries.
        core::str::from_utf8(self.as_bytes()).unwrap_or("/")
    }

    fn ptr(&self) -> *const u8 {
        self.bytes.as_ptr()
    }

    fn is_root(&self) -> bool {
        self.bytes.len() == 2
    }

    fn name_len(&self) -> usize {
        let b = self.as_bytes();
        b.len() - b.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1)
    }
}

/// True if `path` is `dir` itself or lies below it.
fn is_under(path: &str, dir: &str) -> bool {
    match path.strip_prefix(dir) {
        Some(rest) => rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

/// Replace the leading `from` of `path` (which `is_under(path, from)`) by `to`.
fn rebase(path: &str, from: &str, to: &str) -> String {
    let mut s = String::with_capacity(to.len() + path.len() - from.len());
    s.push_str(to);
    s.push_str(&path[from.len()..]);
    s
}

struct Inner<D: BlockDevice> {
    /// Null after `teardown`.
    core: *mut Core<D>,
    cfg: FlashConfig,
    /// False while the device does not respond (see `recover`).
    mounted: bool,
    /// A commit failed: littlefs' global state must be reread (`scrub`).
    commit_failed: bool,
    /// `heal` could not finish (no space): there may be an interrupted
    /// rename or orphans left to deal with.
    unsettled: bool,
    files: Vec<*mut OpenFile>,
    dirs: Vec<OpenDir>,
    handles: HandleTable<Handle>,
}

// Inside `Inner` the following invariants make the `unsafe` blocks sound:
// - `core` is a live `Core<D>` from `Core::create` (until `teardown`,
//   after which no method runs). While `mounted`, `lfs_mount` succeeded
//   on it; otherwise no littlefs function is called (`enter`);
// - every non-null entry of `files` is a live `OpenFile` from
//   `OpenFile::alloc`. Unless it is `dead`, littlefs has it open (it is
//   linked in `lfs.mlist`); a dead one is never passed to littlefs;
// - every non-null `OpenDir::dir` is a live boxed `LfsDir` that littlefs
//   has open;
// - littlefs objects are only touched through raw pointers and never
//   moved; nothing runs concurrently (`&mut self`, single thread).
//
// The `lfs_*` entry points of littlefs-rust-core are declared as safe
// functions although they dereference the raw pointers they are given;
// every call below relies on these invariants and on paths being
// NUL-terminated (`CPath`).
impl<D: BlockDevice> Inner<D> {
    fn lfs(&self) -> *mut Lfs {
        // SAFETY: `core` is live; only a place projection.
        unsafe { addr_of_mut!((*self.core).lfs) }
    }

    fn mutations(&self) -> u32 {
        // SAFETY: `core` is live and no littlefs call is running.
        unsafe { (*self.core).ctx.mutations }
    }

    fn file_max(&self) -> u64 {
        // SAFETY: as above.
        unsafe { (*self.core).lfs.file_max as u64 }
    }

    fn find_open(&self, path: &str) -> Option<usize> {
        self.files.iter().position(|&p| {
            // SAFETY: non-null entries are live.
            !p.is_null() && unsafe { !(*p).dead && (*p).path == path }
        })
    }

    fn open_file_count(&self) -> usize {
        self.files.iter().filter(|p| !p.is_null()).count()
    }

    /// Remove `node` (an `LfsFile` or `LfsDir`) from littlefs' list of open
    /// objects if it is still linked. Called before freeing one, as a
    /// second line of defence against a dangling list entry.
    fn unlink(&mut self, node: *mut c_void) {
        // SAFETY: the list consists of live objects (invariant); `LfsFile`
        // and `LfsDir` start with the list node (`repr(C)`), so comparing
        // addresses identifies the entry.
        unsafe {
            let mut link = addr_of_mut!((*self.core).lfs.mlist);
            while !(*link).is_null() {
                if *link as *mut c_void == node {
                    *link = (**link).next;
                    return;
                }
                link = addr_of_mut!((**link).next);
            }
        }
    }

    /// Clean up littlefs' global state after an operation failed
    /// (typically with `NoSpace`). littlefs does not do it itself:
    ///
    /// - **Program cache.** Between operations it is empty, every commit
    ///   ends by flushing it. A commit that fails half way (for example an
    ///   entry that cannot fit into a metadata block) leaves its unwritten
    ///   remainder there; the next user would find a cache that belongs to
    ///   another block (a debug assertion in `lfs_bd_prog`; in release
    ///   builds a file being moved out of its metadata block would inherit
    ///   it). The read cache is dropped along with it, which is always
    ///   safe.
    /// - **Global state** (`commit_failed`). `lfs_rename` and friends note
    ///   their intention ("entry N of directory D is being moved", "there
    ///   are orphans") in `lfs.gstate` before their first commit and do
    ///   not take it back when that commit fails. The next successful
    ///   commit anywhere would write the stale intention to flash, and
    ///   the *source of a rename that never happened would be deleted* as
    ///   an "unfinished move" (C littlefs 2.9 does exactly that). Nor can
    ///   `lfs.gdisk`, littlefs' idea of what flash says, be trusted then:
    ///   a commit that split a metadata block may have recorded the state
    ///   in a half that was never linked. So read it again from flash.
    fn scrub(&mut self) {
        const LFS_BLOCK_NULL: u32 = u32::MAX;
        // SAFETY: `core` is live and no littlefs call is running.
        unsafe {
            let l = addr_of_mut!((*self.core).lfs);
            (*l).pcache.block = LFS_BLOCK_NULL;
            (*l).rcache.block = LFS_BLOCK_NULL;
        }
        if self.commit_failed {
            self.commit_failed = false;
            self.rescan_gstate();
        }
    }

    /// Recompute littlefs' global state from flash, the way `lfs_mount`
    /// does: XOR of the MOVESTATE deltas of all metadata pairs. An I/O
    /// error on the way is dealt with by `leave` (`recover`).
    fn rescan_gstate(&mut self) {
        const LFS_BLOCK_NULL: u32 = u32::MAX;
        const LFS_TYPE_MOVESTATE: u32 = 0x7ff;
        let l = self.lfs();
        let mut tag = 0u32;
        let mut pair = [0u32; 2];
        // SAFETY: `core` is live; `LfsMdir` is plain data that
        // `lfs_dir_fetch` fills; the buffer is 12 bytes, as announced.
        unsafe {
            let mut dir: lfs::LfsMdir = core::mem::zeroed();
            dir.tail = [0, 1];
            let mut steps = 0u32;
            while dir.tail[0] != LFS_BLOCK_NULL && dir.tail[1] != LFS_BLOCK_NULL {
                steps += 1;
                if steps > (*l).block_count {
                    return; // a cycle: leave things as they are
                }
                let tail = dir.tail;
                if lfs::lfs_dir_fetch(l, &mut dir, &tail) != 0 {
                    return;
                }
                let mut delta = [0u32; 3];
                let res = lfs::lfs_dir_get(
                    l,
                    &dir,
                    lfs::lfs_mktag(0x7ff, 0, 0),
                    lfs::lfs_mktag(LFS_TYPE_MOVESTATE, 0, 12),
                    delta.as_mut_ptr() as *mut c_void,
                );
                if res >= 0 {
                    tag ^= u32::from_le(delta[0]);
                    pair[0] ^= u32::from_le(delta[1]);
                    pair[1] ^= u32::from_le(delta[2]);
                } else if res != lfs::LFS_ERR_NOENT {
                    return;
                }
            }
            if tag != 0 || pair != [0, 0] {
                // As `lfs_mount`: an invalid tag means "orphans, found
                // after a power loss".
                tag = tag.wrapping_add(tag >> 31);
            }
            (*l).gstate.tag = tag;
            (*l).gstate.pair = pair;
            (*l).gdisk = (*l).gstate;
            (*l).gdelta.tag = 0;
            (*l).gdelta.pair = [0, 0];
        }
    }

    /// Map the error of a littlefs call that commits metadata, noting
    /// that its global state needs cleaning up (see `scrub`).
    fn commit_err(&mut self, rc: i32) -> Error {
        if matches!(
            rc,
            lfs::LFS_ERR_NOSPC | lfs::LFS_ERR_CORRUPT | lfs::LFS_ERR_NAMETOOLONG
        ) {
            self.commit_failed = true;
        }
        map_err(rc)
    }

    fn io_failed(&self) -> bool {
        // SAFETY: `core` is live and no littlefs call is running.
        unsafe { (*self.core).ctx.io_failed }
    }

    /// (Re)mount after an I/O error. On success the filesystem is as a
    /// reboot would find it.
    fn remount(&mut self) -> bool {
        // SAFETY: `core` is live; nothing of littlefs points into the old
        // `Lfs` any more (`recover` voided every open object), so it can
        // be reinitialised. `lfs_mount` sets up the caches again.
        unsafe {
            let c = self.core;
            self.commit_failed = false;
            (*c).ctx.io_failed = false;
            (*c).lfs = core::mem::zeroed();
            let rc = lfs::lfs_mount(addr_of_mut!((*c).lfs), ptr::addr_of!((*c).cfg));
            self.mounted = rc == 0;
            if self.mounted {
                self.mounted = self.heal().is_ok();
            }
            (*c).ctx.io_failed = false;
        }
        self.mounted
    }

    /// The block device reported an I/O error during the last operation.
    /// What littlefs holds in RAM (global state, cached metadata, open
    /// files) may then be ahead of or behind the flash and must not be
    /// used any more - continuing can destroy data (for example the
    /// repair of a rename that did in fact complete deletes an innocent
    /// entry). What is on flash is consistent, as after a power cut. So:
    /// void every open object and mount again. Open handles stay valid as
    /// handles but only report `Io` until they are closed.
    fn recover(&mut self) {
        for &of in &self.files {
            if !of.is_null() {
                // SAFETY: non-null entries are live.
                unsafe { (*of).dead = true };
            }
        }
        for d in self.dirs.iter_mut() {
            if !d.dir.is_null() {
                // SAFETY: a live boxed `LfsDir`; littlefs' list of open
                // objects is discarded by the remount below.
                unsafe { drop(Box::from_raw(d.dir)) };
                d.dir = ptr::null_mut();
                d.failed = true;
            }
        }
        if !self.remount() {
            log::error!("flashfs: block device failure, filesystem offline");
        }
    }

    /// Before every operation: make sure littlefs is usable.
    fn enter(&mut self) -> Result<()> {
        if self.mounted || self.remount() {
            Ok(())
        } else {
            Err(Error::Io)
        }
    }

    /// At the end of every operation: whatever failed in there, leave no
    /// half-written commit behind.
    fn leave(&mut self, failed: bool) {
        // SAFETY: `core` is live and no littlefs call is running.
        if unsafe { (*self.core).ctx.io_failed } {
            self.recover();
            return;
        }
        if failed {
            self.scrub();
        }
        // SAFETY: as above.
        debug_assert!(
            !self.mounted || unsafe { (*self.core).lfs.pcache.block } == u32::MAX,
            "littlefs left data in its program cache after a successful operation"
        );
    }

    fn is_dead(&self, slot: usize) -> bool {
        // SAFETY: slots referenced by handles are live.
        unsafe { (*self.files[slot]).dead }
    }

    /// Finish what an interrupted rename or directory removal left behind
    /// (littlefs' "pending move" and "orphans"). littlefs itself does this
    /// lazily before the next *write*; until then its read paths hide the
    /// directory entry that follows the source of a pending move (also in
    /// the C implementation: `lfs_dir_getslice` answers NOENT for it). So
    /// this runs at mount, before every lookup and after a failed rename
    /// or remove. It costs three flag tests when there is nothing to do.
    /// Running out of space is not reported, the next call tries again;
    /// an I/O error ends the operation (see `recover`).
    fn heal(&mut self) -> Result<()> {
        let rc = lfs::lfs_fs_mkconsistent(self.lfs());
        self.unsettled = rc < 0;
        if rc < 0 {
            if self.io_failed() {
                return Err(Error::Io);
            }
            let _ = self.commit_err(rc);
            self.scrub();
        }
        Ok(())
    }

    /// After a multi-commit operation failed with an error that can strike
    /// between its commits: bring littlefs back to a state that matches
    /// flash, so that the caller can look at what actually happened.
    fn settle_midway(&mut self) -> Result<()> {
        if self.io_failed() {
            self.recover();
            if !self.mounted {
                return Err(Error::Io);
            }
            Ok(())
        } else {
            self.scrub();
            self.heal()
        }
    }

    /// Metadata of `path` straight from littlefs (no open-file overlay).
    fn lfs_stat(&mut self, path: &CPath) -> Result<(FileType, u64)> {
        // SAFETY: `LfsInfo` is plain data; littlefs fills it. The path is
        // NUL-terminated.
        unsafe {
            let mut info: LfsInfo = core::mem::zeroed();
            let rc = lfs::lfs_stat(self.lfs(), path.ptr(), &mut info);
            if rc < 0 {
                return Err(map_err(rc));
            }
            if u32::from(info.type_) == LFS_TYPE_DIR {
                Ok((FileType::Dir, 0))
            } else {
                Ok((FileType::File, info.size as u64))
            }
        }
    }

    fn get_mtime(&mut self, path: &CPath) -> Result<u64> {
        let mut buf = [0u8; 4];
        // The path is NUL-terminated and the buffer 4 bytes, as announced.
        let rc = lfs::lfs_getattr(
            self.lfs(),
            path.ptr(),
            ATTR_MTIME,
            buf.as_mut_ptr() as *mut c_void,
            4,
        );
        if rc >= 0 {
            Ok(u32::from_le_bytes(buf) as u64)
        } else if self.io_failed() {
            Err(Error::Io)
        } else {
            // No such attribute: written by another tool, or before the
            // clock was set.
            Ok(0)
        }
    }

    fn put_mtime(&mut self, path: &CPath, unix: u32) -> Result<()> {
        let buf = unix.to_le_bytes();
        // The path is NUL-terminated and the buffer 4 bytes, as announced.
        let rc = lfs::lfs_setattr(
            self.lfs(),
            path.ptr(),
            ATTR_MTIME,
            buf.as_ptr() as *const c_void,
            4,
        );
        if rc < 0 {
            Err(self.commit_err(rc))
        } else {
            Ok(())
        }
    }

    /// Canonicalise `path` and deal with over-long components without
    /// handing them to littlefs (its tag arithmetic assumes sane lengths).
    /// `creating`: the last component may be about to be created.
    fn resolve(&mut self, path: &str, creating: bool) -> Result<CPath> {
        let p = CPath::parse(path)?;
        if let Some((prefix, last)) = p.long {
            // The entry cannot exist. Report what a lookup of everything
            // before the long component says.
            let parent = CPath::from_prefix(&p.bytes[..prefix]);
            return Err(match self.lfs_stat(&parent) {
                Ok((FileType::Dir, _)) if last && creating => Error::NameTooLong,
                Ok((FileType::Dir, _)) => Error::NotFound,
                Ok(_) => Error::NotDir,
                Err(e) => e,
            });
        }
        Ok(p)
    }

    /// After a failed call on an open file: `NOSPC` leaves the littlefs
    /// file object consistent (it stops between blocks, as for a short
    /// write), so clear the "errored" mark that would turn the next
    /// `lfs_file_sync` into a silent no-op.
    fn settle(&mut self, of: *mut OpenFile, rc: i32) {
        if rc < 0 {
            self.scrub();
        }
        if rc == lfs::LFS_ERR_NOSPC {
            // SAFETY: `of` is live.
            unsafe { (*of).file.flags &= !(LFS_F_ERRED as u32) }
        }
    }

    fn file_size(&self, of: *mut OpenFile) -> u64 {
        // SAFETY: `of` is live; `lfs_file_size` only reads the struct.
        let n = unsafe { lfs::lfs_file_size(self.lfs(), addr_of_mut!((*of).file)) };
        n.max(0) as u64
    }

    /// Move the shared littlefs position to `pos` (at most `file_max`).
    fn seek_to(&mut self, of: *mut OpenFile, pos: u64) -> Result<()> {
        // SAFETY: `of` is live and open.
        unsafe {
            if (*of).file.pos as u64 == pos {
                return Ok(());
            }
            let rc = lfs::lfs_file_seek(
                self.lfs(),
                addr_of_mut!((*of).file),
                pos as i32,
                LFS_SEEK_SET,
            );
            if rc < 0 {
                self.settle(of, rc);
                return Err(map_err(rc));
            }
            Ok(())
        }
    }

    fn touch(&mut self, of: *mut OpenFile, now: u32) {
        // SAFETY: `of` is live.
        unsafe {
            (*of).modified = true;
            (*of).mtime = now;
        }
    }

    /// Commit the file if it has uncommitted changes.
    fn sync_file(&mut self, of: *mut OpenFile) -> Result<()> {
        // SAFETY: `of` is live and open; `attr`/`mtime_le` are only read by
        // littlefs during the call.
        unsafe {
            if (*of).file.flags & LFS_F_ERRED as u32 != 0 {
                // An I/O error interrupted a write; littlefs would skip
                // the commit silently.
                return Err(Error::Io);
            }
            if (*of).modified {
                (*of).mtime_le = (*of).mtime.to_le_bytes();
                (*of).fcfg.attr_count = 1;
                // Make sure the commit happens even if only the time changed.
                (*of).file.flags |= LFS_F_DIRTY as u32;
            }
            let rc = lfs::lfs_file_sync(self.lfs(), addr_of_mut!((*of).file));
            if rc < 0 {
                let e = self.commit_err(rc);
                self.settle(of, rc);
                return Err(e);
            }
            (*of).modified = false;
            // Later commits of this file that are not caused by a
            // modification must not write the time again: it may have
            // been changed by `set_mtime` in the meantime.
            (*of).fcfg.attr_count = 0;
            Ok(())
        }
    }

    /// Drop one reference to the file in `slot`; close it with the last.
    /// `commit`: try to commit pending changes when closing.
    fn drop_ref(&mut self, slot: usize, commit: bool) -> Result<()> {
        let of = self.files[slot];
        // SAFETY: `of` is live and open (invariant); it is unlinked from
        // littlefs before it is freed.
        unsafe {
            (*of).refs -= 1;
            if (*of).refs > 0 {
                return Ok(());
            }
            if (*of).dead {
                // Lost to an I/O error; littlefs no longer knows it.
                let lost = (*of).modified;
                self.files[slot] = ptr::null_mut();
                drop(Box::from_raw(of));
                return if commit && lost {
                    Err(Error::Io)
                } else {
                    Ok(())
                };
            }
            let mut result = Ok(());
            if commit {
                result = self.sync_file(of);
            }
            // With the "errored" mark `lfs_file_close` does not commit and
            // cannot fail. (Without it, littlefs-rust-core 0.1.0 returns
            // early from a failed close and leaves the file linked in its
            // open list, unlike the C original.)
            (*of).file.flags |= LFS_F_ERRED as u32;
            let _ = lfs::lfs_file_close(self.lfs(), addr_of_mut!((*of).file));
            self.unlink(addr_of_mut!((*of).file) as *mut c_void);
            self.files[slot] = ptr::null_mut();
            drop(Box::from_raw(of));
            result
        }
    }

    fn insert_file(&mut self, of: *mut OpenFile) -> usize {
        match self.files.iter().position(|p| p.is_null()) {
            Some(i) => {
                self.files[i] = of;
                i
            }
            None => {
                self.files.push(of);
                self.files.len() - 1
            }
        }
    }

    fn open(&mut self, path: &str, flags: OpenFlags, now: u32) -> Result<Fh> {
        self.heal()?;
        let create = flags.contains(OpenFlags::CREATE);
        let p = self.resolve(path, create)?;
        if p.is_root() {
            return Err(Error::IsDir);
        }
        if self.handles.len() >= self.cfg.max_handles as usize {
            return Err(Error::TooManyOpen);
        }
        let trunc = flags.contains(OpenFlags::TRUNCATE) && flags.writable();
        let slot = match self.find_open(p.as_str()) {
            Some(slot) => {
                if create && flags.contains(OpenFlags::EXCL) {
                    return Err(Error::Exists);
                }
                let of = self.files[slot];
                if trunc && self.file_size(of) > 0 {
                    // SAFETY: `of` is live and open.
                    let rc =
                        unsafe { lfs::lfs_file_truncate(self.lfs(), addr_of_mut!((*of).file), 0) };
                    if rc < 0 {
                        self.settle(of, rc);
                        return Err(map_err(rc));
                    }
                }
                if trunc {
                    self.touch(of, now);
                }
                slot
            }
            None => {
                let Some(of) = OpenFile::alloc(self.cfg.cache_size, p.as_str()) else {
                    return Err(Error::TooManyOpen);
                };
                let of = of.as_ptr();
                // Always read-write for littlefs: the object is shared by
                // handles of any mode, which this adapter enforces itself.
                let mut lf = LFS_O_RDWR;
                if create {
                    lf |= LFS_O_CREAT;
                    if flags.contains(OpenFlags::EXCL) {
                        lf |= LFS_O_EXCL;
                    }
                }
                if trunc {
                    lf |= LFS_O_TRUNC;
                }
                // `heal` ran, so the only thing that can program flash
                // during the open is the creation of the file. (If it
                // could not finish, littlefs retries inside the open:
                // then ask whether the file exists.)
                let existed = self.unsettled && create && self.lfs_stat(&p).is_ok();
                let before = self.mutations();
                // SAFETY: `of` is a fresh zeroed file object at a stable
                // address with its own cache buffer; the path is
                // NUL-terminated. On failure littlefs has already unlinked
                // the object (nothing can be dirty then: no attributes are
                // configured and a truncating open cannot fail after the
                // lookup), `unlink` double-checks before it is freed.
                unsafe {
                    let rc = lfs::lfs_file_opencfg(
                        self.lfs(),
                        addr_of_mut!((*of).file),
                        p.ptr(),
                        lf,
                        addr_of_mut!((*of).fcfg),
                    );
                    if rc < 0 {
                        self.unlink(addr_of_mut!((*of).file) as *mut c_void);
                        drop(Box::from_raw(of));
                        // littlefs reports a create that does not fit as
                        // NAMETOOLONG; with a legal name it means "full".
                        let name_max = (*self.core).lfs.name_max as usize;
                        let e = self.commit_err(rc);
                        if rc == lfs::LFS_ERR_NAMETOOLONG && p.name_len() <= name_max {
                            return Err(Error::NoSpace);
                        }
                        return Err(e);
                    }
                }
                if trunc || (self.mutations() != before && !existed) {
                    // Emptied or newly created: record the time at close
                    // even if nothing is written.
                    self.touch(of, now);
                }
                self.insert_file(of)
            }
        };
        // SAFETY: the entry is live.
        unsafe { (*self.files[slot]).refs += 1 };
        match self.handles.insert(Handle::File {
            slot,
            pos: 0,
            flags,
        }) {
            Ok(fh) => Ok(fh),
            Err(e) => {
                let _ = self.drop_ref(slot, false);
                Err(e)
            }
        }
    }

    fn read(&mut self, fh: Fh, buf: &mut [u8]) -> Result<usize> {
        let (slot, pos) = match *self.handles.get(fh)? {
            Handle::Dir { .. } => return Err(Error::IsDir),
            Handle::File { slot, pos, flags } => {
                if !flags.readable() {
                    return Err(Error::BadHandle);
                }
                (slot, pos)
            }
        };
        if self.is_dead(slot) {
            return Err(Error::Io);
        }
        let of = self.files[slot];
        if buf.is_empty() || pos >= self.file_size(of) {
            return Ok(0);
        }
        self.seek_to(of, pos)?;
        let len = buf.len().min(i32::MAX as usize) as u32;
        // SAFETY: `of` is live and open; `buf` is valid for `len` bytes.
        let rc = unsafe {
            lfs::lfs_file_read(
                self.lfs(),
                addr_of_mut!((*of).file),
                buf.as_mut_ptr() as *mut c_void,
                len,
            )
        };
        if rc < 0 {
            self.settle(of, rc);
            return Err(map_err(rc));
        }
        if let Handle::File { pos: p, .. } = self.handles.get_mut(fh)? {
            *p = pos + rc as u64;
        }
        Ok(rc as usize)
    }

    fn write(&mut self, fh: Fh, buf: &[u8], now: u32) -> Result<usize> {
        let (slot, hpos, append) = match *self.handles.get(fh)? {
            Handle::Dir { .. } => return Err(Error::BadHandle),
            Handle::File { slot, pos, flags } => {
                if !flags.writable() {
                    return Err(Error::BadHandle);
                }
                (slot, pos, flags.contains(OpenFlags::APPEND))
            }
        };
        if self.is_dead(slot) {
            return Err(Error::Io);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let of = self.files[slot];
        let old_size = self.file_size(of);
        let pos = if append { old_size } else { hpos };
        let room = self.file_max().saturating_sub(pos);
        if room == 0 {
            return Err(Error::FileTooBig);
        }
        let len = (buf.len() as u64).min(room) as u32;
        self.seek_to(of, pos)?;
        // SAFETY: `of` is live and open; `buf` is valid for `len` bytes.
        let rc = unsafe {
            lfs::lfs_file_write(
                self.lfs(),
                addr_of_mut!((*of).file),
                buf.as_ptr() as *const c_void,
                len,
            )
        };
        let written = if rc >= 0 {
            rc as u64
        } else {
            self.settle(of, rc);
            if rc != lfs::LFS_ERR_NOSPC {
                return Err(map_err(rc));
            }
            // Out of space. littlefs stopped between two blocks and its
            // position tells how far it got: turn that into a short write.
            // SAFETY: `of` is live.
            let reached = unsafe { (*of).file.pos as u64 };
            if reached > pos {
                reached - pos
            } else {
                if pos > old_size && self.file_size(of) > old_size {
                    // Only (part of) the gap before `pos` was zero-filled:
                    // undo that, so that a failed write changes nothing.
                    // SAFETY: `of` is live and open.
                    let rc = unsafe {
                        lfs::lfs_file_truncate(
                            self.lfs(),
                            addr_of_mut!((*of).file),
                            old_size as u32,
                        )
                    };
                    self.settle(of, rc);
                }
                return Err(Error::NoSpace);
            }
        };
        self.touch(of, now);
        if let Handle::File { pos: p, .. } = self.handles.get_mut(fh)? {
            *p = pos + written;
        }
        Ok(written as usize)
    }

    fn seek(&mut self, fh: Fh, to: SeekFrom) -> Result<u64> {
        let (slot, pos) = match *self.handles.get(fh)? {
            Handle::Dir { .. } => return Err(Error::IsDir),
            Handle::File { slot, pos, .. } => (slot, pos),
        };
        if self.is_dead(slot) {
            return Err(Error::Io);
        }
        let new = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.file_size(self.files[slot]).checked_add_signed(d),
            SeekFrom::Current(d) => pos.checked_add_signed(d),
        }
        .ok_or(Error::Invalid)?;
        if let Handle::File { pos: p, .. } = self.handles.get_mut(fh)? {
            *p = new;
        }
        Ok(new)
    }

    fn truncate(&mut self, fh: Fh, len: u64, now: u32) -> Result<()> {
        let slot = match *self.handles.get(fh)? {
            Handle::Dir { .. } => return Err(Error::BadHandle),
            Handle::File { slot, flags, .. } => {
                if !flags.writable() {
                    return Err(Error::BadHandle);
                }
                slot
            }
        };
        if self.is_dead(slot) {
            return Err(Error::Io);
        }
        if len > self.file_max() {
            return Err(Error::FileTooBig);
        }
        let of = self.files[slot];
        let old_size = self.file_size(of);
        // SAFETY: `of` is live and open.
        let rc =
            unsafe { lfs::lfs_file_truncate(self.lfs(), addr_of_mut!((*of).file), len as u32) };
        if rc < 0 {
            self.settle(of, rc);
            if rc == lfs::LFS_ERR_NOSPC && len > old_size && self.file_size(of) > old_size {
                // Growing ran out of space half way: undo.
                // SAFETY: as above.
                let rc = unsafe {
                    lfs::lfs_file_truncate(self.lfs(), addr_of_mut!((*of).file), old_size as u32)
                };
                self.settle(of, rc);
            }
            return Err(map_err(rc));
        }
        self.touch(of, now);
        Ok(())
    }

    fn sync(&mut self, fh: Fh) -> Result<()> {
        match *self.handles.get(fh)? {
            Handle::Dir { .. } => Ok(()),
            Handle::File { slot, flags, .. } => {
                if self.is_dead(slot) {
                    Err(Error::Io)
                } else if flags.writable() {
                    let of = self.files[slot];
                    self.sync_file(of)
                } else {
                    Ok(())
                }
            }
        }
    }

    fn fstat(&mut self, fh: Fh) -> Result<Metadata> {
        self.heal()?;
        match *self.handles.get(fh)? {
            Handle::Dir { slot } => {
                let mut meta = Metadata::dir();
                if !self.dirs[slot].dir.is_null() {
                    let p = CPath::parse(&self.dirs[slot].path)?;
                    meta.mtime = self.get_mtime(&p)?;
                }
                Ok(meta)
            }
            Handle::File { slot, .. } => {
                if self.is_dead(slot) {
                    return Err(Error::Io);
                }
                let of = self.files[slot];
                self.open_meta(of)
            }
        }
    }

    /// Metadata of an open file: current size, pending or stored mtime.
    fn open_meta(&mut self, of: *mut OpenFile) -> Result<Metadata> {
        let mut meta = Metadata::file(self.file_size(of));
        // SAFETY: `of` is live.
        unsafe {
            if (*of).modified {
                meta.mtime = (*of).mtime as u64;
            } else {
                let p = CPath::parse(&(*of).path)?;
                meta.mtime = self.get_mtime(&p)?;
            }
        }
        Ok(meta)
    }

    /// Close the littlefs directory of `slot`, if it still has one.
    fn close_dir(&mut self, slot: usize) {
        let dir = core::mem::replace(&mut self.dirs[slot].dir, ptr::null_mut());
        if dir.is_null() {
            return;
        }
        // SAFETY: a non-null directory pointer is a live boxed `LfsDir`
        // that littlefs has open; it is unlinked before it is freed.
        unsafe {
            let _ = lfs::lfs_dir_close(self.lfs(), dir);
            self.unlink(dir as *mut c_void);
            drop(Box::from_raw(dir));
        }
    }

    fn close(&mut self, fh: Fh) -> Result<()> {
        match self.handles.remove(fh)? {
            Handle::Dir { slot } => {
                self.close_dir(slot);
                self.dirs[slot].used = false;
                self.dirs[slot].path = String::new();
                Ok(())
            }
            Handle::File { slot, flags, .. } => {
                let of = self.files[slot];
                // SAFETY: `of` is live.
                let (last, dead, modified) =
                    unsafe { ((*of).refs == 1, (*of).dead, (*of).modified) };
                if dead {
                    // Lost to an I/O error: nothing to commit any more.
                    let _ = self.drop_ref(slot, false);
                    return if flags.writable() && modified {
                        Err(Error::Io)
                    } else {
                        Ok(())
                    };
                }
                if flags.writable() {
                    if last {
                        self.drop_ref(slot, true)
                    } else {
                        let r = self.sync_file(of);
                        let _ = self.drop_ref(slot, false);
                        r
                    }
                } else {
                    // Only writable handles commit. If this is the last
                    // handle and a writer's commit failed earlier, those
                    // changes are dropped here.
                    let _ = self.drop_ref(slot, false);
                    Ok(())
                }
            }
        }
    }

    fn stat(&mut self, path: &str) -> Result<Metadata> {
        self.heal()?;
        let p = self.resolve(path, false)?;
        if let Some(slot) = self.find_open(p.as_str()) {
            let of = self.files[slot];
            return self.open_meta(of);
        }
        let (kind, size) = self.lfs_stat(&p)?;
        Ok(Metadata {
            kind,
            size,
            mtime: self.get_mtime(&p)?,
            readonly: false,
        })
    }

    fn opendir(&mut self, path: &str) -> Result<Fh> {
        self.heal()?;
        let p = self.resolve(path, false)?;
        if self.handles.len() >= self.cfg.max_handles as usize {
            return Err(Error::TooManyOpen);
        }
        // SAFETY: all-zero is a valid `LfsDir`; it is boxed so that its
        // address is stable while littlefs has it in its open list, and
        // freed right away if the open fails (littlefs links it last).
        let dir = unsafe {
            let dir: *mut LfsDir = Box::into_raw(Box::new(core::mem::zeroed()));
            let rc = lfs::lfs_dir_open(self.lfs(), dir, p.ptr());
            if rc < 0 {
                self.unlink(dir as *mut c_void);
                drop(Box::from_raw(dir));
                return Err(map_err(rc));
            }
            dir
        };
        let entry = OpenDir {
            dir,
            path: String::from(p.as_str()),
            used: true,
            failed: false,
        };
        let slot = match self.dirs.iter().position(|d| !d.used) {
            Some(i) => {
                self.dirs[i] = entry;
                i
            }
            None => {
                self.dirs.push(entry);
                self.dirs.len() - 1
            }
        };
        match self.handles.insert(Handle::Dir { slot }) {
            Ok(fh) => Ok(fh),
            Err(e) => {
                self.close_dir(slot);
                self.dirs[slot].used = false;
                Err(e)
            }
        }
    }

    fn readdir(&mut self, fh: Fh) -> Result<Option<DirEntry>> {
        let slot = match *self.handles.get(fh)? {
            Handle::File { .. } => return Err(Error::NotDir),
            Handle::Dir { slot } => slot,
        };
        let dir = self.dirs[slot].dir;
        if self.dirs[slot].failed {
            return Err(Error::Io);
        }
        if dir.is_null() {
            return Ok(None);
        }
        self.heal()?;
        // SAFETY: `dir` is a live open directory; `LfsInfo` is plain data.
        let (name, mut meta) = unsafe {
            let mut info: LfsInfo = core::mem::zeroed();
            loop {
                let rc = lfs::lfs_dir_read(self.lfs(), dir, &mut info);
                if rc == 0 {
                    return Ok(None);
                }
                if rc < 0 {
                    return Err(map_err(rc));
                }
                let len = info.name.iter().position(|&b| b == 0).unwrap_or(0);
                let name = &info.name[..len];
                if name == b"." || name == b".." || name.is_empty() {
                    continue;
                }
                let is_dir = u32::from(info.type_) == LFS_TYPE_DIR;
                // The entry just returned is number `id - 1` of the
                // metadata block the directory handle is positioned on;
                // fetch its mtime attribute from there instead of walking
                // the path again.
                let mut t = [0u8; 4];
                let id = (*dir).id.wrapping_sub(1) as u32;
                let got = lfs::lfs_dir_get(
                    self.lfs(),
                    ptr::addr_of!((*dir).m),
                    lfs::lfs_mktag(0x7ff, 0x3ff, 0),
                    lfs::lfs_mktag(LFS_TYPE_USERATTR + ATTR_MTIME as u32, id, 4),
                    t.as_mut_ptr() as *mut c_void,
                );
                if got < 0 && self.io_failed() {
                    return Err(Error::Io);
                }
                let mtime = if got < 0 {
                    0
                } else {
                    u32::from_le_bytes(t) as u64
                };
                let meta = Metadata {
                    kind: if is_dir {
                        FileType::Dir
                    } else {
                        FileType::File
                    },
                    size: if is_dir { 0 } else { info.size as u64 },
                    mtime,
                    readonly: false,
                };
                break (String::from_utf8_lossy(name).into_owned(), meta);
            }
        };
        if meta.kind == FileType::File && self.open_file_count() > 0 {
            // Report the live size of a file that is open for writing.
            let full = crate::path::join(&self.dirs[slot].path, &name);
            if let Some(slot) = self.find_open(&full) {
                let of = self.files[slot];
                meta.size = self.file_size(of);
                // SAFETY: `of` is live.
                unsafe {
                    if (*of).modified {
                        meta.mtime = (*of).mtime as u64;
                    }
                }
            }
        }
        Ok(Some(DirEntry { name, meta }))
    }

    fn mkdir(&mut self, path: &str, now: u32) -> Result<()> {
        self.heal()?;
        let p = self.resolve(path, true)?;
        if p.is_root() {
            return Err(Error::Exists);
        }
        let rc = lfs::lfs_mkdir(self.lfs(), p.ptr());
        if rc < 0 {
            return Err(self.commit_err(rc));
        }
        if now != 0 && self.put_mtime(&p, now).is_err() {
            // Best effort: the directory exists either way.
            self.scrub();
        }
        Ok(())
    }

    /// Detach every directory handle on `path`: its directory is gone.
    fn detach_dirs(&mut self, path: &str) {
        for slot in 0..self.dirs.len() {
            if self.dirs[slot].used && self.dirs[slot].path == path {
                self.close_dir(slot);
            }
        }
    }

    fn remove(&mut self, path: &str) -> Result<()> {
        self.heal()?;
        let p = self.resolve(path, false)?;
        if p.is_root() || self.find_open(p.as_str()).is_some() {
            return Err(Error::Busy);
        }
        let rc = lfs::lfs_remove(self.lfs(), p.ptr());
        if rc < 0 {
            let e = self.commit_err(rc);
            if !failed_midway(rc) {
                return Err(e);
            }
            // Removing a directory takes two commits. If the second one
            // failed the entry is gone all the same; report what is true.
            self.settle_midway()?;
            if self.lfs_stat(&p) != Err(Error::NotFound) {
                return Err(e);
            }
        }
        self.detach_dirs(p.as_str());
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.heal()?;
        let pf = self.resolve(from, false)?;
        if pf.is_root() {
            return Err(Error::Busy);
        }
        let (kind, _) = self.lfs_stat(&pf)?;
        let pt = self.resolve(to, true)?;
        if pt.is_root() {
            return Err(Error::Invalid);
        }
        if pf.as_str() == pt.as_str() {
            return Ok(());
        }
        if is_under(pt.as_str(), pf.as_str()) {
            // Into itself. littlefs would happily cut the directory loose.
            if kind != FileType::Dir {
                return Err(Error::NotDir);
            }
            let parent = &pt.as_bytes()[..pt.as_bytes().len() - pt.name_len() - 1];
            return Err(match self.lfs_stat(&CPath::from_prefix(parent)) {
                Ok((FileType::Dir, _)) => Error::Invalid,
                Ok(_) => Error::NotDir,
                Err(e) => e,
            });
        }
        if self.find_open(pf.as_str()).is_some() || self.find_open(pt.as_str()).is_some() {
            return Err(Error::Busy);
        }
        let rc = lfs::lfs_rename(self.lfs(), pf.ptr(), pt.ptr());
        if rc < 0 {
            let e = self.commit_err(rc);
            if !failed_midway(rc) {
                return Err(e);
            }
            // A rename across directories takes two commits (three when
            // it replaces a directory). After the first it has happened,
            // whatever became of the rest: clean up and report what is
            // true.
            self.settle_midway()?;
            let moved = self.lfs_stat(&pf) == Err(Error::NotFound) && self.lfs_stat(&pt).is_ok();
            if !moved {
                return Err(e);
            }
        }
        // A directory that was replaced is gone; everything below the
        // source now lives below the destination.
        self.detach_dirs(pt.as_str());
        if kind == FileType::Dir {
            let (f, t) = (pf.as_str(), pt.as_str());
            for &of in &self.files {
                // SAFETY: non-null entries are live.
                unsafe {
                    if !of.is_null() {
                        let path = &mut (*of).path;
                        if is_under(path, f) {
                            *path = rebase(path, f, t);
                        }
                    }
                }
            }
            for d in self.dirs.iter_mut() {
                if d.used && is_under(&d.path, f) {
                    d.path = rebase(&d.path, f, t);
                }
            }
        }
        Ok(())
    }

    fn used_blocks(&mut self) -> Result<u32> {
        let rc = lfs::lfs_fs_size(self.lfs());
        if rc < 0 {
            return Err(map_err(rc));
        }
        // SAFETY: `core` is live.
        let count = unsafe { (*self.core).lfs.block_count };
        Ok((rc as u32).min(count))
    }

    fn statvfs(&mut self) -> Result<FsStats> {
        let used = self.used_blocks()?;
        // SAFETY: `core` is live.
        let (count, size) = unsafe { ((*self.core).lfs.block_count, (*self.core).cfg.block_size) };
        Ok(FsStats {
            total_bytes: count as u64 * size as u64,
            free_bytes: (count - used) as u64 * size as u64,
            block_size: size,
        })
    }

    fn set_mtime(&mut self, path: &str, unix: u64) -> Result<()> {
        self.heal()?;
        let p = self.resolve(path, false)?;
        let t = unix.min(u32::MAX as u64) as u32;
        self.put_mtime(&p, t)?;
        if let Some(slot) = self.find_open(p.as_str()) {
            // SAFETY: the entry is live.
            unsafe {
                if (*self.files[slot]).modified {
                    (*self.files[slot]).mtime = t;
                }
            }
        }
        Ok(())
    }

    /// Close everything (committing open files when `commit`), unmount and
    /// return the device. Must be called exactly once, last.
    fn teardown(&mut self, commit: bool) -> D {
        let _ = self.enter();
        for slot in 0..self.dirs.len() {
            self.close_dir(slot);
        }
        self.dirs = Vec::new();
        for slot in 0..self.files.len() {
            let of = self.files[slot];
            if !of.is_null() {
                // SAFETY: the entry is live; force the last reference.
                unsafe { (*of).refs = 1 };
                let _ = self.drop_ref(slot, commit);
            }
        }
        self.handles = HandleTable::new(0);
        // SAFETY: nothing points into the core any more; it is not used
        // after this (`core` is nulled).
        unsafe {
            if self.mounted {
                let _ = lfs::lfs_unmount(self.lfs());
            }
            let core = NonNull::new_unchecked(self.core);
            self.core = ptr::null_mut();
            Core::destroy(core)
        }
    }
}

/// The flash filesystem. See the module documentation.
pub struct FlashFs<D: BlockDevice> {
    inner: RefCell<Inner<D>>,
    clock: Rc<dyn Clock>,
}

impl<D: BlockDevice> FlashFs<D> {
    /// Write an empty filesystem to `dev`, destroying what is there.
    pub fn format(dev: &mut D, cfg: &FlashConfig) -> Result<()> {
        cfg.check(dev.block_size(), dev.block_count())?;
        let core = Core::create(&mut *dev, cfg).map_err(|(e, _)| e)?;
        // SAFETY: `core` is live and exclusively ours; `lfs_format` leaves
        // no open objects behind, so it can be destroyed right after.
        let rc = unsafe {
            let c = core.as_ptr();
            let rc = lfs::lfs_format(addr_of_mut!((*c).lfs), ptr::addr_of!((*c).cfg));
            let _ = Core::destroy(core);
            rc
        };
        if rc < 0 {
            Err(map_err(rc))
        } else {
            Ok(())
        }
    }

    /// Mount the filesystem on `dev`. On failure the device is handed
    /// back: `Corrupt` means there is no (valid) filesystem, `Invalid`
    /// that it does not match the device geometry or `cfg`.
    ///
    /// Mounting reads every metadata block once. It writes nothing, unless
    /// a power cut interrupted a rename or the removal of a directory:
    /// that is completed first (one or two metadata commits).
    pub fn mount(
        dev: D,
        cfg: FlashConfig,
        clock: Rc<dyn Clock>,
    ) -> core::result::Result<FlashFs<D>, (Error, D)> {
        if let Err(e) = cfg.check(dev.block_size(), dev.block_count()) {
            return Err((e, dev));
        }
        let core = Core::create(dev, &cfg)?;
        // SAFETY: `core` is live and exclusively ours. After a failed
        // mount littlefs holds nothing, so the core can be destroyed.
        unsafe {
            let c = core.as_ptr();
            let rc = lfs::lfs_mount(addr_of_mut!((*c).lfs), ptr::addr_of!((*c).cfg));
            if rc < 0 {
                return Err((map_err(rc), Core::destroy(core)));
            }
        }
        let mut inner = Inner {
            core: core.as_ptr(),
            cfg,
            mounted: true,
            commit_failed: false,
            unsettled: false,
            files: Vec::new(),
            dirs: Vec::new(),
            handles: HandleTable::new(cfg.max_handles as usize),
        };
        if let Err(e) = inner.heal() {
            return Err((e, inner.teardown(false)));
        }
        Ok(FlashFs {
            inner: RefCell::new(inner),
            clock,
        })
    }

    /// Mount, formatting first if the device holds no filesystem (blank or
    /// corrupted flash). Other mount errors are returned as they are.
    pub fn mount_or_format(
        dev: D,
        cfg: FlashConfig,
        clock: Rc<dyn Clock>,
    ) -> core::result::Result<FlashFs<D>, (Error, D)> {
        match FlashFs::mount(dev, cfg, clock.clone()) {
            Err((Error::Corrupt, mut dev)) => {
                log::warn!("flashfs: no filesystem found, formatting");
                if let Err(e) = FlashFs::format(&mut dev, &cfg) {
                    return Err((e, dev));
                }
                FlashFs::mount(dev, cfg, clock)
            }
            other => other,
        }
    }

    /// Commit and close everything that is still open and return the
    /// device. All handles become invalid.
    pub fn unmount(self) -> D {
        // `Drop` sees the null `core` afterwards and does nothing.
        self.inner.borrow_mut().teardown(true)
    }

    /// Housekeeping for idle time: compacts metadata blocks that are
    /// nearly full and scans for free blocks, so that the next writes do
    /// not have to. Programs and erases flash.
    pub fn gc(&self) -> Result<()> {
        self.run(|g| {
            let rc = lfs::lfs_fs_gc(g.lfs());
            if rc < 0 {
                Err(g.commit_err(rc))
            } else {
                Ok(())
            }
        })
        .0
    }

    /// Number of blocks in use (walks the whole filesystem tree).
    pub fn used_blocks(&self) -> Result<u32> {
        self.run(|g| g.used_blocks()).0
    }

    /// Number of open handles (files and directories).
    pub fn open_handles(&self) -> usize {
        self.inner.borrow().handles.len()
    }

    /// Number of distinct open files (handles of one file share state).
    pub fn open_files(&self) -> usize {
        self.inner.borrow().open_file_count()
    }

    pub fn config(&self) -> FlashConfig {
        self.inner.borrow().cfg
    }

    /// Access the block device (statistics, fault injection in tests).
    /// `f` must not call back into this filesystem.
    pub fn with_device<R>(&self, f: impl FnOnce(&mut D) -> R) -> R {
        let g = self.inner.borrow_mut();
        let core = g.core;
        // SAFETY: `core` is live and, holding the `RefCell` borrow, no
        // littlefs call (the only other user of the device) is running.
        let dev = unsafe { &mut (*core).ctx.dev };
        f(dev)
    }

    /// Run `f` on the state and report whether flash was modified.
    fn run<T>(&self, f: impl FnOnce(&mut Inner<D>) -> Result<T>) -> (Result<T>, bool) {
        let mut g = self.inner.borrow_mut();
        let before = g.mutations();
        let r = match g.enter() {
            Ok(()) => {
                let r = f(&mut g);
                // An operation during which the device failed did not
                // succeed, whatever it thinks.
                let r = if g.io_failed() { Err(Error::Io) } else { r };
                g.leave(r.is_err());
                r
            }
            Err(e) => Err(e),
        };
        let wrote = g.mutations() != before;
        (r, wrote)
    }

    fn now(&self) -> u32 {
        self.clock.unix_time().min(u32::MAX as u64) as u32
    }
}

impl<D: BlockDevice> Drop for FlashFs<D> {
    fn drop(&mut self) {
        // Same as `unmount`, the device is dropped with the filesystem.
        let g = self.inner.get_mut();
        if !g.core.is_null() {
            drop(g.teardown(true));
        }
    }
}

/// Run a synchronous operation, then yield once if it wrote to flash.
macro_rules! op {
    ($self:ident, |$g:ident| $body:expr) => {{
        let (r, wrote) = $self.run(|$g| $body);
        if wrote {
            embassy_futures::yield_now().await;
        }
        r
    }};
}

#[async_trait(?Send)]
impl<D: BlockDevice> FileSystem for FlashFs<D> {
    fn fs_name(&self) -> &'static str {
        "littlefs"
    }

    async fn open(&self, path: &str, flags: OpenFlags) -> Result<Fh> {
        let now = self.now();
        op!(self, |g| g.open(path, flags, now))
    }

    async fn read(&self, fh: Fh, buf: &mut [u8]) -> Result<usize> {
        op!(self, |g| g.read(fh, buf))
    }

    async fn write(&self, fh: Fh, buf: &[u8]) -> Result<usize> {
        let now = self.now();
        op!(self, |g| g.write(fh, buf, now))
    }

    async fn seek(&self, fh: Fh, pos: SeekFrom) -> Result<u64> {
        self.run(|g| g.seek(fh, pos)).0
    }

    async fn truncate(&self, fh: Fh, len: u64) -> Result<()> {
        let now = self.now();
        op!(self, |g| g.truncate(fh, len, now))
    }

    async fn sync(&self, fh: Fh) -> Result<()> {
        op!(self, |g| g.sync(fh))
    }

    async fn fstat(&self, fh: Fh) -> Result<Metadata> {
        op!(self, |g| g.fstat(fh))
    }

    async fn close(&self, fh: Fh) -> Result<()> {
        // Not through `run`: a handle can always be closed, also while
        // the device is failing (it is void then, see `recover`).
        let (r, wrote) = {
            let mut g = self.inner.borrow_mut();
            let before = g.mutations();
            let r = g.close(fh);
            g.leave(r.is_err());
            (r, g.mutations() != before)
        };
        if wrote {
            embassy_futures::yield_now().await;
        }
        r
    }

    fn release(&self, fh: Fh) {
        // Called from `Drop`: commit synchronously. No operation holds the
        // borrow across an await, so this cannot fail in practice.
        if let Ok(mut g) = self.inner.try_borrow_mut() {
            let failed = g.close(fh).is_err();
            g.leave(failed);
        }
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        op!(self, |g| g.stat(path))
    }

    async fn opendir(&self, path: &str) -> Result<Fh> {
        op!(self, |g| g.opendir(path))
    }

    async fn readdir(&self, fh: Fh) -> Result<Option<DirEntry>> {
        op!(self, |g| g.readdir(fh))
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let now = self.now();
        op!(self, |g| g.mkdir(path, now))
    }

    async fn remove(&self, path: &str) -> Result<()> {
        op!(self, |g| g.remove(path))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        op!(self, |g| g.rename(from, to))
    }

    async fn statvfs(&self) -> Result<FsStats> {
        op!(self, |g| g.statvfs())
    }

    async fn set_mtime(&self, path: &str, unix: u64) -> Result<()> {
        op!(self, |g| g.set_mtime(path, unix))
    }
}
