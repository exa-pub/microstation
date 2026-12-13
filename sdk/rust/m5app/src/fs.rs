//! Files below the app's own directory. Paths use `/`; `..` is not allowed.

use crate::{check, raw, utf8_prefix, Error, Result};

pub const READ: i32 = 1;
pub const WRITE: i32 = 2;
pub const CREATE: i32 = 4;
pub const TRUNCATE: i32 = 8;
pub const APPEND: i32 = 16;

/// An open file; closed when dropped.
pub struct File(i32);

impl File {
    /// Opens for reading.
    pub fn open(path: &str) -> Result<File> {
        Self::open_with(path, READ)
    }

    /// Creates or truncates for writing.
    pub fn create(path: &str) -> Result<File> {
        Self::open_with(path, WRITE | CREATE | TRUNCATE)
    }

    /// Opens (creating if needed) for appending.
    pub fn append(path: &str) -> Result<File> {
        Self::open_with(path, APPEND | CREATE)
    }

    /// Opens with explicit flags (`READ | WRITE | CREATE | TRUNCATE | APPEND`).
    pub fn open_with(path: &str, flags: i32) -> Result<File> {
        check(unsafe { raw::fs_open(path.as_ptr(), path.len(), flags) }).map(File)
    }

    /// Reads up to `buf.len()` bytes; 0 means end of file.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        check(unsafe { raw::fs_read(self.0, buf.as_mut_ptr(), buf.len()) }).map(|n| n as usize)
    }

    /// Writes some bytes; returns how many.
    pub fn write(&mut self, data: &[u8]) -> Result<usize> {
        check(unsafe { raw::fs_write(self.0, data.as_ptr(), data.len()) }).map(|n| n as usize)
    }

    /// Writes everything.
    pub fn write_all(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let n = self.write(data)?;
            if n == 0 {
                return Err(Error::IO);
            }
            data = &data[n..];
        }
        Ok(())
    }

    /// Sets the position from the start; returns the new position.
    pub fn seek(&mut self, pos: u64) -> Result<u64> {
        self.seek_raw(pos as i64, 0)
    }

    /// Moves to `offset` from the end (0: the end itself); returns the new position.
    pub fn seek_end(&mut self, offset: i64) -> Result<u64> {
        self.seek_raw(offset, 2)
    }

    fn seek_raw(&mut self, offset: i64, whence: i32) -> Result<u64> {
        let r = unsafe { raw::fs_seek(self.0, offset, whence) };
        if r < 0 {
            Err(Error(r as i32))
        } else {
            Ok(r as u64)
        }
    }
}

impl Drop for File {
    fn drop(&mut self) {
        unsafe {
            raw::fs_close(self.0);
        }
    }
}

/// Reads a whole file into `buf` (as much as fits). Returns the bytes read.
pub fn read(path: &str, buf: &mut [u8]) -> Result<usize> {
    let mut f = File::open(path)?;
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// Reads a text file into `buf` and returns it as `&str`.
pub fn read_str<'a>(path: &str, buf: &'a mut [u8]) -> Result<&'a str> {
    let n = read(path, buf)?;
    Ok(utf8_prefix(&buf[..n]))
}

/// Creates or replaces a file with `data`.
pub fn write(path: &str, data: &[u8]) -> Result<()> {
    File::create(path)?.write_all(data)
}

/// Deletes a file or an empty directory.
pub fn remove(path: &str) -> Result<()> {
    check(unsafe { raw::fs_remove(path.as_ptr(), path.len()) }).map(|_| ())
}

/// Creates a directory (and its parents).
pub fn mkdir(path: &str) -> Result<()> {
    check(unsafe { raw::fs_mkdir(path.as_ptr(), path.len()) }).map(|_| ())
}

/// Renames a file.
pub fn rename(from: &str, to: &str) -> Result<()> {
    check(unsafe { raw::fs_rename(from.as_ptr(), from.len(), to.as_ptr(), to.len()) }).map(|_| ())
}

/// Size and kind of a path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stat {
    pub size: u32,
    pub is_dir: bool,
}

pub fn stat(path: &str) -> Result<Stat> {
    let mut b = [0u32; 2];
    check(unsafe { raw::fs_stat(path.as_ptr(), path.len(), b.as_mut_ptr() as *mut u8) })?;
    Ok(Stat {
        size: b[0],
        is_dir: b[1] == 2,
    })
}

/// `true` if the path exists.
pub fn exists(path: &str) -> bool {
    stat(path).is_ok()
}

/// Lists a directory (`""` is the app's root) into `buf`: one name per line, directories end
/// with `/`. Iterate with `.lines()`. Names that do not fit are left out.
pub fn list<'a>(path: &str, buf: &'a mut [u8]) -> Result<&'a str> {
    let n = check(unsafe { raw::fs_list(path.as_ptr(), path.len(), buf.as_mut_ptr(), buf.len()) })?;
    let s = utf8_prefix(&buf[..(n as usize).min(buf.len())]);
    if n as usize > buf.len() {
        // Cut: drop the partial last name.
        return Ok(match s.rfind('\n') {
            Some(i) => &s[..i],
            None => "",
        });
    }
    Ok(s.trim_end_matches('\n'))
}
