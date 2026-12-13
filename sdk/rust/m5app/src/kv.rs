//! Small persistent settings of this app (key up to 64 bytes, value up to 1024).

use crate::{check, raw, utf8_prefix, StrBuf};

/// Reads a value into `buf`. `None` if the key does not exist.
pub fn get<'a>(key: &str, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let n = unsafe { raw::kv_get(key.as_ptr(), key.len(), buf.as_mut_ptr(), buf.len()) };
    if n < 0 {
        return None;
    }
    Some(&buf[..(n as usize).min(buf.len())])
}

/// Reads a text value.
pub fn get_str<'a>(key: &str, buf: &'a mut [u8]) -> Option<&'a str> {
    get(key, buf).map(utf8_prefix)
}

/// Reads a number stored with [`set_i32`].
pub fn get_i32(key: &str) -> Option<i32> {
    let mut b = [0u8; 16];
    get_str(key, &mut b)?.trim().parse().ok()
}

/// Stores a value. Returns `false` on failure.
pub fn set(key: &str, value: &[u8]) -> bool {
    check(unsafe { raw::kv_set(key.as_ptr(), key.len(), value.as_ptr(), value.len()) }).is_ok()
}

/// Stores a number (as decimal text).
pub fn set_i32(key: &str, value: i32) -> bool {
    use core::fmt::Write;
    let mut s = StrBuf::<16>::new();
    let _ = write!(s, "{}", value);
    set(key, s.as_bytes())
}

/// Deletes a key.
pub fn remove(key: &str) {
    unsafe {
        raw::kv_remove(key.as_ptr(), key.len());
    }
}
