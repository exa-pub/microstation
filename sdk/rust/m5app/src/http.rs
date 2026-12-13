//! HTTP and HTTPS requests. Bodies are streamed; nothing larger than your buffer is held.

use crate::{check, raw, utf8_prefix, Error, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum Method {
    Get = 0,
    Post = 1,
    Put = 2,
    Delete = 3,
    Head = 4,
    Patch = 5,
}

/// An open response; closed when dropped.
pub struct Response {
    handle: i32,
}

/// Sends a request and waits for the response head.
/// `headers`: `"Name: value"` lines separated by `\n`, or `""`.
pub fn request(method: Method, url: &str, headers: &str, body: &[u8]) -> Result<Response> {
    request_timeout(method, url, headers, body, 0)
}

/// Like [`request`] with a timeout in ms (0: the default of 15 s; at most 60 s).
pub fn request_timeout(
    method: Method,
    url: &str,
    headers: &str,
    body: &[u8],
    timeout_ms: u32,
) -> Result<Response> {
    let handle = check(unsafe {
        raw::http_request(
            method as i32,
            url.as_ptr(),
            url.len(),
            headers.as_ptr(),
            headers.len(),
            body.as_ptr(),
            body.len(),
            timeout_ms as i32,
        )
    })?;
    Ok(Response { handle })
}

impl Response {
    /// HTTP status code, e.g. 200.
    pub fn status(&self) -> u32 {
        unsafe { raw::http_status(self.handle) }.max(0) as u32
    }

    /// A response header (name is case-insensitive).
    pub fn header<'a>(&self, name: &str, buf: &'a mut [u8]) -> Option<&'a str> {
        let n = unsafe {
            raw::http_header(
                self.handle,
                name.as_ptr(),
                name.len(),
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        if n < 0 {
            return None;
        }
        Some(utf8_prefix(&buf[..(n as usize).min(buf.len())]))
    }

    /// Reads the next part of the body; 0 at the end.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        check(unsafe { raw::http_read(self.handle, buf.as_mut_ptr(), buf.len()) })
            .map(|n| n as usize)
    }

    /// Reads the body until `buf` is full or the body ends. Returns the bytes read.
    pub fn read_all(&mut self, buf: &mut [u8]) -> Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            let k = self.read(&mut buf[n..])?;
            if k == 0 {
                break;
            }
            n += k;
        }
        Ok(n)
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        unsafe {
            raw::http_close(self.handle);
        }
    }
}

/// GET `url` and read the body into `buf` (cut if larger). Returns the body as text.
/// A status other than 2xx is an error (`Error::IO`).
pub fn get<'a>(url: &str, buf: &'a mut [u8]) -> Result<&'a str> {
    let mut r = request(Method::Get, url, "", &[])?;
    fetch(&mut r, buf)
}

/// POST `body` with the given content type and read the reply into `buf`.
pub fn post<'a>(url: &str, content_type: &str, body: &[u8], buf: &'a mut [u8]) -> Result<&'a str> {
    let mut h = crate::StrBuf::<128>::new();
    h.push_str("Content-Type: ");
    h.push_str(content_type);
    let mut r = request(Method::Post, url, h.as_str(), body)?;
    fetch(&mut r, buf)
}

fn fetch<'a>(r: &mut Response, buf: &'a mut [u8]) -> Result<&'a str> {
    let status = r.status();
    let n = r.read_all(buf)?;
    if !(200..300).contains(&status) {
        return Err(Error::IO);
    }
    Ok(utf8_prefix(&buf[..n]))
}
