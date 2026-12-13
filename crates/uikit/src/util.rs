//! Small helpers: stack strings and number/time formatting.

use core::fmt::{self, Write};

use crate::strings::Strings;

/// A fixed-capacity string for formatting without the heap. Output that does
/// not fit is truncated at a character boundary.
pub struct Buf<const N: usize> {
    b: [u8; N],
    n: usize,
}

impl<const N: usize> Default for Buf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Buf<N> {
    /// Empty buffer.
    pub const fn new() -> Self {
        Self { b: [0; N], n: 0 }
    }

    /// The contents.
    pub fn as_str(&self) -> &str {
        // Only whole `&str` pieces are ever appended.
        core::str::from_utf8(&self.b[..self.n]).unwrap_or("")
    }
}

impl<const N: usize> Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut end = s.len().min(N - self.n);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.b[self.n..self.n + end].copy_from_slice(&s.as_bytes()[..end]);
        self.n += end;
        Ok(())
    }
}

/// `m:ss` (or `h:mm:ss`).
pub fn clock(secs: u32) -> Buf<12> {
    let mut b = Buf::new();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let _ = if h > 0 {
        write!(b, "{h}:{m:02}:{s:02}")
    } else {
        write!(b, "{m}:{s:02}")
    };
    b
}

/// Relative age: "now", "5 min", "2 h", "3 d".
pub fn age(secs: u32, t: &Strings) -> Buf<24> {
    let mut b = Buf::new();
    let _ = if secs < 60 {
        write!(b, "{}", t.now)
    } else if secs < 3600 {
        write!(b, "{} {}", secs / 60, t.unit_min)
    } else if secs < 86_400 {
        write!(b, "{} {}", secs / 3600, t.unit_hour)
    } else {
        write!(b, "{} {}", secs / 86_400, t.unit_day)
    };
    b
}

/// Truncate a `String` to at most `max` bytes at a character boundary,
/// appending `…` if something was cut.
pub fn truncate(s: &mut alloc::string::String, max: usize) {
    if s.len() > max {
        let mut end = max.saturating_sub(3);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push('…');
    }
}

/// Smallest UTC offset in minutes the time-zone editor reaches (UTC−12).
pub const UTC_OFFSET_MIN: i16 = -720;
/// Largest UTC offset in minutes (UTC+14).
pub const UTC_OFFSET_MAX: i16 = 840;

/// A UTC offset in minutes as the UI shows it: `UTC+3`, `UTC−5:30`,
/// `UTC+0` (a real minus sign, U+2212).
pub fn utc_offset(minutes: i16) -> Buf<12> {
    let mut b = Buf::new();
    let abs = minutes.unsigned_abs();
    let sign = if minutes < 0 { '−' } else { '+' };
    let _ = write!(b, "UTC{sign}{}", abs / 60);
    if !abs.is_multiple_of(60) {
        let _ = write!(b, ":{:02}", abs % 60);
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strings::EN;

    #[test]
    fn formats() {
        assert_eq!(clock(0).as_str(), "0:00");
        assert_eq!(clock(125).as_str(), "2:05");
        assert_eq!(clock(3725).as_str(), "1:02:05");
        assert_eq!(age(10, &EN).as_str(), "now");
        assert_eq!(age(600, &EN).as_str(), "10 min");
        assert_eq!(age(7200, &EN).as_str(), "2 h");
        assert_eq!(age(200_000, &EN).as_str(), "2 d");
    }

    #[test]
    fn utc_offsets() {
        assert_eq!(utc_offset(0).as_str(), "UTC+0");
        assert_eq!(utc_offset(180).as_str(), "UTC+3");
        assert_eq!(utc_offset(-330).as_str(), "UTC−5:30");
        assert_eq!(utc_offset(345).as_str(), "UTC+5:45");
        assert_eq!(utc_offset(UTC_OFFSET_MIN).as_str(), "UTC−12");
        assert_eq!(utc_offset(UTC_OFFSET_MAX).as_str(), "UTC+14");
        // Every character exists in the faces that show it.
        for f in [&crate::font::BODY, &crate::font::TITLE] {
            for ch in "UTC+−:0123456789".chars() {
                assert!(f.lookup(ch).is_some(), "{ch:?}");
            }
        }
    }

    #[test]
    fn buf_truncates_at_char_boundary() {
        let mut b: Buf<5> = Buf::new();
        let _ = write!(b, "абвгд");
        assert_eq!(b.as_str(), "аб");
        let mut s = alloc::string::String::from("привет, мир");
        truncate(&mut s, 10);
        assert!(s.len() <= 10 && s.ends_with('…'));
    }
}
