//! Assembling the standard file tree of the station.

use alloc::rc::Rc;

use crate::devfs::{DevConfig, DevFs, DeviceNodes, ProcFs};
use crate::memfs::MemFs;
use crate::overlay::OverlayFs;
use crate::romfs::{RomFile, RomFs};
use crate::{Clock, Error, FileSystem, Vfs};

/// Directories that always exist on the persistent root.
pub const STANDARD_DIRS: [&str; 3] = ["/apps", "/home", "/etc"];

/// What the standard tree is built from.
pub struct TreeConfig {
    /// The persistent root filesystem (flash), e.g. a `FlashFs`.
    pub root: Rc<dyn FileSystem>,
    /// Built-in read-only files overlaid on the root.
    pub rom: &'static [RomFile],
    /// Size of the `/tmp` RAM disk in bytes.
    pub tmp_bytes: usize,
    /// Device nodes for `/dev` and `/proc`; `None` leaves them out.
    pub nodes: Option<Rc<dyn DeviceNodes>>,
    pub dev: DevConfig,
    pub clock: Rc<dyn Clock>,
}

/// Build the standard tree: `/` = ROM overlay over the root filesystem,
/// `/tmp` = RAM, `/dev` and `/proc` = device nodes. Mount the SD card later
/// with `vfs.mount("/sd", fs)` when one is present (and `unmount` it when
/// it is pulled).
pub async fn standard_tree(cfg: TreeConfig) -> Result<Rc<Vfs>, Error> {
    let root: Rc<dyn FileSystem> = if cfg.rom.is_empty() {
        cfg.root
    } else {
        Rc::new(OverlayFs::new(cfg.root, Rc::new(RomFs::new(cfg.rom))))
    };
    let vfs = Rc::new(Vfs::new(root));
    vfs.mount("/tmp", Rc::new(MemFs::with_clock(cfg.tmp_bytes, cfg.clock)));
    if let Some(nodes) = cfg.nodes {
        vfs.mount("/dev", Rc::new(DevFs::new(nodes.clone(), cfg.dev)));
        vfs.mount("/proc", Rc::new(ProcFs::new(nodes)));
    }
    for d in STANDARD_DIRS {
        vfs.mkdir_all(d).await?;
    }
    Ok(vfs)
}
