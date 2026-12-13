//! The network's bench commands: timed transfers (`nget`, `nput`), a call's network load
//! (`ncall`) and session (`scall`, `scalldl`: [`super::callsim`]), and the knobs of our TCP,
//! the radio's receive path and TLS (`tcpcfg`, `netq`, `rxpace`, `ownrx`, `owntls`, `rxcore`,
//! `p256first`, `feedevery`, `tlsresume`, `pskmode`), with their counters (`rxstat`).
use embedded_io_async::{Read, Write};
use station::platform::{Connection, Endpoint, Net, Security};

use crate::net::tls::EspNet;

/// Runs `line` if it is one of these commands.
pub async fn exec(line: &str, net: &EspNet) -> bool {
    let mut w = line.split_ascii_whitespace();
    match w.next() {
        // `tcpcfg [WINDOW [HARD [MAX [RATE [STORE]]]]]` — our TCP's receive window,
        // how many of the radio's frames a connection holds before it copies or drops (HARD), how far the window grows with the round trip (RATE B/s × the shortest round
        // trip, up to MAX), and the copies its store keeps (STORE, 0: none), for connections
        // opened from now on
        Some("tcpcfg") => {
            let mut c = crate::net::tcp::config();
            let mut n = || w.next().and_then(|v| v.parse::<u32>().ok());
            if let Some(v) = n() {
                c.window = v;
            }
            if let Some(v) = n() {
                c.park_hard = (v as usize).min(nettcp::PARK_CAP);
            }
            if let Some(v) = n() {
                c.window_max = v;
            }
            if let Some(v) = n() {
                c.window_rate = v;
            }
            if let Some(v) = n() {
                c.store = v as usize;
            }
            crate::net::tcp::set_config(c);
            log::info!(
                "console: tcp window {} B (scale {}; up to {} B at {} B/s of round trip), park {}, store {}",
                c.window,
                c.wscale(),
                c.window_max,
                c.window_rate,
                c.park_hard,
                c.store
            );
        }
        // `owntls on|off` — TLS 1.3 connections with ChaCha20-Poly1305 carried on by
        // our own record layer after the handshake (off: MbedTLS all the way); `rxcore on|off` —
        // a call's receive side on the APP core in the frames (off: in the session, PRO core);
        // `p256first on|off` — the TLS 1.3 key share is P-256 (off: X25519); all three for
        // connections opened from now on. `rxstat`: the APP core's reader's counters.
        Some(cmd @ ("owntls" | "rxcore" | "p256first")) => {
            use core::sync::atomic::Ordering::Relaxed;
            let flag = match cmd {
                "owntls" => &crate::net::tls::OWN_TLS,
                "rxcore" => &crate::net::tls::RX_CORE,
                _ => &crate::net::tls::P256_FIRST,
            };
            match w.next() {
                Some("on") => flag.store(true, Relaxed),
                Some("off") => flag.store(false, Relaxed),
                _ => {}
            }
            log::info!(
                "console: {cmd} {}",
                if flag.load(Relaxed) { "on" } else { "off" }
            );
        }
        // `feedevery N` — the call's reader is fed after every N TCP segments of a
        // batch from the radio (0: at the batch's end only; audit S2)
        Some("feedevery") => {
            use core::sync::atomic::Ordering::Relaxed;
            if let Some(n) = w.next().and_then(|v| v.parse::<u8>().ok()) {
                netrun::tcp::FEED_EVERY.store(n, Relaxed);
            }
            log::info!(
                "console: switches feedevery {}",
                netrun::tcp::FEED_EVERY.load(Relaxed)
            );
        }
        Some("rxstat") => log::info!("console: {}", reader_stats(w.next() == Some("reset"))),
        // `netq N` — the radio's receive queue holds at most N frames (0: all it was
        // made for, `RADIO_RX_QUEUE`)
        Some("netq") => {
            use esp_radio::wifi::RX_QUEUE_LIMIT;
            if let Some(v) = w.next().and_then(|v| v.parse::<usize>().ok()) {
                RX_QUEUE_LIMIT.store(v, core::sync::atomic::Ordering::Relaxed);
            }
            log::info!(
                "console: receive queue limit {} (production {}, made for {})",
                RX_QUEUE_LIMIT.load(core::sync::atomic::Ordering::Relaxed),
                crate::RADIO_RX_QUEUE,
                crate::RADIO_RX_QUEUE_MADE
            );
        }
        // `rxpace [MARGIN [LIMIT_US]]` — the radio's backpressure (esp-radio
        // `wifi::rxpace`): hold the WiFi library's thread while fewer than MARGIN places are
        // free in the receive queue, at most LIMIT_US (MARGIN 0: never)
        Some("rxpace") => {
            use core::sync::atomic::Ordering::Relaxed;
            use esp_radio::wifi::rxpace::{HOLD_LIMIT_US, HOLD_MARGIN};
            if let Some(v) = w.next().and_then(|v| v.parse::<usize>().ok()) {
                HOLD_MARGIN.store(v, Relaxed);
            }
            if let Some(v) = w.next().and_then(|v| v.parse::<u32>().ok()) {
                HOLD_LIMIT_US.store(v, Relaxed);
            }
            log::info!(
                "console: rxpace margin {} limit {} us; since boot: {}",
                HOLD_MARGIN.load(Relaxed),
                HOLD_LIMIT_US.load(Relaxed),
                RadioCount::zero().since()
            );
        }
        // `ownrx [WAKE_BELOW [REORDER_US [SKIP_US [COPY_BELOW [COPY_RESERVE]]]]]` — the
        // station's own receive path (esp-radio `wifi::ownrx`): its knobs and its counters. (Its
        // A/B against the WiFi library's path is two images: `blob-rx`. A live switch left the
        // other path's block-ack window behind for seconds: docs/decisions/wifi-rx-ring.md.)
        #[cfg(not(feature = "blob-rx"))]
        Some("ownrx") => {
            use core::sync::atomic::Ordering::Relaxed;
            use esp_radio::wifi::ownrx;
            for (num, v) in w.by_ref().filter_map(|v| v.parse::<u32>().ok()).enumerate() {
                match num {
                    0 => ownrx::WAKE_BELOW.store(v, Relaxed),
                    1 => ownrx::REORDER_TIMEOUT_US.store(v, Relaxed),
                    2 => ownrx::SKIP_US.store(v, Relaxed),
                    3 => ownrx::COPY_BELOW.store(v, Relaxed),
                    _ => ownrx::COPY_RESERVE.store(v, Relaxed),
                }
            }
            let mut line = alloc::format!(
                "console: ownrx wake_below {} reorder_us {} skip_us {} copy_below {} copy_reserve {}",
                ownrx::WAKE_BELOW.load(Relaxed),
                ownrx::REORDER_TIMEOUT_US.load(Relaxed),
                ownrx::SKIP_US.load(Relaxed),
                ownrx::COPY_BELOW.load(Relaxed),
                ownrx::COPY_RESERVE.load(Relaxed)
            );
            for (k, v) in ownrx::counters() {
                line.push_str(&alloc::format!(" {k} {v}"));
            }
            ownrx::RING_LEAST.store(u32::MAX, Relaxed);
            log::info!("{line}");
        }
        // `nget tcp|tls HOST PORT PATH BYTES` / `nput …` — an HTTP download of the
        // first BYTES of PATH / an upload of BYTES to PATH, timed, with the radio's counters
        Some(cmd @ ("nget" | "nput")) => {
            let (Some(kind), Some(host), Some(port), Some(path), Some(bytes)) = (
                w.next(),
                w.next(),
                w.next().and_then(|p| p.parse::<u16>().ok()),
                w.next(),
                w.next().and_then(|p| p.parse::<usize>().ok()),
            ) else {
                log::warn!("console: usage: {cmd} tcp|raw|tls HOST PORT PATH BYTES");
                return true;
            };
            let (tls, raw) = (kind == "tls", kind == "raw");
            transfer(net, cmd == "nget", tls, raw, host, port, path, bytes).await;
        }
        // `ncall SECONDS` — the network load of a call, without the service
        Some("ncall") => {
            let secs = w.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(20);
            call_proxy(net, secs.clamp(2, 120)).await;
        }
        // `scall SECONDS [TAP_MS] [REST_KB] [MIC 0|1|2] [RX_BYTES] [BATCH]` — a call's session
        // without the service: an answer that is cut TAP_MS in and ends REST_KB later
        Some("scall") => {
            let mut n = |or: u64| w.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(or);
            let (secs, tap_ms, rest_kb) = (n(20), n(4000), n(3000));
            let (mic, rx, batch) = (n(1) as u8, n(2048) as usize, n(1) as u32);
            super::callsim::run(
                net,
                secs.clamp(5, 120),
                tap_ms,
                rest_kb as usize,
                mic,
                rx,
                batch,
            )
            .await;
        }
        // `scalldl HOST BYTES [SECONDS [TAP_MS [REST_KB]]]` — `scall` while a TLS
        // download of BYTES from HOST (port 443, `/100MB.bin`) runs: a backend transfer
        // during a call. Both print their own lines.
        Some("scalldl") => {
            let (Some(host), Some(bytes)) =
                (w.next(), w.next().and_then(|p| p.parse::<usize>().ok()))
            else {
                log::warn!("console: usage: scalldl HOST BYTES [SECONDS [TAP_MS [REST_KB]]]");
                return true;
            };
            let mut n = |or: u64| w.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(or);
            let (secs, tap_ms, rest_kb) = (n(14), n(3000), n(1500));
            embassy_futures::join::join(
                transfer(net, true, true, false, host, 443, "/100MB.bin", bytes),
                super::callsim::run(
                    net,
                    secs.clamp(5, 120),
                    tap_ms,
                    rest_kb as usize,
                    1,
                    2048,
                    1,
                ),
            )
            .await;
        }
        // `allocbench` — what a C allocation and its release cost (MbedTLS's
        // bignums allocate for most operations): 20000 pairs of 32 bytes, with and without
        // the low-water mark's counting, and the internal heap's own part
        Some("allocbench") => {
            for tracked in [true, false] {
                crate::mem::track(tracked);
                let t0 = embassy_time::Instant::now();
                for _ in 0..20_000 {
                    // SAFETY: allocated here, freed at once
                    unsafe {
                        let p = crate::mem::calloc(1, 32);
                        crate::mem::free(core::hint::black_box(p));
                    }
                }
                log::info!(
                    "console: allocbench: {} ns per calloc+free (low-water tracking {tracked})",
                    t0.elapsed().as_micros() * 1000 / 20_000
                );
            }
            crate::mem::track(true);
            // the internal heap alone (its lock and its list of free blocks), the same blocks
            let layout = core::alloc::Layout::from_size_align(36, 4).expect("a layout");
            let t0 = embassy_time::Instant::now();
            for _ in 0..20_000 {
                // SAFETY: allocated here, freed at once with its layout
                unsafe {
                    let p = esp_alloc::HEAP
                        .alloc_caps(esp_alloc::MemoryCapability::Internal.into(), layout);
                    core::alloc::GlobalAlloc::dealloc(
                        &esp_alloc::HEAP,
                        core::hint::black_box(p),
                        layout,
                    );
                }
            }
            log::info!(
                "console: allocbench: {} ns per alloc+dealloc of the internal heap alone",
                t0.elapsed().as_micros() * 1000 / 20_000
            );
        }
        // `tlsresume on|off` — kept session tickets are offered (off: every
        // handshake is a full one); `tlsresume bad` — the next one with a wrong PSK (the
        // fallback); `pskmode dhe|ke|both` — the resumptions offered: with an
        // ECDHE share (`psk_dhe_ke`, the default), without (`psk_ke`), or both (the server
        // picks). For connections opened from now on.
        Some("tlsresume") => {
            use core::sync::atomic::Ordering::Relaxed;
            match w.next() {
                Some("on") => crate::net::tls::RESUME.store(true, Relaxed),
                Some("off") => crate::net::tls::RESUME.store(false, Relaxed),
                Some("bad") => crate::net::tickets::BAD_PSK.store(true, Relaxed),
                _ => {}
            }
            log::info!(
                "console: tlsresume {}",
                if crate::net::tls::RESUME.load(Relaxed) {
                    "on"
                } else {
                    "off"
                }
            );
        }
        Some("pskmode") => {
            use core::sync::atomic::Ordering::Relaxed;
            use mbedtls_rs::sys::{
                MBEDTLS_SSL_TLS1_3_KEY_EXCHANGE_MODE_EPHEMERAL as E,
                MBEDTLS_SSL_TLS1_3_KEY_EXCHANGE_MODE_PSK as K,
                MBEDTLS_SSL_TLS1_3_KEY_EXCHANGE_MODE_PSK_EPHEMERAL as D,
            };
            let m = match w.next() {
                Some("dhe") => Some(E | D),
                Some("ke") => Some(E | K),
                Some("both") => Some(E | K | D),
                _ => None,
            };
            if let Some(m) = m {
                crate::net::tls::KEX_MODES.store(m as u8, Relaxed);
            }
            log::info!(
                "console: pskmode {:#x}",
                crate::net::tls::KEX_MODES.load(Relaxed)
            );
        }
        _ => return false,
    }
    true
}

