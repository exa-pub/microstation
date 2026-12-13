//! Writing an image into a slot and checking it there, one 4 KiB page at a time.
//!
//! Flash use is shaped by the ESP32: while a sector is erased or programmed both cores stand
//! still (about 45 ms per 4 KiB erase, about 11 ms per 4 KiB program on the Core2's chip).
//! So the slot is **never erased in one go** (4 MB would be 1024 stalls back to back, with the
//! TCP connection starving meanwhile): each page is erased right before it is programmed, one
//! sector per driver call, and between any two flash operations the [`Pacer`] gets control
//! (yield to the executor, sleep, or wait while a call is running). The longest time the
//! network is not served is one sector erase.

use embedded_io_async::Read;
use embedded_storage::nor_flash::NorFlash;
use sha2::{Digest, Sha256};

use crate::partition::{Region, SECTOR};

pub const PAGE: usize = SECTOR as usize;

/// The one working buffer of the updater: 4 KiB, word aligned. On the ESP32 it must be in
/// internal RAM (flash routines run with the cache off: no PSRAM), which is why the caller
/// provides it.
#[repr(C, align(4))]
pub struct PageBuf(pub [u8; PAGE]);

impl PageBuf {
    pub const fn new() -> Self {
        PageBuf([0; PAGE])
    }
}

impl Default for PageBuf {
    fn default() -> Self {
        Self::new()
    }
}

/// The flash operation that has just finished.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlashOp {
    /// One sector erased (both cores were stalled for its duration).
    Erase,
    /// One page programmed (both cores were stalled).
    Program,
    /// One page read back for verification (no stall).
    Read,
}

/// Where a long operation stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Step {
    pub op: FlashOp,
    /// Image bytes written (or, while verifying, checked) so far.
    pub done: u32,
    pub total: u32,
}

/// Called between flash operations. The station yields here so that the network stack, the UI
/// and the audio path run between two stalls, shows progress, and holds the update back while
/// the user needs the device (`pause` may wait as long as it likes: a call, a dictation).
pub trait Pacer {
    async fn pause(&mut self, step: Step);
}

/// No pacing (tests, the boot-time tools).
pub struct NoPacing;

impl Pacer for NoPacing {
    async fn pause(&mut self, _step: Step) {}
}

/// Read until `buf` is full or the stream ends; the number of bytes read.
pub async fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<usize, R::Error> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]).await? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Erase the sector at `pos` of `region` and program `len` bytes of `page` there (the rest of
/// the last word is padded with 0xFF). Two driver calls with the pacer between and after.
pub(crate) async fn write_page<F: NorFlash, P: Pacer>(
    flash: &mut F,
    region: Region,
    pos: u32,
    page: &mut PageBuf,
    len: usize,
    total: u32,
    pacer: &mut P,
) -> Result<(), F::Error> {
    debug_assert!(pos.is_multiple_of(SECTOR) && len <= PAGE && pos + len as u32 <= region.len);
    let at = region.offset + pos;
    flash.erase(at, at + SECTOR)?;
    pacer
        .pause(Step {
            op: FlashOp::Erase,
            done: pos,
            total,
        })
        .await;
    let padded = (len + 3) & !3;
    page.0[len..padded].fill(0xFF);
    flash.write(at, &page.0[..padded])?;
    pacer
        .pause(Step {
            op: FlashOp::Program,
            done: pos + len as u32,
            total,
        })
        .await;
    Ok(())
}

/// SHA-256 over the first `len` bytes of `region`, read back from flash page by page.
pub(crate) async fn hash_region<F: NorFlash, P: Pacer>(
    flash: &mut F,
    region: Region,
    len: u32,
    page: &mut PageBuf,
    pacer: &mut P,
) -> Result<[u8; 32], F::Error> {
    let mut hasher = Sha256::new();
    let mut pos = 0u32;
    while pos < len {
        let n = (len - pos).min(PAGE as u32) as usize;
        // whole words: the driver wants aligned lengths, the slot is a multiple of 4 KiB
        let padded = (n + 3) & !3;
        flash.read(region.offset + pos, &mut page.0[..padded])?;
        hasher.update(&page.0[..n]);
        pos += n as u32;
        pacer
            .pause(Step {
                op: FlashOp::Read,
                done: pos,
                total: len,
            })
            .await;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&hasher.finalize());
    Ok(out)
}
