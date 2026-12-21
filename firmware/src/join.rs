//! WiFi credentials from the debug console (feature `console-join`: the bench images, and a
//! board without the setup by sound in the emulator). Never in an image that ships.
//!
//! * `wifi`: the next line is the SSID, the one after it the password (`tools/hw/ws.py wifi`);
//! * `join SSID`: the next line is the password.
//!
//! The station joins as if the network had been given by sound (`Shared::bringup_join`).
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex as Cs};

use crate::SHARED;

/// The SSID a password is awaited for (the next console line is the password).
static JOIN_SSID: Mutex<Cs, core::cell::RefCell<heapless::String<32>>> =
    Mutex::new(core::cell::RefCell::new(heapless::String::new()));
static JOIN_ARMED: AtomicBool = AtomicBool::new(false);
/// `wifi`: the next line is the SSID, the one after it the password.
static WIFI_ARMED: AtomicBool = AtomicBool::new(false);

/// Runs a console line if it is one of these.
pub fn exec(line: &str) -> bool {
    // the line after `join SSID` is the password: nothing of it goes to the log
    if WIFI_ARMED.swap(false, Relaxed) {
        JOIN_SSID.lock(|s| {
            let mut s = s.borrow_mut();
            s.clear();
            let _ = s.push_str(line.get(..32).unwrap_or(line));
        });
        JOIN_ARMED.store(true, Relaxed);
        return true;
    }
    if JOIN_ARMED.swap(false, Relaxed) {
        let ssid = JOIN_SSID.lock(|s| s.borrow().clone());
        // (neither the network's name nor the password goes to the log)
        log::info!(
            "bringup: joining the network just given ({} + {} bytes)",
            ssid.len(),
            line.len()
        );
        SHARED.bringup_join.signal(station::platform::Credentials {
            ssid: ssid.as_str().into(),
            password: line.as_bytes().to_vec(),
        });
        return true;
    }
    let mut w = line.split_ascii_whitespace();
    match w.next() {
        Some("wifi") => {
            WIFI_ARMED.store(true, Relaxed);
            log::info!("bringup: wifi: send the SSID and the password as two lines");
        }
        Some("join") => {
            // the SSID is the rest of the line (it may contain spaces)
            let ssid = line[4..].trim();
            if ssid.is_empty() || ssid.len() > 32 {
                log::warn!("bringup: join SSID, then the password as the next line");
                return true;
            }
            JOIN_SSID.lock(|s| {
                let mut s = s.borrow_mut();
                s.clear();
                let _ = s.push_str(ssid);
            });
            JOIN_ARMED.store(true, Relaxed);
            log::info!(
                "bringup: join {ssid:?}: send the password as the next line (an empty password: a single space is not possible; use the screen for open networks)"
            );
        }
        _ => return false,
    }
    true
}