/// one timed transfer (see `nget` / `nput`).
#[allow(clippy::too_many_arguments)]
async fn transfer(
    net: &EspNet,
    download: bool,
    tls: bool,
    zero_copy: bool,
    host: &str,
    port: u16,
    path: &str,
    bytes: usize,
) {
    use core::sync::atomic::Ordering::Relaxed;
    use esp_radio::wifi::{RX_QUEUE_DROPPED, RX_QUEUE_PEAK, TX_QUEUE_FULL};
    let security = if tls {
        Security::Tls {
            alpn: &["http/1.1"],
        }
    } else {
        Security::Plain
    };
    let what = if download { "nget" } else { "nput" };
    let kind = if tls {
        "tls"
    } else if zero_copy {
        "raw"
    } else {
        "tcp"
    };
    let t0 = embassy_time::Instant::now();
    let mut conn = match net
        .connect(&Endpoint {
            host,
            port,
            security,
        })
        .await
    {
        Ok(c) => c,
        Err(e) => {
            log::info!("console: {what} {kind} {host}: connect failed: {e}");
            return;
        }
    };
    let open_ms = t0.elapsed().as_millis();
    let (drop0, full0) = (RX_QUEUE_DROPPED.load(Relaxed), TX_QUEUE_FULL.load(Relaxed));
    RX_QUEUE_PEAK.store(0, Relaxed);
    // (the allocator's own low-water mark, taken at every allocation: a sample of the free
    // heap between two reads misses the moments at which a window's worth of frames waits)
    let low0 = crate::mem::internal_free();
    let ext0 = crate::mem::external_free();
    crate::mem::reset_watermarks();
    let radio = RadioCount::now();
    let mut req = heapless::String::<256>::new();
    let _ = if download {
        core::fmt::write(
            &mut req,
            format_args!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: curl/8.5.0\r\nAccept: */*\r\nRange: bytes=0-{}\r\nConnection: close\r\n\r\n",
                bytes.saturating_sub(1)
            ),
        )
    } else {
        core::fmt::write(
            &mut req,
            format_args!(
                "POST {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: curl/8.5.0\r\nAccept: */*\r\nContent-Type: application/octet-stream\r\nContent-Length: {bytes}\r\nConnection: close\r\n\r\n"
            ),
        )
    };
    let mut buf = alloc::vec![0x55u8; 4096];
    let t1 = embassy_time::Instant::now();
    let mut done = 0usize;
    let mut status = heapless::String::<24>::new();
    let r: Result<(), station::platform::NetError> = async {
        conn.write_all(req.as_bytes()).await?;
        conn.flush().await?;
        if download && zero_copy {
            // the received frames themselves (`tcp::Socket::read_seg`): nothing is copied; each
            // payload is touched in place, as a reader that decrypts there would
            let sock = conn
                .plain_socket()
                .ok_or(station::platform::NetError::Tls)?;
            while done < bytes {
                let Some(mut seg) = sock
                    .read_seg()
                    .await
                    .map_err(|_| station::platform::NetError::Closed)?
                else {
                    break;
                };
                if done == 0 {
                    let line = core::str::from_utf8(&seg[..seg.len().min(15)]).unwrap_or("?");
                    let _ = status.push_str(line.lines().next().unwrap_or(""));
                }
                if let Some(b) = seg.last_mut() {
                    *b ^= 0x55;
                }
                done += seg.len();
            }
        } else if download {
            while done < bytes {
                // (a read that waits long: what our TCP holds then, once a second at most)
                let n = {
                    let mut slow = core::pin::pin!(conn.read(&mut buf));
                    match embassy_time::with_timeout(
                        embassy_time::Duration::from_millis(300),
                        slow.as_mut(),
                    )
                    .await
                    {
                        Ok(r) => r?,
                        Err(_) => {
                            log::info!(
                                "console: {what} slow read at {done} B: {}",
                                crate::net::tcp::snapshot()
                            );
                            slow.await?
                        }
                    }
                };
                if n == 0 {
                    break;
                }
                if done == 0 {
                    let line = core::str::from_utf8(&buf[..n.min(15)]).unwrap_or("?");
                    let _ = status.push_str(line.lines().next().unwrap_or(""));
                }
                done += n;
            }
        } else {
            while done < bytes {
                let n = buf.len().min(bytes - done);
                conn.write_all(&buf[..n]).await?;
                done += n;
            }
            conn.flush().await?;
            // (the answer comes when the host has all of it)
            let mut head = [0u8; 15];
            let n = conn.read(&mut head).await?;
            let _ = status.push_str(
                core::str::from_utf8(&head[..n])
                    .unwrap_or("?")
                    .lines()
                    .next()
                    .unwrap_or(""),
            );
        }
        Ok(())
    }
    .await;
    let ms = t1.elapsed().as_millis().max(1);
    conn.close().await;
    log::info!(
        "console: {what} {kind} {host}: {done} B in {ms} ms = {} kB/s ({status:?}, {r:?}; opened in {open_ms} ms); radio: {} received frames dropped (queue peak {}), sender held {} times; internal heap {} B free before, lowest {} B; psram {} B free before, lowest {} B",
        done as u64 / ms,
        RX_QUEUE_DROPPED.load(Relaxed) - drop0,
        RX_QUEUE_PEAK.load(Relaxed),
        TX_QUEUE_FULL.load(Relaxed) - full0,
        low0,
        crate::mem::watermarks().0,
        ext0,
        crate::mem::watermarks().1,
    );
    log::info!("console: {what} {kind} {host}: {}", radio.since());
}

