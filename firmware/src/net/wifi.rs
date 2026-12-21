//! The WiFi station behind `station::platform::Wifi` (the address: `netrun::ip`).
//!
//! A driver task owns the radio ([`Radio`]: esp-radio's controller, [`esp`], or the ESP32-C6
//! behind ESP-Hosted, [`hosted`]); the `EspWifi` handle the app task holds sends it commands
//! and receives events. Every `connect` / `disconnect` starts a new *epoch*: results
//! that belong to an older one are dropped, which gives the trait's guarantees (no
//! `ConnectFailed` after an abort, no `Disconnected` after a requested disconnect or a switch).
use alloc::{string::String, vec::Vec};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

use embassy_futures::select::{Either, Either3, select, select3};
use embassy_sync::{
    blocking_mutex::{Mutex, raw::CriticalSectionRawMutex},
    channel::Channel,
};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use station::platform::{
    Credentials, LinkError, LinkInfo, LinkStatus, ScanEntry, Wifi, WifiAuth, WifiError, WifiEvent,
};

#[cfg(feature = "wifi-radio")]
pub mod esp;
#[cfg(feature = "wifi-hosted")]
pub mod hosted;

/// What the driver task needs of the radio.
pub trait Radio {
    /// An access point's security, as a scan saw it.
    type Auth: Copy;
    /// Why an association ended or failed.
    type Reason: Copy + core::fmt::Debug;
    /// The access points around (at most 32).
    async fn scan(&mut self) -> Result<Vec<Ap<Self::Auth>>, ()>;
    /// The network to join next.
    async fn configure(&mut self, t: &Target<'_, Self::Auth>) -> Result<(), Rejected>;
    /// Associate with the configured network.
    async fn connect(&mut self) -> Result<Assoc, Option<Self::Reason>>;
    /// Waits until the association ends; `None`: the driver could not say why.
    async fn wait_for_disconnect(&mut self) -> Option<Self::Reason>;
    async fn disconnect(&mut self);
    fn is_connected(&self) -> bool;
    /// The signal of the access point joined, in dBm.
    async fn rssi(&mut self) -> Option<i32>;
    async fn set_power_saving(&mut self, on: bool) -> Result<(), ()>;
    /// What the station hears of a lost or refused association.
    fn link_error(reason: Self::Reason, secured: bool) -> LinkError;
    /// The access point was not found (on the channel it was asked on).
    fn not_found(reason: Self::Reason) -> bool;
    fn auth(a: Option<Self::Auth>) -> WifiAuth;
}

/// An access point a scan saw.
pub struct Ap<A> {
    pub ssid: String,
    pub auth: Option<A>,
    pub bssid: [u8; 6],
    pub rssi: i8,
    pub channel: u8,
}

/// The network to join: its name and key, the security the last scan saw for it, and where.
#[derive(Clone)]
pub struct Target<'a, A> {
    pub ssid: &'a str,
    pub password: &'a [u8],
    // (the C6 reads the security from the beacon itself)
    #[cfg_attr(feature = "wifi-hosted", allow(dead_code))]
    pub auth: Option<A>,
    pub bssid: Option<[u8; 6]>,
    /// The access point's channel, if known.
    pub channel: Option<u8>,
    pub scan: Scan,
}

/// How the radio looks for the access point before it joins.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scan {
    /// The driver's default.
    Default,
    /// The first one found (on its channel, if one is given).
    Fast,
    /// Every channel scanned first, the strongest taken.
    AllChannels,
}

/// Why [`Radio::configure`] refused.
#[derive(Debug)]
pub enum Rejected {
    /// The name or the key cannot be given to the driver (too long).
    Credentials,
    /// The driver refused the configuration.
    Driver,
}

/// An association.
pub struct Assoc {
    pub bssid: [u8; 6],
    pub channel: u8,
}

type Cs = CriticalSectionRawMutex;

enum Cmd {
    Scan,
    Connect(u32, Credentials),
    Disconnect,
    PowerSave(bool),
    /// Bring-up: the driver leaves the access point behind the station's back, as if the
    /// access point had gone (the station sees a lost link and connects again).
    #[cfg(feature = "bringup")]
    Kick,
}

/// Bring-up (`wifikick`): lose the access point as if it had gone away.
#[cfg(feature = "bringup")]
pub fn kick() {
    if CMD.try_send(Cmd::Kick).is_err() {
        log::warn!("wifi: kick not sent (the driver is busy)");
    }
}

