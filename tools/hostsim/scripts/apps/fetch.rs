//! Fetches the URL it is started with and says how that went.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "fetch");

static mut BODY: [u8; 2048] = [0; 2048];

fn main() {
    let mut arg = [0u8; 200];
    let url = sys::arg(&mut arg);
    let body = unsafe { &mut *core::ptr::addr_of_mut!(BODY) };
    match http::request(http::Method::Get, url, "", &[]) {
        Ok(mut r) => {
            let n = r.read_all(body).unwrap_or(0);
            log!("fetch: status {}, {} bytes", r.status(), n);
        }
        Err(e) => log!("fetch: error {}", e),
    }
}