/// what a call asks of the network core, without the service and without an
/// account (`ncall SECONDS`): one TLS connection is read as fast as it delivers (the rest of
/// an answer that was cut off), a second one carries 64 kB/s upwards in a frame every 40 ms
/// (the microphone), and a quiet tone is fed to the speaker the way a call feeds its audio.
/// Both connections go to a public speed-test host with dummy bytes.
async fn call_proxy(net: &EspNet, secs: u64) {
    use super::callsim::{HOST, PORT};
    use core::sync::atomic::Ordering::Relaxed;
    use embassy_time::{Duration, Instant, Timer, with_deadline};
    use esp_radio::wifi::{RX_QUEUE_DROPPED, RX_QUEUE_PEAK};
    const FRAME: usize = 2560;
    let open = || async {
        net.connect(&Endpoint {
            host: HOST,
            port: PORT,
            security: Security::Tls {
                alpn: &["http/1.1"],
            },
        })
        .await
    };
    // (the low-water mark of the whole exercise, the two handshakes included)
    let low0 = crate::mem::internal_free();
    crate::mem::reset_watermarks();
    // (the download is the connection whose seconds are counted: `NET` lines)
    crate::probe::netstat::WATCH_NEXT.store(true, Relaxed);
    let (Ok(mut down), Ok(mut up)) = (open().await, open().await) else {
        log::info!("console: ncall: connect failed");
        return;
    };
    let frames = secs as usize * 25;
    let mut req = heapless::String::<256>::new();
    let _ = core::fmt::write(
        &mut req,
        format_args!(
            "POST /__up HTTP/1.1\r\nHost: {HOST}\r\nUser-Agent: curl/8.5.0\r\nAccept: */*\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            frames * FRAME
        ),
    );
    // (no more than the station can read in the time: the host counts what is asked for,
    // and refuses after some hundred megabytes)
    let mut get = heapless::String::<192>::new();
    let _ = core::fmt::write(
        &mut get,
        format_args!(
            "GET /__down?bytes={} HTTP/1.1\r\nHost: {HOST}\r\nUser-Agent: curl/8.5.0\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            secs * 900_000
        ),
    );
    let started = async {
        up.write_all(req.as_bytes()).await?;
        down.write_all(get.as_bytes()).await?;
        down.flush().await
    }
    .await;
    if let Err(e) = started {
        log::info!("console: ncall: {e}");
        return;
    }
    let drop0 = RX_QUEUE_DROPPED.load(Relaxed);
    RX_QUEUE_PEAK.store(0, Relaxed);
    let t0 = Instant::now();
    let end = t0 + Duration::from_secs(secs);
    let downloading = async {
        // (2 kB: the unit in which a call reads its socket)
        let mut buf = alloc::vec![0u8; 2048];
        let mut got = 0usize;
        while let Ok(Ok(n)) = with_deadline(end, down.read(&mut buf)).await {
            if n == 0 {
                break;
            }
            got += n;
        }
        got
    };
    let uploading = async {
        let frame = alloc::vec![0x55u8; FRAME];
        let (mut sent, mut late) = (0usize, 0u64);
        for i in 0..frames {
            let due = t0 + Duration::from_millis(40 * i as u64);
            Timer::at(due).await;
            late = late.max(due.elapsed().as_millis());
            if up.write_all(&frame).await.is_err() || up.flush().await.is_err() {
                break;
            }
            sent += FRAME;
        }
        (sent, late)
    };
    let tone = (0..secs as usize * 24_000).map(|i| if i / 27 % 2 == 0 { 600 } else { -600 });
    let playing = super::bringup::play_iter(24_000, tone);
    let (got, (sent, late), ()) =
        embassy_futures::join::join3(downloading, uploading, playing).await;
    let ms = t0.elapsed().as_millis().max(1);
    log::info!(
        "console: ncall: down {got} B in {ms} ms = {} kB/s, while up {sent} B = {} kB/s in 40 ms frames (a frame was at most {late} ms late) and 24 kHz audio played; radio: {} received frames dropped (queue peak {}); internal heap {low0} B free before, lowest {} B (handshakes included)",
        got as u64 / ms,
        sent as u64 / ms,
        RX_QUEUE_DROPPED.load(Relaxed) - drop0,
        RX_QUEUE_PEAK.load(Relaxed),
        crate::mem::watermarks().0,
    );
    up.close().await;
    down.close().await;
}