/// Let the radio sleep between the access point's DTIM beacons when the station says that
/// nothing is happening (`Wifi::set_power_save`, `station::wifi::POWER_SAVE_AFTER`; esp-radio's
/// `WifiController::set_power_saving(PowerSaveMode::Minimum)`, the WiFi library's
/// `WIFI_PS_MIN_MODEM`). Measured on a Core2: 673 mW idle with the radio awake, 440 to 500 mW
/// asleep; no disconnect in 19 idle minutes. With `false` the radio never sleeps
/// (`PowerSaveMode::None`, as esp-radio sets it at start).
const WIFI_POWER_SAVE: bool = true;

static CMD: Channel<Cs, Cmd, 4> = Channel::new();
/// (epoch, event); scan results carry epoch 0 and are always delivered.
static EVT: Channel<Cs, (u32, WifiEvent), 4> = Channel::new();
static EPOCH: AtomicU32 = AtomicU32::new(1);
static LINK: Mutex<Cs, RefCell<LinkStatus>> = Mutex::new(RefCell::new(LinkStatus::Down));

fn set_link(s: LinkStatus) {
    LINK.lock(|l| *l.borrow_mut() = s);
}

/// How long to wait for an address after association.
const DHCP_TIMEOUT: Duration = Duration::from_secs(15);
/// ... from an access point that was picked for its signal (see `Cmd::Connect`).
const DHCP_TIMEOUT_PICKED: Duration = Duration::from_secs(6);

pub struct EspWifi;

impl Wifi for EspWifi {
    async fn scan(&mut self) -> Result<(), WifiError> {
        CMD.send(Cmd::Scan).await;
        Ok(())
    }

    async fn connect(&mut self, creds: &Credentials) -> Result<(), WifiError> {
        if creds.ssid.is_empty() || creds.ssid.len() > 32 || creds.password.len() > 64 {
            return Err(WifiError::InvalidCredentials);
        }
        let epoch = EPOCH.fetch_add(1, Relaxed) + 1;
        set_link(LinkStatus::Connecting);
        CMD.send(Cmd::Connect(epoch, creds.clone())).await;
        Ok(())
    }

    async fn disconnect(&mut self) {
        // a new epoch: whatever the driver still reports about the old one is dropped
        EPOCH.fetch_add(1, Relaxed);
        set_link(LinkStatus::Down);
        CMD.send(Cmd::Disconnect).await;
    }

    fn status(&self) -> LinkStatus {
        LINK.lock(|l| l.borrow().clone())
    }

    fn set_power_save(&mut self, on: bool) {
        // (a full queue: the driver is busy connecting; the station says it again when
        // its mind changes, and a new connection starts awake)
        if WIFI_POWER_SAVE && CMD.try_send(Cmd::PowerSave(on)).is_err() {
            log::warn!("wifi: power saving not switched (the driver is busy)");
        }
    }

    async fn next_event(&mut self) -> WifiEvent {
        loop {
            let (epoch, ev) = EVT.receive().await;
            if epoch == 0 || epoch == EPOCH.load(Relaxed) {
                return ev;
            }
        }
    }
}

/// What a scan saw of the access points: their network's name, security, address and signal.
type Seen<A> = Vec<(String, Option<A>, [u8; 6], i8)>;

fn remember<A: Copy>(seen: &mut Seen<A>, aps: &[Ap<A>]) {
    seen.clear();
    for ap in aps {
        seen.push((ap.ssid.clone(), ap.auth, ap.bssid, ap.rssi));
    }
}

