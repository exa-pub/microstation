//! A line-oriented debug console on the log port's receiver (the Core2's UART0, the
//! Waveshare board's USB-Serial-JTAG): for bring-up on hardware
//! (`espflash monitor`) and for the emulator tests. Commands:
//!
//! * `mem` — both heaps, now and low-water marks
//! * `lastcall` — the turn record of the last (or current) call: server events, turn states,
//!   what the station's voice detector heard and how loud, the end-of-turn fallbacks
//!   (`grokvoice::turnlog`; for a call that got stuck)
//! * `time` — the wall clock
//! * `dim on|off` — the backlight's dimming
//! * feature `console-probe` (bring-up builds and the emulator's test images, never
//!   production): `tls HOST PORT` — open a verified TLS connection, send `HEAD /`, print the
//!   status line; `tcp HOST PORT` — the same without TLS (the station binary); `panic` — panic
//!   on purpose (crash screen, backtrace, reboot); `hang` — stop this core with its interrupts
//!   masked (the watchdog's reset); `panic thread` and `hang thread` do it in a thread of
//!   their own, as the WiFi library's would (what a reset leaves in the CPU differs)
//! * bench images (feature `bringup`): the commands of `crate::bench`, handed in by `main`
//! * `fwupdate [status|check|apply|cancel|FILE]` — the firmware updater, as the owner (the
//!   bot's `fwupdate` goes through its shell and may need a confirmation on the screen)
#[cfg(all(feature = "console-probe", feature = "radio"))]
use embedded_io_async::{Read, Write};
#[cfg(all(feature = "console-probe", feature = "radio"))]
use station::platform::{Connection, Endpoint, Net, Security};

/// The network the probes use: the station binary's; the bring-up image has none.
#[cfg(feature = "radio")]
pub type EspNet = crate::net::tls::EspNet;
#[cfg(not(feature = "radio"))]
pub type EspNet = ();

/// Reads lines from `rx` and runs them: `more` first (a bench image's commands: true when it
/// took the line), then the console's own.
pub async fn run(
    mut rx: impl embedded_io_async::Read,
    net: EspNet,
    more: impl AsyncFn(&str, &EspNet) -> bool,
) -> ! {
    // (192: the bring-up commands take a URL and a password on one line)
    let mut line = heapless::String::<192>::new();
    let mut buf = [0u8; 32];
    loop {
        let n = match embedded_io_async::Read::read(&mut rx, &mut buf).await {
            Ok(n) => n,
            Err(e) => {
                log::warn!("console: {:?}", embedded_io_async::Error::kind(&e));
                continue;
            }
        };
        for &b in &buf[..n] {
            match b {
                b'\r' | b'\n' => {
                    if !line.is_empty() {
                        if !more(line.as_str(), &net).await {
                            exec(line.as_str(), &net).await;
                        }
                        line.clear();
                    }
                }
                0x20..=0x7e => {
                    let _ = line.push(b as char);
                }
                _ => {}
            }
        }
    }
}

/// `panic`, on the calling thread.
#[cfg(feature = "console-probe")]
extern "C" fn stop_panic(_: *mut core::ffi::c_void) {
    panic!("requested on the console")
}

/// `hang`, on the calling thread.
#[cfg(feature = "console-probe")]
extern "C" fn stop_hang(_: *mut core::ffi::c_void) {
    log::warn!("console: this core stops here");
    // SAFETY: never released
    let _ = unsafe { critical_section::acquire() };
    #[allow(clippy::empty_loop)]
    loop {}
}