/// the radio's receive counters at one moment, to print what changed since.
pub struct RadioCount(
    [u32; 28],
    #[cfg_attr(feature = "blob-rx", allow(dead_code))] [u32; OWN_N],
);

/// The own receive path's counters (esp-radio `wifi::ownrx`).
#[cfg(not(feature = "blob-rx"))]
const OWN_N: usize = esp_radio::wifi::ownrx::COUNTERS;
#[cfg(feature = "blob-rx")]
const OWN_N: usize = 0;

impl RadioCount {
    fn read() -> [u32; 28] {
        use core::sync::atomic::Ordering::Relaxed;
        use esp_radio::wifi::{RX_QUEUE_DROPPED, rxhold as h, rxpace as p};
        let t = crate::net::tcp::totals().s;
        [
            h::RX_SEGS.load(Relaxed),
            h::RX_RETX.load(Relaxed),
            RX_QUEUE_DROPPED.load(Relaxed) as u32,
            p::HOLDS.load(Relaxed),
            p::HOLD_FALLBACKS.load(Relaxed),
            p::HOLD_US_TOTAL.load(Relaxed),
            h::PACE_RING_FULL.load(Relaxed),
            h::PACE_TX_FULL.load(Relaxed),
            h::PACE_TX_DONE.load(Relaxed),
            h::PACE_HIST[0].load(Relaxed),
            h::PACE_HIST[1].load(Relaxed),
            h::PACE_HIST[2].load(Relaxed),
            h::PACE_HIST[3].load(Relaxed) + (h::PACE_HIST[4].load(Relaxed) << 16),
            h::PACE_HIST[5].load(Relaxed),
            p::TX_RELEASES.load(Relaxed),
            h::PACE_TOOK.load(Relaxed),
            h::PACE_TOOK_FALLBACK.load(Relaxed),
            t.segs_in,
            t.overflow_dropped,
            t.ooo_dropped,
            t.dup_in,
            t.retransmits,
            t.rtos,
            t.acks_out,
            t.ooo_kept,
            t.copied,
            t.spilled,
            crate::net::tcp::COPIES_REFUSED.load(Relaxed),
        ]
    }