/// The driver task. Runs on the core the controller was created on.
pub async fn run<R: Radio>(mut controller: R) -> ! {
    // the access points seen by the last scan: their security, to pick the right key
    // handshake, and who they are and how strong, to pick the one to join
    let mut seen: Seen<R::Auth> = Vec::new();
    let mut connected: Option<u32> = None;
    let mut next: Option<Cmd> = None;
    // Access points that did not give a connection (see `Connect`).
    let mut refused: Vec<[u8; 6]> = Vec::new();
    // The access point that last gave an address: its network's name, its address and its
    // channel (see `Connect`).
    let mut good: Option<(String, [u8; 6], u8)> = None;
    'cmds: loop {
        let cmd = match next.take() {
            Some(c) => c,
            None => match connected {
                None => CMD.receive().await,
                Some(epoch) => {
                    match select3(
                        CMD.receive(),
                        controller.wait_for_disconnect(),
                        Timer::after(Duration::from_secs(5)),
                    )
                    .await
                    {
                        Either3::First(c) => c,
                        Either3::Second(r) => {
                            connected = None;
                            let e = match r {
                                Some(reason) => {
                                    log::info!("wifi: disconnected, reason {reason:?}");
                                    R::link_error(reason, false)
                                }
                                None => LinkError::Lost,
                            };
                            set_link(LinkStatus::Down);
                            EVT.send((epoch, WifiEvent::Disconnected(e))).await;
                            continue;
                        }
                        Either3::Third(()) => {
                            // keep the signal strength fresh for the status bar
                            if let Some(rssi) = controller.rssi().await {
                                LINK.lock(|l| {
                                    if let LinkStatus::Up(i) = &mut *l.borrow_mut() {
                                        i.rssi = rssi.clamp(-127, 0) as i8;
                                    }
                                });
                            }
                            continue;
                        }
                    }
                }
            },
        };
        match cmd {
            Cmd::Scan => {
                let t0 = Instant::now();
                let r = controller.scan().await;
                let ev = match r {
                    Ok(aps) => {
                        log::info!(
                            "wifi: scan found {} AP(s) in {} ms",
                            aps.len(),
                            t0.elapsed().as_millis()
                        );
                        remember(&mut seen, &aps);
                        let mut out = Vec::with_capacity(aps.len());
                        for ap in aps {
                            out.push(ScanEntry {
                                ssid: ap.ssid,
                                rssi: ap.rssi,
                                auth: R::auth(ap.auth),
                                channel: ap.channel,
                                bssid: ap.bssid,
                            });
                        }
                        Ok(out)
                    }
                    Err(()) => {
                        log::warn!("wifi: scan failed");
                        Err(WifiError::Driver(-1))
                    }
                };
                EVT.send((0, WifiEvent::ScanDone(ev))).await;
            }
            Cmd::Disconnect => {
                if connected.take().is_some() || controller.is_connected() {
                    controller.disconnect().await;
                }
                set_link(LinkStatus::Down);
            }
            #[cfg(feature = "bringup")]
            Cmd::Kick => {
                log::info!("wifi: kick: leaving the access point (bring-up)");
                controller.disconnect().await;
            }
            Cmd::PowerSave(on) => match controller.set_power_saving(on).await {
                Ok(()) => log::info!("wifi: power saving {}", if on { "on" } else { "off" }),
                Err(()) => log::warn!("wifi: power saving not switched"),
            },
            Cmd::Connect(epoch, creds) => {
                if connected.take().is_some() || controller.is_connected() {
                    controller.disconnect().await;
                }
                let secured = !creds.password.is_empty();
                // The strongest access point of the network is joined: all channels are
                // scanned (the default, a fast scan, joins the first one found: on the bench
                // that was one at -70 dBm on channel 7 or 9 instead of the one at -41 dBm on
                // channel 11, and the link was lost to a beacon time-out).
                // The strongest one is not always one that works: on the same bench the two
                // nearest access points of the guest network associate and then give no
                // address, and the far one does. So an access point that did not give a
                // connection is left out from then on (until the next restart), the next
                // strongest that the last scan saw is asked for by its address, and when none
                // is left the driver takes the first one it finds, as it did before; after
                // that all get another chance.
                // The access point that last gave an address comes first (also when the last
                // scan did not see it), on its channel (no scan of all of them first: 1.7 s):
                // after a lost link the station is back as soon as the radio has associated
                // again and the address is there — not after a round of the stronger ones
                // that give no address (49–118 s on the bench).
                let known = good
                    .as_ref()
                    .filter(|(s, b, _)| *s == creds.ssid && !refused.contains(b))
                    .map(|(_, b, ch)| (*b, *ch));
                let pick = |seen: &Seen<R::Auth>, refused: &[[u8; 6]]| {
                    known.map(|(b, _)| b).or_else(|| {
                        seen.iter()
                            .filter(|(s, _, b, _)| *s == creds.ssid && !refused.contains(b))
                            .max_by_key(|(.., rssi)| *rssi)
                            .map(|(_, _, b, _)| *b)
                    })
                };
                let mut target_ap = pick(&seen, &refused);
                if target_ap.is_none() && seen.iter().any(|(s, ..)| *s == creds.ssid) {
                    // every access point the last scan saw was refused: one that it missed
                    // may be there (a weak one is not in every scan) — look once more
                    if let Ok(aps) = controller.scan().await {
                        remember(&mut seen, &aps);
                        target_ap = pick(&seen, &refused);
                    }
                }
                let mut target = Target {
                    ssid: creds.ssid.as_str(),
                    password: &creds.password,
                    // (the security the last scan saw: the key handshake to use)
                    auth: if secured {
                        seen.iter()
                            .find(|(s, ..)| *s == creds.ssid)
                            .and_then(|(_, a, ..)| *a)
                    } else {
                        None
                    },
                    bssid: None,
                    channel: None,
                    scan: Scan::Default,
                };
                match target_ap {
                    Some(bssid) => {
                        target.bssid = Some(bssid);
                        match known {
                            // (its channel only: a scan of all channels first took 1.7 s)
                            Some((_, ch)) => {
                                target.channel = Some(ch);
                                target.scan = Scan::Fast;
                            }
                            None => target.scan = Scan::AllChannels,
                        }
                    }
                    // (none seen, or none left: the first one found, and a new round after it)
                    None => refused.clear(),
                }
                match controller.configure(&target).await {
                    Ok(()) => {}
                    Err(Rejected::Credentials) => {
                        EVT.send((epoch, WifiEvent::ConnectFailed(LinkError::Other(0))))
                            .await;
                        continue;
                    }
                    Err(Rejected::Driver) => {
                        set_link(LinkStatus::Down);
                        EVT.send((epoch, WifiEvent::ConnectFailed(LinkError::Other(0))))
                            .await;
                        continue;
                    }
                }
                let t0 = Instant::now();
                // associate; a new command aborts the attempt (the known access point not
                // found on its channel — a weak one is missed now and then: once more with all
                // channels, before the station's next round)
                let mut fast = known.is_some();
                let assoc = loop {
                    let r = match select(controller.connect(), CMD.receive()).await {
                        Either::First(r) => r,
                        Either::Second(c) => {
                            controller.disconnect().await;
                            next = Some(c);
                            continue 'cmds;
                        }
                    };
                    if let Err(Some(reason)) = r
                        && core::mem::take(&mut fast)
                        && R::not_found(reason)
                    {
                        target.scan = Scan::AllChannels;
                        if controller.configure(&target).await.is_ok() {
                            continue;
                        }
                    }
                    break r;
                };
                let info = match assoc {
                    Ok(info) => info,
                    Err(e) => {
                        let err = match e {
                            Some(reason) => {
                                log::info!(
                                    "wifi: association failed after {} ms, reason {:?}",
                                    t0.elapsed().as_millis(),
                                    reason
                                );
                                R::link_error(reason, secured)
                            }
                            None => {
                                log::warn!("wifi: connect failed");
                                LinkError::Other(0)
                            }
                        };
                        set_link(LinkStatus::Down);
                        refused.extend(target_ap);
                        EVT.send((epoch, WifiEvent::ConnectFailed(err))).await;
                        continue;
                    }
                };
                log::info!(
                    "wifi: associated in {} ms on channel {}",
                    t0.elapsed().as_millis(),
                    info.channel
                );
                // an address; a new command or losing the link ends the wait
                // (an access point that was picked gets less time: an address takes half a
                // second where it comes at all, and the next candidate is waiting)
                let patience = if target_ap.is_some() {
                    DHCP_TIMEOUT_PICKED
                } else {
                    DHCP_TIMEOUT
                };
                let dhcp = select3(
                    with_timeout(patience, netrun::ip::wait_up()),
                    CMD.receive(),
                    controller.wait_for_disconnect(),
                )
                .await;
                match dhcp {
                    Either3::First(Ok(())) => {
                        let ip = netrun::ip::config().map_or([0; 4], |l| l.ip);
                        let rssi = controller.rssi().await.unwrap_or(-127).clamp(-127, 0) as i8;
                        let link = LinkInfo {
                            ssid: creds.ssid.clone(),
                            ip,
                            rssi,
                            channel: info.channel,
                        };
                        log::info!("wifi: address after {} ms", t0.elapsed().as_millis());
                        good = Some((creds.ssid.clone(), info.bssid, info.channel));
                        connected = Some(epoch);
                        if epoch == EPOCH.load(Relaxed) {
                            set_link(LinkStatus::Up(link.clone()));
                        }
                        EVT.send((epoch, WifiEvent::Connected(link))).await;
                    }
                    Either3::First(Err(_)) => {
                        log::warn!(
                            "wifi: no address after {} s{}",
                            patience.as_secs(),
                            if target_ap.is_some() {
                                ": another access point of the network next time"
                            } else {
                                ""
                            }
                        );
                        // (the one joined: also when the driver chose it)
                        refused.push(info.bssid);
                        controller.disconnect().await;
                        set_link(LinkStatus::Down);
                        EVT.send((epoch, WifiEvent::ConnectFailed(LinkError::NoAddress)))
                            .await;
                    }
                    Either3::Second(c) => {
                        controller.disconnect().await;
                        next = Some(c);
                    }
                    Either3::Third(r) => {
                        let e = r
                            .map(|reason| R::link_error(reason, secured))
                            .unwrap_or(LinkError::Lost);
                        set_link(LinkStatus::Down);
                        EVT.send((epoch, WifiEvent::ConnectFailed(e))).await;
                    }
                }
            }
        }
    }
}