async fn exec(line: &str, net: &EspNet) {
    #[cfg(not(all(feature = "console-probe", feature = "radio")))]
    let _ = net;
    let mut w = line.split_ascii_whitespace();
    match w.next() {
        Some("mem") => crate::mem::report("console"),
        Some("lastcall") => station::turnlog::print(|line| log::info!("{line}")),
        Some("time") => log::info!("console: unix {:?}", crate::platform::clock::now_unix()),
        #[cfg(feature = "console-probe")]
        Some(cmd @ ("panic" | "hang")) => {
            let stop: extern "C" fn(*mut core::ffi::c_void) = match cmd {
                "panic" => stop_panic,
                _ => stop_hang,
            };
            match w.next() {
                #[cfg(feature = "wifi-radio")]
                // SAFETY: the thread takes no parameter
                Some("thread") => unsafe {
                    let _ = esp_radio_rtos_driver::task_create(
                        "stop",
                        stop,
                        core::ptr::null_mut(),
                        1,
                        Some(0),
                        8192,
                    );
                },
                _ => stop(core::ptr::null_mut()),
            }
        }
        // the backlight's dimming (station::dim): `dim off` keeps the screen lit
        Some("dim") => {
            let on = w.next() != Some("off");
            crate::SHARED
                .dim_enabled
                .store(on, core::sync::atomic::Ordering::Relaxed);
            log::info!("console: dimming {}", if on { "on" } else { "off" });
        }
        // the station's own commands: answered in the log by its update service
        Some("fwupdate") => {
            if crate::SHARED.console.try_send(line.into()).is_err() {
                log::warn!("console: busy");
            }
        }
        #[cfg(feature = "prof")]
        Some("prof") => match w.next() {
            Some("dump") => crate::prof::dump(),
            _ => crate::prof::arm(),
        },
        #[cfg(all(feature = "console-probe", feature = "radio"))]
        Some(cmd @ ("tls" | "tcp")) => {
            let (Some(host), Some(port)) = (w.next(), w.next().and_then(|p| p.parse::<u16>().ok()))
            else {
                log::warn!("console: usage: {cmd} HOST PORT");
                return;
            };
            let security = if cmd == "tls" {
                Security::Tls {
                    alpn: &["http/1.1"],
                }
            } else {
                Security::Plain
            };
            let t0 = embassy_time::Instant::now();
            let (free_i, free_e) = (crate::mem::internal_free(), crate::mem::external_free());
            match net
                .connect(&Endpoint {
                    host,
                    port,
                    security,
                })
                .await
            {
                Ok(mut conn) => {
                    let open_ms = t0.elapsed().as_millis();
                    let frames = netrun::radio::sta_rx_held();
                    // (signed: other tasks may free memory meanwhile)
                    let used = |before: usize, now: usize| before as i64 - now as i64;
                    let (used_i, used_e) = (
                        used(free_i, crate::mem::internal_free()),
                        used(free_e, crate::mem::external_free()),
                    );
                    let mut req = heapless::String::<160>::new();
                    let _ = core::fmt::write(
                        &mut req,
                        format_args!(
                            "HEAD / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
                        ),
                    );
                    let mut head = [0u8; 64];
                    let r = async {
                        conn.write_all(req.as_bytes()).await?;
                        conn.flush().await?;
                        conn.read(&mut head).await
                    }
                    .await;
                    // The answer read to its end (the peer closes; at most 2 s): no frame of it
                    // is alive any more, so what the open connection still holds of internal
                    // RAM is its own. Frames alive belong to the radio's budget
                    // (`RADIO_RX_QUEUE`), not to the connection.
                    let mut rest = [0u8; 256];
                    for _ in 0..64 {
                        match embassy_time::with_timeout(
                            embassy_time::Duration::from_secs(2),
                            conn.read(&mut rest),
                        )
                        .await
                        {
                            Ok(Ok(n)) if n > 0 => {}
                            _ => break,
                        }
                    }
                    let own_i = used(free_i, crate::mem::internal_free());
                    let frames_after = netrun::radio::sta_rx_held();
                    conn.close().await;
                    match r {
                        Ok(n) => {
                            let text = core::str::from_utf8(&head[..n]).unwrap_or("?");
                            log::info!(
                                "console: {cmd} {host}:{port} ok in {open_ms} ms: {:?} (open connection: internal {used_i} B, psram {used_e} B); frames alive then {frames}; read to its end: internal {own_i} B, frames alive {frames_after}",
                                text.lines().next().unwrap_or("")
                            );
                        }
                        Err(e) => log::info!("console: {cmd} {host}:{port} connected, then: {e}"),
                    }
                }
                Err(e) => log::info!(
                    "console: {cmd} {host}:{port} failed after {} ms: {e}",
                    t0.elapsed().as_millis()
                ),
            }
        }
        _ => log::info!(
            "console: commands: mem, time, dim on|off, fwupdate …{}",
            match (cfg!(feature = "console-probe"), cfg!(feature = "radio")) {
                (true, true) => ", tls HOST PORT, tcp HOST PORT, panic, hang",
                (true, false) => ", panic, hang",
                _ => "",
            }
        ),
    }
}
