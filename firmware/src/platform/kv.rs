//! The settings store: a `sequential-storage` map on the `kv` flash partition.
//!
//! Power-loss safe (an update appends the new item before the old one is invalidated; a torn
//! page is repaired on the next access) and wear-levelled across the partition's 32 pages.
//! Keys are ASCII, zero-padded to 24 bytes.
//!
//! The working buffer is word-aligned internal RAM: while the flash is written the cache is
//! off, so the ROM routines cannot read a source in PSRAM, and an unaligned source would make
//! esp-storage put a 4 KB bounce buffer on the stack.
use core::ops::Range;

use embassy_embedded_hal::adapter::BlockingAsync;
use sequential_storage::{
    Error,
    cache::{Cache, Uncached},
    map::{MapConfig, MapStorage},
};
use station::platform::{KV_MAX_KEY, KV_MAX_VALUE, KvError, KvStore};

use super::flash::SafeFlash;

type Flash = BlockingAsync<SafeFlash>;
type Key = [u8; KV_MAX_KEY];
type NoCache = Cache<Uncached, Uncached, Uncached, Key>;

/// key + value + item header, rounded up generously
const BUF_WORDS: usize = (KV_MAX_KEY + KV_MAX_VALUE + 64) / 4;

pub struct FlashKv {
    map: MapStorage<Key, Flash, NoCache>,
    buf: allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory>,
}

fn key(k: &str) -> Result<Key, KvError> {
    let mut out = [0u8; KV_MAX_KEY];
    if k.is_empty() || k.len() > KV_MAX_KEY {
        return Err(KvError::TooLarge);
    }
    out[..k.len()].copy_from_slice(k.as_bytes());
    Ok(out)
}

fn map_err<E: core::fmt::Debug>(e: Error<E>) -> KvError {
    match e {
        Error::FullStorage => KvError::Full,
        Error::BufferTooSmall(_) => KvError::BufferTooSmall,
        Error::ItemTooBig => KvError::TooLarge,
        other => {
            log::warn!("kv: {other:?}");
            KvError::Storage
        }
    }
}

impl FlashKv {
    /// Open the store on the partition labelled `kv`.
    pub fn new(flash: esp_hal::peripherals::FLASH<'static>) -> Option<Self> {
        // (erases and writes park the other core: see `SafeFlash`)
        let mut storage = SafeFlash::new(flash);
        let range: Range<u32> = {
            let (offset, len) = storage.partition("kv")?;
            offset..offset + len
        };
        log::info!(
            "kv: partition at {:#x}, {} KiB",
            range.start,
            (range.end - range.start) / 1024
        );
        let config = MapConfig::try_new(range).ok()?;
        let mut buf = allocator_api2::vec::Vec::new_in(esp_alloc::InternalMemory);
        buf.resize(BUF_WORDS, 0u32);
        Some(Self {
            map: MapStorage::new(BlockingAsync::new(storage), config, Cache::new_uncached()),
            buf,
        })
    }

    fn bytes(buf: &mut allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory>) -> &mut [u8] {
        // a u32 buffer viewed as bytes: always valid, and word-aligned
        unsafe { core::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 4) }
    }
}

impl KvStore for FlashKv {
    async fn get(&mut self, k: &str, out: &mut [u8]) -> Result<Option<usize>, KvError> {
        let k = key(k)?;
        let buf = Self::bytes(&mut self.buf);
        let r = match self.map.fetch_item::<&[u8]>(buf, &k).await {
            Ok(None) => Ok(None),
            Ok(Some(v)) if v.len() > out.len() => Err(KvError::BufferTooSmall),
            Ok(Some(v)) => {
                out[..v.len()].copy_from_slice(v);
                Ok(Some(v.len()))
            }
            Err(e) => Err(map_err(e)),
        };
        buf.fill(0);
        r
    }

    async fn set(&mut self, k: &str, value: &[u8]) -> Result<(), KvError> {
        if value.len() > KV_MAX_VALUE {
            return Err(KvError::TooLarge);
        }
        let k = key(k)?;
        let buf = Self::bytes(&mut self.buf);
        let r = self.map.store_item(buf, &k, &value).await.map_err(map_err);
        buf.fill(0);
        r
    }

    async fn remove(&mut self, k: &str) -> Result<(), KvError> {
        let k = key(k)?;
        let buf = Self::bytes(&mut self.buf);
        self.map.remove_item(buf, &k).await.map_err(map_err)
    }
}
