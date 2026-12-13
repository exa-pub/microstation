//! Wall-clock bootstrap from an HTTP `Date` header, and the calendar arithmetic for the status
//! bar.
//!
//! Why HTTP `Date` and not SNTP: it needs nothing but the TCP [`Net`] connector the station has
//! anyway (no UDP socket in the platform surface), it works on networks that only let ports 80
//! and 443 out (guest and corporate WiFi often drop NTP), and the same request doubles as a
//! connectivity / captive-portal probe. One second of resolution is enough for certificate
//! validity, token expiry and a clock that shows minutes. Neither source is authenticated; the
//! cloud client can later tighten the clock from the `Date` of a TLS-protected API response by
//! calling the same [`parse_http_date`].

use embedded_io_async::{Read, Write};

use crate::platform::{Connection, Endpoint, Net, NetError, Security};

/// Ask `host` for its time: `HEAD path`, read the response head, parse `Date`.
/// Is `unix` a time this firmware can be running at? Not before it was built.
pub fn plausible(unix: u64, build_unix: u64) -> bool {
    unix >= build_unix
}

pub async fn fetch_http_date<N: Net>(
    net: &N,
    host: &str,
    port: u16,
    path: &str,
) -> Result<u64, NetError> {
    let mut conn = net
        .connect(&Endpoint {
            host,
            port,
            security: Security::Plain,
        })
        .await?;
    let mut req = alloc::string::String::with_capacity(96 + host.len() + path.len());
    req.push_str("HEAD ");
    req.push_str(path);
    req.push_str(" HTTP/1.1\r\nHost: ");
    req.push_str(host);
    req.push_str("\r\nUser-Agent: station\r\nConnection: close\r\n\r\n");
    conn.write_all(req.as_bytes())
        .await
        .map_err(|_| NetError::Closed)?;
    conn.flush().await?;
    // the head of a HEAD response is small; 1 KB is plenty for the Date line to be in it
    let mut buf = [0u8; 1024];
    let mut len = 0;
    let mut found = None;
    while len < buf.len() {
        let n = conn.read(&mut buf[len..]).await?;
        if n == 0 {
            break;
        }
        len += n;
        found = find_date(&buf[..len]);
        if found.is_some() || buf[..len].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    conn.close().await;
    found
        .or_else(|| find_date(&buf[..len]))
        .ok_or(NetError::Closed)
}

/// The `Date` header of a response head, as Unix seconds. Only complete lines are considered.
fn find_date(head: &[u8]) -> Option<u64> {
    let mut rest = head;
    while let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
        let line = &rest[..eol];
        rest = &rest[eol + 2..];
        if line.len() > 5 && line[..5].eq_ignore_ascii_case(b"date:") {
            return parse_http_date(core::str::from_utf8(&line[5..]).ok()?);
        }
    }
    None
}

/// The `Date` header's parser and the calendar arithmetic are the cloud client's (one contract,
/// tested there).
pub use grokclient::time::{days_from_civil, parse_http_date};

/// A broken-down local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Civil {
    /// Year.
    pub year: i32,
    /// Month 1..=12.
    pub month: u8,
    /// Day 1..=31.
    pub day: u8,
    /// Weekday, 0 = Monday.
    pub weekday: u8,
    /// Hour.
    pub hour: u8,
    /// Minute.
    pub minute: u8,
    /// Second.
    pub second: u8,
}

/// Break Unix seconds (plus an offset in minutes) into calendar fields.
pub fn civil_from_unix(unix_s: u64, offset_min: i16) -> Civil {
    let t = unix_s as i64 + offset_min as i64 * 60;
    let days = t.div_euclid(86_400);
    let rem = t.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = (yoe + era * 400 + if month <= 2 { 1 } else { 0 }) as i32;
    Civil {
        year,
        month,
        day,
        // 1970-01-01 was a Thursday (3 with Monday = 0)
        weekday: (days + 3).rem_euclid(7) as u8,
        hour: (rem / 3600) as u8,
        minute: (rem % 3600 / 60) as u8,
        second: (rem % 60) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        let c = civil_from_unix(1_796_778_123, 0);
        assert_eq!(
            (c.year, c.month, c.day, c.hour, c.minute, c.second, c.weekday),
            (2026, 12, 9, 1, 2, 3, 2)
        );
        let c = civil_from_unix(1_796_778_123, 180);
        assert_eq!((c.day, c.hour, c.minute), (9, 4, 2));
        let c = civil_from_unix(1_796_778_123, -120);
        assert_eq!((c.day, c.hour, c.weekday), (8, 23, 1));
        for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (2024, 12, 31), (2100, 3, 1)] {
            let days = days_from_civil(y, m, d);
            let c = civil_from_unix(days as u64 * 86_400, 0);
            assert_eq!((c.year as i64, c.month as u32, c.day as u32), (y, m, d));
        }
    }

    #[test]
    fn the_date_header_is_found_in_a_response_head() {
        let head = b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\ndate: Wed, 09 Dec 2026 01:02:03 GMT\r\n\r\n";
        assert_eq!(find_date(head), Some(1_796_778_123));
        // an incomplete line is not parsed
        assert_eq!(find_date(&head[..head.len() - 12]), None);
    }
}
