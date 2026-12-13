//! URLs as the station's HTTP clients take them apart.

use shell::{EnvError, EnvResult};

/// (tls, host, port, path) of an `http(s)://` URL.
pub(crate) fn split_url(url: &str) -> EnvResult<(bool, &str, u16, &str)> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(EnvError::new("only http:// and https:// URLs"));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| EnvError::new("bad port"))?),
        None => (authority, if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(EnvError::new("no host in URL"));
    }
    Ok((tls, host, port, path))
}
