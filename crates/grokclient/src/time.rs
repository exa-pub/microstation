//! Wall-clock time: the embedder's [`Clock`], corrected by the server's `Date` header.
//!
//! The protocol needs the time in three places: the DPoP proof (`iat`, a minute of tolerance at
//! best), the `x-cursor-checksum` header (17-minute buckets) and token expiry. A device without
//! a battery-backed RTC may not know the time at all, so every response's `Date` header is fed
//! into a [`TimeBase`]; once one was seen, the server's clock is used, as the desktop does.

use core::cell::Cell;

use embassy_time::Instant;

/// The embedder's wall clock.
pub trait Clock {
    /// Unix time in milliseconds, or `None` while the device does not know it (no RTC, no SNTP
    /// answer yet).
    fn now_unix_ms(&self) -> Option<u64>;

    /// Called whenever a server `Date` header moved the client's idea of the time by a second
    /// or more (and for the first one seen). `unix_ms` has one-second resolution. An embedder
    /// may set its RTC from it.
    fn server_time(&self, _unix_ms: u64) {}
}

/// Local clock plus the offset learned from the server.
pub struct TimeBase<'a> {
    clock: &'a dyn Clock,
    /// A monotonic instant and the server time at that instant.
    anchor: Cell<Option<(Instant, u64)>>,
}

impl<'a> TimeBase<'a> {
    pub fn new(clock: &'a dyn Clock) -> Self {
        Self {
            clock,
            anchor: Cell::new(None),
        }
    }

    /// The best estimate of the server's clock in Unix milliseconds: taken from the last `Date`
    /// header if one was seen, else from the embedder's clock, else unknown.
    pub fn now_ms(&self) -> Option<u64> {
        match self.anchor.get() {
            Some((at, unix_ms)) => Some(unix_ms + at.elapsed().as_millis()),
            None => self.clock.now_unix_ms(),
        }
    }

    /// As [`TimeBase::now_ms`], with 0 for "unknown" (which makes every expiry check say
    /// "still valid", so the server decides).
    pub fn now_ms_or_zero(&self) -> u64 {
        self.now_ms().unwrap_or(0)
    }

    /// True once a server `Date` header was seen.
    pub fn is_synced(&self) -> bool {
        self.anchor.get().is_some()
    }

    /// Feeds a `Date` header (Unix seconds). Returns true if the estimate moved by one second
    /// or more, which is the condition for retrying a refused DPoP proof.
    pub fn observe_date(&self, unix_secs: u64) -> bool {
        self.observe_date_ms(unix_secs) >= 1000
    }

    /// As [`TimeBase::observe_date`], returning by how many milliseconds the estimate moved
    /// (`u64::MAX` if the time was unknown before).
    pub fn observe_date_ms(&self, unix_secs: u64) -> u64 {
        // The header is truncated to seconds: the server's clock is somewhere in that second.
        let server_ms = unix_secs.saturating_mul(1000).saturating_add(500);
        let moved = match self.now_ms() {
            Some(have) => have.abs_diff(server_ms),
            None => u64::MAX,
        };
        if moved >= 1000 || self.anchor.get().is_none() {
            self.anchor.set(Some((Instant::now(), server_ms)));
            self.clock.server_time(unix_secs.saturating_mul(1000));
        }
        moved
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses an HTTP `Date` header in the IMF-fixdate form (`Sun, 06 Nov 1994 08:49:37 GMT`) into
/// Unix seconds. The weekday may be left out and the month's case does not matter; the zone
/// must be GMT. The obsolete forms are not produced by any current server and are refused.
/// (Both the API's `Date` and the station's clock bootstrap, `station::time`, go through it.)
pub fn parse_http_date(text: &str) -> Option<u64> {
    let text = text.trim();
    let rest = text.split_once(',').map_or(text, |(_, r)| r);
    let mut parts = rest.split_ascii_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let m = parts.next()?;
    let month = MONTHS.iter().position(|n| n.eq_ignore_ascii_case(m))? as u32 + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut hms = parts.next()?.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let minute: u64 = hms.next()?.parse().ok()?;
    let second: u64 = hms.next()?.parse().ok()?;
    if parts.next() != Some("GMT") || hms.next().is_some() {
        return None;
    }
    if !(1..=31).contains(&day)
        || !(1970..=9999).contains(&year)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    u64::try_from(days)
        .ok()
        .map(|d| d * 86_400 + hour * 3600 + minute * 60 + second)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Option<u64>, Cell<u64>);

    impl Clock for Fixed {
        fn now_unix_ms(&self) -> Option<u64> {
            self.0
        }
        fn server_time(&self, unix_ms: u64) {
            self.1.set(unix_ms);
        }
    }

    #[test]
    fn http_dates() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date("Wed, 09 Dec 2026 12:00:00 GMT"),
            Some(1_796_817_600)
        );
        assert_eq!(
            parse_http_date("Tue, 29 Feb 2028 23:59:59 GMT"),
            Some(1_835_481_599)
        );
        // the station's time server's forms: leading space, no weekday, any case
        assert_eq!(
            parse_http_date(" Wed, 09 Dec 2026 01:02:03 GMT"),
            Some(1_796_778_123)
        );
        assert_eq!(
            parse_http_date("09 dec 2026 01:02:03 GMT"),
            Some(1_796_778_123)
        );
        for bad in [
            "yesterday",
            "Wed, 09 Dec 2026 25:02:03 GMT",
            "Wed, 09 Dec 1969 01:02:03 GMT",
            "Wed, 09 Dec 2026 01:02:03:04 GMT",
            "",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 08:49 GMT",
            "Sun, 06 Nov 1994 08:49:37 PST",
            "Sun, 99 Nov 1994 08:49:37 GMT",
        ] {
            assert_eq!(parse_http_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn server_date_wins_over_the_local_clock() {
        let clock = Fixed(None, Cell::new(0));
        let time = TimeBase::new(&clock);
        assert_eq!(time.now_ms(), None);
        assert!(time.observe_date(1_765_000_000));
        assert!(time.is_synced());
        assert_eq!(clock.1.get(), 1_765_000_000_000);
        let now = time.now_ms().unwrap();
        assert!((1_765_000_000_500..1_765_000_002_000).contains(&now));
        // The same second again does not count as a move.
        assert!(!time.observe_date(1_765_000_000));
        assert!(time.observe_date(1_765_000_100));

        let wrong = Fixed(Some(1_000), Cell::new(0));
        let time = TimeBase::new(&wrong);
        assert_eq!(time.now_ms(), Some(1_000));
        assert!(time.observe_date(1_765_000_000));
        assert!(time.now_ms().unwrap() >= 1_765_000_000_500);
    }
}
