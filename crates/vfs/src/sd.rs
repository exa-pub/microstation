//! The SD-card side of the VFS: the interface a FAT backend is built on.
//!
//! The card is mounted at [`SD_MOUNT_POINT`] by the firmware when it is
//! inserted (`Vfs::mount`) and removed again when it is pulled
//! (`Vfs::unmount`). This module defines what the filesystem needs from the
//! card driver, [`SectorDevice`], and [`SectorStream`], the byte-stream view
//! (`embedded-io-async` `Read + Write + Seek`) that FAT libraries such as
//! `embedded-fatfs` take as their storage. The FAT backend itself (a
//! `FileSystem` implementation behind a cargo feature) is not part of this
//! crate yet.

use crate::Error;

/// Where the SD card appears in the VFS.
pub const SD_MOUNT_POINT: &str = "/sd";

/// Size of a sector in bytes. SD cards (SDSC in block mode, SDHC, SDXC)
/// always present 512-byte sectors.
pub const SECTOR_SIZE: usize = 512;

/// An SD card (or any other disk) seen as an array of 512-byte sectors.
///
/// Unlike the NOR [`crate::nor::BlockDevice`] this is asynchronous: an SD
/// card on SPI is slow (a write can take hundreds of milliseconds) and its
/// driver awaits the bus, so other tasks keep running.
///
/// What the driver must guarantee:
///
/// - `buf.len()` / `data.len()` are non-zero multiples of [`SECTOR_SIZE`];
///   the range `lba .. lba + len / 512` lies below `sector_count()`
///   (the driver returns `Error::Invalid` otherwise). Multi-sector
///   transfers should use the card's multi-block commands.
/// - `read_sectors` returns what was last written; `write_sectors` does
///   not return `Ok` before the card has accepted the data (it may still
///   sit in the card's own cache until `flush`).
/// - `flush` makes everything written so far durable (waits for the card
///   to leave its busy state / issues a cache flush where the card needs
///   it).
/// - Errors: `Error::Io` for bus and card errors, `Error::NotFound` when
///   the card is gone. After `NotFound` the firmware unmounts `/sd`; open
///   handles then fail with `Io`.
/// - The sectors are those of the *partition* that holds the filesystem:
///   the driver (or the firmware) resolves the MBR/GPT and passes the
///   partition as the device. `SectorDevice` number 0 is the FAT boot
///   sector.
/// - A card can be pulled at any time. FAT has no journal: files being
///   written then may be truncated and clusters may be lost until the card
///   is checked on a PC; files that were closed are safe once `flush`
///   returned. (This is why the station keeps its own state on the flash
///   filesystem and uses the card only for bulk data.)
#[allow(async_fn_in_trait)] // single-threaded executors, no `Send` bound wanted
pub trait SectorDevice {
    /// Number of 512-byte sectors.
    fn sector_count(&self) -> u64;
    /// Read whole sectors starting at sector `lba`.
    async fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error>;
    /// Write whole sectors starting at sector `lba`.
    async fn write_sectors(&mut self, lba: u64, data: &[u8]) -> Result<(), Error>;
    /// Make completed writes durable.
    async fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
    /// True if the medium cannot be written (write-protect switch, card
    /// locked). The FAT backend then reports `Error::ReadOnly`.
    fn read_only(&self) -> bool {
        false
    }
}

/// A byte stream over a [`SectorDevice`]: `Read + Write + Seek` with one
/// sector of buffering, which is what FAT libraries want as storage.
///
/// Whole-sector transfers that are sector aligned bypass the buffer and go
/// to the device in one call; everything else goes through the single
/// 512-byte buffer (read-modify-write for partial sector writes). The
/// buffer is written back when another sector is needed, on `flush`, and
/// by [`SectorStream::into_inner`].
pub struct SectorStream<D: SectorDevice> {
    dev: D,
    pos: u64,
    /// Sector held in `buf`, if any.
    cached: Option<u64>,
    dirty: bool,
    buf: [u8; SECTOR_SIZE],
}

impl<D: SectorDevice> SectorStream<D> {
    pub fn new(dev: D) -> SectorStream<D> {
        SectorStream {
            dev,
            pos: 0,
            cached: None,
            dirty: false,
            buf: [0; SECTOR_SIZE],
        }
    }

    /// Size of the device in bytes.
    pub fn len(&self) -> u64 {
        self.dev.sector_count().saturating_mul(SECTOR_SIZE as u64)
    }

    pub fn is_empty(&self) -> bool {
        self.dev.sector_count() == 0
    }

    pub fn device(&mut self) -> &mut D {
        &mut self.dev
    }

    /// Write the buffer back and return the device.
    pub async fn into_inner(mut self) -> Result<D, Error> {
        self.write_back().await?;
        Ok(self.dev)
    }