    /// Now; the maxima start again from 0.
    pub fn now() -> Self {
        use core::sync::atomic::Ordering::Relaxed;
        esp_radio::wifi::rxpace::HOLD_US_MAX.store(0, Relaxed);
        esp_radio::wifi::rxhold::RX_PER_WAKE_MAX.store(0, Relaxed);
        crate::net::tcp::COPIES_PEAK.store(crate::net::tcp::copies(), Relaxed);
        Self(Self::read(), Self::own())
    }

    /// The own receive path's counters (zeros with `blob-rx`).
    fn own() -> [u32; OWN_N] {
        #[cfg(not(feature = "blob-rx"))]
        return esp_radio::wifi::ownrx::counters().map(|(_, v)| v);
        #[cfg(feature = "blob-rx")]
        [0; OWN_N]
    }

    /// Since boot.
    pub fn zero() -> Self {
        Self([0; 28], [0; OWN_N])
    }

    /// What changed since `self`, as text.
    pub fn since(&self) -> alloc::string::String {
        use core::sync::atomic::Ordering::Relaxed;
        let n = Self::read();
        let d: [u32; 28] = core::array::from_fn(|i| n[i].wrapping_sub(self.0[i]));
        alloc::format!(
            "RXSTAT segments {} resent {} dropped {} holds {} fallbacks {} hold_ms {} longest_us {} hist {}/{}/{}/{}/{}/{} ring_full {} tx_full {} tx_done_in_hold {} per_wake_max {} tx_releases {} took_in_holds {} took_in_fallbacks {} tcp_segs {} tcp_overflow {} tcp_ooo {} tcp_dup {} tcp_retx {} tcp_rto {} tcp_acks {} tcp_ooo_kept {} tcp_copied {} tcp_spilled {} copies_refused {} copies_peak {}",
            d[0],
            d[1],
            d[2],
            d[3],
            d[4],
            d[5] / 1000,
            esp_radio::wifi::rxpace::HOLD_US_MAX.load(Relaxed),
            d[9],
            d[10],
            d[11],
            d[12] & 0xffff,
            d[12] >> 16,
            d[13],
            d[6],
            d[7],
            d[8],
            esp_radio::wifi::rxhold::RX_PER_WAKE_MAX.load(Relaxed),
            d[14],
            d[15],
            d[16],
            d[17],
            d[18],
            d[19],
            d[20],
            d[21],
            d[22],
            d[23],
            d[24],
            d[25],
            d[26],
            d[27],
            crate::net::tcp::COPIES_PEAK.load(Relaxed),
        ) + &self.own_since()
    }

