//! Bench instruments (feature `bringup`): what the production code paths feed while a bench
//! image runs. The board and platform code calls them, each call behind
//! `#[cfg(feature = "bringup")]`; they depend on nothing above `mem` (no `board`, no `platform`,
//! no `bench`), so nothing forms a cycle. The bench console ([`crate::bench`]) drives and reads
//! them.
//!
//! * [`trace`]: the timeline trace (records from the crates, the radio driver and the drivers);
//! * [`netstat`], [`conn`], [`hsprof`]: a connection's counters, trace points and handshake
//!   profile;
//! * [`clip`]: a recording mixed into the microphone; [`lcd`]: the panel's test requests;
//! * [`callcap`]: a call's microphone, reference and events for the host replay bench.
use embassy_time::{Duration, Timer};

pub mod callcap;
pub mod clip;
pub mod conn;
pub mod hsprof;
pub mod lcd;
pub mod netstat;
pub mod trace;

/// Lines of base64 (57 bytes each) with a prefix.
pub async fn dump_b64(prefix: &str, data: impl Iterator<Item = u8>) {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut line = heapless::String::<80>::new();
    let (mut acc, mut k, mut total, mut sum) = (0u32, 0, 0usize, 0u32);
    let mut lines = 0u32;
    for b in data {
        acc = acc << 8 | b as u32;
        k += 1;
        total += 1;
        sum = sum.wrapping_mul(31).wrapping_add(b as u32);
        if k == 3 {
            for sh in [18, 12, 6, 0] {
                let _ = line.push(T[(acc >> sh) as usize & 63] as char);
            }
            (acc, k) = (0, 0);
            if line.len() >= 76 {
                esp_println::println!("{prefix} {line}");
                line.clear();
                lines += 1;
                // let the other tasks of this core run
                if lines.is_multiple_of(8) {
                    Timer::after(Duration::from_millis(1)).await;
                }
            }
        }
    }
    if k > 0 {
        acc <<= 8 * (3 - k);
        for (i, sh) in [18, 12, 6, 0].into_iter().enumerate() {
            let _ = line.push(if i <= k {
                T[(acc >> sh) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    if !line.is_empty() {
        esp_println::println!("{prefix} {line}");
    }
    esp_println::println!("{prefix} end {total} bytes sum {sum:08x}");
}