    async fn write_back(&mut self) -> Result<(), Error> {
        if let (true, Some(lba)) = (self.dirty, self.cached) {
            self.dev.write_sectors(lba, &self.buf).await?;
            self.dirty = false;
        }
        Ok(())
    }

    /// Make `buf` hold sector `lba`.
    async fn select(&mut self, lba: u64) -> Result<(), Error> {
        if self.cached == Some(lba) {
            return Ok(());
        }
        self.write_back().await?;
        self.cached = None;
        self.dev.read_sectors(lba, &mut self.buf).await?;
        self.cached = Some(lba);
        Ok(())
    }
}

impl<D: SectorDevice> embedded_io_async::ErrorType for SectorStream<D> {
    type Error = Error;
}

impl<D: SectorDevice> embedded_io_async::Read for SectorStream<D> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let left = self.len().saturating_sub(self.pos);
        let n = (buf.len() as u64).min(left) as usize;
        if n == 0 {
            return Ok(0);
        }
        let lba = self.pos / SECTOR_SIZE as u64;
        let off = (self.pos % SECTOR_SIZE as u64) as usize;
        let n = if off == 0 && n >= SECTOR_SIZE {
            // Whole sectors, straight into the caller's buffer.
            let n = n - n % SECTOR_SIZE;
            self.write_back().await?;
            self.dev.read_sectors(lba, &mut buf[..n]).await?;
            n
        } else {
            let n = n.min(SECTOR_SIZE - off);
            self.select(lba).await?;
            buf[..n].copy_from_slice(&self.buf[off..off + n]);
            n
        };
        self.pos += n as u64;
        Ok(n)
    }
}

impl<D: SectorDevice> embedded_io_async::Write for SectorStream<D> {
    async fn write(&mut self, data: &[u8]) -> Result<usize, Error> {
        if data.is_empty() {
            return Ok(0);
        }
        if self.dev.read_only() {
            return Err(Error::ReadOnly);
        }
        let left = self.len().saturating_sub(self.pos);
        let n = (data.len() as u64).min(left) as usize;
        if n == 0 {
            return Err(Error::NoSpace);
        }
        let lba = self.pos / SECTOR_SIZE as u64;
        let off = (self.pos % SECTOR_SIZE as u64) as usize;
        let n = if off == 0 && n >= SECTOR_SIZE {
            let n = n - n % SECTOR_SIZE;
            self.write_back().await?;
            // The buffered sector may be among those overwritten.
            if let Some(c) = self.cached {
                if c >= lba && c < lba + (n / SECTOR_SIZE) as u64 {
                    self.cached = None;
                }
            }
            self.dev.write_sectors(lba, &data[..n]).await?;
            n
        } else {
            // Part of a sector: read, modify, write back later.
            let n = n.min(SECTOR_SIZE - off);
            self.select(lba).await?;
            self.buf[off..off + n].copy_from_slice(&data[..n]);
            self.dirty = true;
            n
        };
        self.pos += n as u64;
        Ok(n)
    }

    async fn flush(&mut self) -> Result<(), Error> {
        self.write_back().await?;
        self.dev.flush().await
    }
}