    /// The own receive path's counters that changed since `self` (names as in `ownrx`).
    fn own_since(&self) -> alloc::string::String {
        #[cfg(not(feature = "blob-rx"))]
        {
            use core::sync::atomic::Ordering::Relaxed;
            use esp_radio::wifi::ownrx;
            let mut out = alloc::string::String::new();
            for (i, (k, v)) in ownrx::counters().into_iter().enumerate() {
                // levels (ring size and state) as they are, counts as differences
                let v = if i >= ownrx::LEVELS_FROM {
                    v
                } else {
                    v.wrapping_sub(self.1[i])
                };
                out.push_str(&alloc::format!(" own_{k} {v}"));
            }
            ownrx::RING_LEAST.store(u32::MAX, Relaxed);
            out
        }
        #[cfg(feature = "blob-rx")]
        alloc::string::String::new()
    }
}

/// the APP core's TLS reader's counters (`reset`: from 0 again).
pub fn reader_stats(reset: bool) -> alloc::string::String {
    use core::sync::atomic::Ordering::Relaxed;
    let s = &netrun::reader::STATS;
    let t = alloc::format!(
        "READER {} segments {} kB, {} steps, longest step {} us, {} times the job took nothing (playout or queue full); most queued for it {}, parked {}; opening records {} ms, the job {} ms; woken {} times, {} us on average, at most {} us",
        s.segs.load(Relaxed),
        s.bytes.load(Relaxed) / 1000,
        s.steps.load(Relaxed),
        s.busy_us.load(Relaxed),
        s.blocked.load(Relaxed),
        s.queued_max.load(Relaxed),
        s.park_max.load(Relaxed),
        s.open_us.load(Relaxed) / 1000,
        s.feed_us.load(Relaxed) / 1000,
        s.wakes.load(Relaxed),
        s.wake_sum_us.load(Relaxed) / s.wakes.load(Relaxed).max(1),
        s.wake_max_us.load(Relaxed),
    );
    if reset {
        for c in [
            &s.segs,
            &s.bytes,
            &s.steps,
            &s.busy_us,
            &s.blocked,
            &s.queued_max,
            &s.park_max,
            &s.open_us,
            &s.feed_us,
            &s.wake_max_us,
            &s.wake_sum_us,
            &s.wakes,
        ] {
            c.store(0, Relaxed);
        }
    }
    t
}