impl<D: SectorDevice> embedded_io_async::Seek for SectorStream<D> {
    async fn seek(&mut self, pos: embedded_io_async::SeekFrom) -> Result<u64, Error> {
        let new = match pos {
            embedded_io_async::SeekFrom::Start(n) => Some(n),
            embedded_io_async::SeekFrom::End(d) => self.len().checked_add_signed(d),
            embedded_io_async::SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or(Error::Invalid)?;
        self.pos = new;
        Ok(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_io_async::{Read, Seek, SeekFrom, Write};
    use futures_executor::block_on;

    /// A disk in RAM that counts calls and checks the contract.
    struct RamDisk {
        data: Vec<u8>,
        reads: usize,
        writes: usize,
        flushes: usize,
        locked: bool,
    }

    impl RamDisk {
        fn new(sectors: usize) -> RamDisk {
            RamDisk {
                data: (0..sectors * SECTOR_SIZE).map(|i| (i / 7) as u8).collect(),
                reads: 0,
                writes: 0,
                flushes: 0,
                locked: false,
            }
        }
        fn check(&self, lba: u64, len: usize) -> Result<usize, Error> {
            let start = lba as usize * SECTOR_SIZE;
            if len == 0 || !len.is_multiple_of(SECTOR_SIZE) || start + len > self.data.len() {
                return Err(Error::Invalid);
            }
            Ok(start)
        }
    }

    impl SectorDevice for RamDisk {
        fn sector_count(&self) -> u64 {
            (self.data.len() / SECTOR_SIZE) as u64
        }
        async fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error> {
            let s = self.check(lba, buf.len())?;
            buf.copy_from_slice(&self.data[s..s + buf.len()]);
            self.reads += 1;
            Ok(())
        }
        async fn write_sectors(&mut self, lba: u64, data: &[u8]) -> Result<(), Error> {
            let s = self.check(lba, data.len())?;
            self.data[s..s + data.len()].copy_from_slice(data);
            self.writes += 1;
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), Error> {
            self.flushes += 1;
            Ok(())
        }
        fn read_only(&self) -> bool {
            self.locked
        }
    }

    fn rnd(state: &mut u64, n: usize) -> usize {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*state >> 33) as usize) % n.max(1)
    }

    #[test]
    fn random_io_matches_a_plain_buffer() {
        block_on(async {
            let sectors = 64;
            let mut model = RamDisk::new(sectors).data;
            let mut s = SectorStream::new(RamDisk::new(sectors));
            assert_eq!(s.len(), (sectors * SECTOR_SIZE) as u64);
            let mut st = 12345u64;
            for round in 0..4000 {
                let pos = rnd(&mut st, model.len() + 1);
                let len = match rnd(&mut st, 4) {
                    0 => rnd(&mut st, 8),
                    1 => rnd(&mut st, 600),
                    2 => SECTOR_SIZE * rnd(&mut st, 5),
                    _ => rnd(&mut st, 5000),
                };
                assert_eq!(
                    s.seek(SeekFrom::Start(pos as u64)).await.unwrap(),
                    pos as u64
                );
                if rnd(&mut st, 2) == 0 {
                    let data: Vec<u8> = (0..len).map(|i| (i + round) as u8).collect();
                    let mut done = 0;
                    while done < len {
                        match s.write(&data[done..]).await {
                            Ok(n) => {
                                assert!(n > 0);
                                model[pos + done..pos + done + n]
                                    .copy_from_slice(&data[done..done + n]);
                                done += n;
                            }
                            Err(Error::NoSpace) => {
                                assert_eq!(pos + done, model.len());
                                break;
                            }
                            Err(e) => panic!("{e:?}"),
                        }
                    }
                } else {
                    let mut buf = vec![0u8; len];
                    let mut done = 0;
                    while done < len {
                        let n = s.read(&mut buf[done..]).await.unwrap();
                        if n == 0 {
                            assert_eq!(pos + done, model.len());
                            break;
                        }
                        done += n;
                    }
                    assert_eq!(&buf[..done], &model[pos..pos + done], "round {round}");
                }
                if round % 500 == 0 {
                    s.flush().await.unwrap();
                    assert!(s.device().data == model, "round {round}");
                }
            }
            let disk = s.into_inner().await.unwrap();
            assert!(disk.data == model);
            assert!(disk.flushes >= 8);
        });
    }

    #[test]
    fn aligned_transfers_bypass_the_buffer() {
        block_on(async {
            let mut s = SectorStream::new(RamDisk::new(32));
            let mut big = vec![0u8; 8 * SECTOR_SIZE];
            // One device call for 8 sectors.
            assert_eq!(s.read(&mut big).await.unwrap(), 8 * SECTOR_SIZE);
            assert_eq!(s.device().reads, 1);
            assert_eq!(s.write(&big).await.unwrap(), 8 * SECTOR_SIZE);
            assert_eq!(s.device().writes, 1);
            // Small pieces inside one sector: one read, one write-back.
            s.seek(SeekFrom::Start(100)).await.unwrap();
            for _ in 0..10 {
                assert_eq!(s.write(&[1, 2, 3]).await.unwrap(), 3);
            }
            assert_eq!((s.device().reads, s.device().writes), (2, 1));
            s.flush().await.unwrap();
            assert_eq!((s.device().writes, s.device().flushes), (2, 1));
            // A write that ends a sector, then one that starts the next:
            // each partial sector costs one read.
            s.seek(SeekFrom::Start(3 * 512 + 10)).await.unwrap();
            assert_eq!(s.write(&big[..1024]).await.unwrap(), 502);
            let reads = s.device().reads;
            assert_eq!(s.write(&big[..300]).await.unwrap(), 300);
            assert_eq!(s.device().reads, reads + 1);
            // Seeking: end-relative, and errors.
            assert_eq!(s.seek(SeekFrom::End(-512)).await.unwrap(), 31 * 512);
            assert_eq!(
                s.seek(SeekFrom::Current(-1_000_000)).await,
                Err(Error::Invalid)
            );
            // At the end: reads return 0, writes fail.
            s.seek(SeekFrom::End(0)).await.unwrap();
            assert_eq!(s.read(&mut big).await.unwrap(), 0);
            assert_eq!(s.write(&[0]).await, Err(Error::NoSpace));
            // A locked card.
            s.device().locked = true;
            s.seek(SeekFrom::Start(0)).await.unwrap();
            assert_eq!(s.write(&[0]).await, Err(Error::ReadOnly));
            assert_eq!(s.read(&mut big[..10]).await.unwrap(), 10);
        });
    }
}
