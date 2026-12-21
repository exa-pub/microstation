//! The radio of the ESP32-P4: an ESP32-C6 that runs the ESP-Hosted slave, driven through its RPC
//! (`esphost::ctl`). Its values are IDF's: `wifi_auth_mode_t`, `wifi_err_reason_t`. The C6's
//! own WiFi driver picks the key handshake from the access point's beacon, so the security a
//! scan saw is not needed to join.
use alloc::{string::String, vec::Vec};

use esphost::ctl::{self, SlaveEvent};
use esphost::rpc::{self, InitConfig, Request, StaConfig};
use station::platform::{LinkError, WifiAuth};

use super::{Ap, Assoc, Radio, Rejected, Scan, Target};

/// The C6's station.
pub struct Hosted {
    connected: bool,
    /// Every configuration is given twice (`configure`).
    config_twice: bool,
    /// The slave's start (`esphost::starts`) whose WiFi was set up.
    start: u32,
}

impl Hosted {
    /// The slave's WiFi brought up as a station: its driver started, its MAC address handed to
    /// the network (`esphost::set_mac`). `None` if the slave refused (the log says why).
    pub async fn start() -> Option<Self> {
        if !esphost::started().await {
            return None;
        }
        let mut h = Hosted {
            connected: false,
            config_twice: false,
            start: 0,
        };
        h.set_up().await.then_some(h)
    }

    /// The slave's WiFi as a station, set up for its current start.
    async fn set_up(&mut self) -> bool {
        self.start = esphost::starts();
        self.connected = false;
        let step = async |what: &str, req: Request<'_>| match ctl::call(&req).await {
            Ok(r) => Some(r),
            Err(e) => {
                log::error!("wifi: the co-processor refused {what}: {e:?}");
                None
            }
        };
        let version = match step("its version", Request::FwVersion).await {
            Some(v) => v.msg().fw_version().unwrap_or_default(),
            None => (0, 0, 0),
        };
        log::info!(
            "wifi: co-processor firmware {}.{}.{}",
            version.0,
            version.1,
            version.2
        );
        let up = async || {
            step("WiFi", Request::WifiInit(&InitConfig::C6)).await?;
            step("station mode", Request::SetMode(rpc::MODE_STA)).await?;
            step("the start", Request::WifiStart).await?;
            step("its address", Request::GetMac).await?.msg().mac().ok()
        };
        let Some(mac) = up().await else {
            return false;
        };
        esphost::set_mac(mac);
        // the default is the driver's; handshakes time out at low levels on real access points
        // (as on the other chips: 20 dBm)
        step("its power", Request::SetMaxTxPower(80)).await;
        log::info!(
            "wifi: co-processor up, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5]
        );
        self.config_twice = version.0 == 2 && version.1 < 7;
        true
    }

    /// The slave restarted since its WiFi was set up (`esphost` re-acquired it): set it up
    /// again before the next request. `false` if it refused.
    async fn up(&mut self) -> bool {
        if esphost::starts() == self.start {
            return true;
        }
        log::warn!("wifi: the co-processor restarted: setting it up again");
        self.set_up().await
    }

    /// Events that came before this moment belong to an earlier association.
    fn forget_events() {
        while ctl::try_next_event().is_some() {}
    }
}

/// `wifi_err_reason_t`
mod reason {
    pub const AUTH_EXPIRE: u16 = 2;
    pub const AUTH_LEAVE: u16 = 3;
    pub const DISASSOC_DUE_TO_INACTIVITY: u16 = 4;
    pub const ASSOC_LEAVE: u16 = 8;
    pub const MIC_FAILURE: u16 = 14;
    pub const FOUR_WAY_HANDSHAKE_TIMEOUT: u16 = 15;
    pub const AUTH_8021X_FAILED: u16 = 23;
    pub const TIMEOUT: u16 = 39;
    pub const BEACON_TIMEOUT: u16 = 200;
    pub const NO_AP_FOUND: u16 = 201;
    pub const AUTH_FAIL: u16 = 202;
    pub const ASSOC_FAIL: u16 = 203;
    pub const HANDSHAKE_TIMEOUT: u16 = 204;
    pub const CONNECTION_FAIL: u16 = 205;
    pub const ASSOC_COMEBACK_TIME_TOO_LONG: u16 = 208;
    pub const NO_AP_FOUND_W_COMPATIBLE_SECURITY: u16 = 210;
    pub const NO_AP_FOUND_IN_AUTHMODE_THRESHOLD: u16 = 211;
    pub const NO_AP_FOUND_IN_RSSI_THRESHOLD: u16 = 212;
}

impl Radio for Hosted {
    /// `wifi_auth_mode_t`
    type Auth = u8;
    /// `wifi_err_reason_t`
    type Reason = u16;

    async fn scan(&mut self) -> Result<Vec<Ap<u8>>, ()> {
        if !self.up().await {
            return Err(());
        }
        let fail = |e| log::warn!("wifi: scan: {e:?}");
        ctl::call(&Request::ScanStart { block: true })
            .await
            .map_err(fail)?;
        let n = ctl::call(&Request::ScanApNum).await.map_err(fail)?;
        let n = n.msg().number().unwrap_or(0).clamp(0, 32) as u16;
        let r = ctl::call(&Request::ScanApRecords(n)).await.map_err(fail)?;
        let mut aps = Vec::with_capacity(usize::from(n));
        for ap in r.msg().ap_records() {
            let Ok(ap) = ap else {
                log::warn!("wifi: scan: a malformed record");
                break;
            };
            aps.push(Ap {
                ssid: String::from_utf8_lossy(ap.ssid).into_owned(),
                auth: Some(ap.authmode),
                bssid: ap.bssid,
                rssi: ap.rssi,
                channel: ap.channel,
            });
        }
        Ok(aps)
    }

    async fn configure(&mut self, t: &Target<'_, u8>) -> Result<(), Rejected> {
        if t.ssid.len() > 32 || t.password.len() > 64 {
            return Err(Rejected::Credentials);
        }
        if !self.up().await {
            return Err(Rejected::Driver);
        }
        let cfg = StaConfig {
            ssid: t.ssid.as_bytes(),
            password: t.password,
            bssid: t.bssid,
            channel: t.channel.unwrap_or(0),
            all_channels: t.scan == Scan::AllChannels,
        };
        // A slave before 2.7 that has no network stored takes the first configuration as
        // "provisioned" and also as still to be applied: it drops the association that follows
        // to apply it again, and does not come back (2.3.2). Given a second time, the
        // configuration is applied at once.
        if self.config_twice {
            let _ = ctl::call(&Request::SetConfig(&cfg)).await;
        }
        ctl::call(&Request::SetConfig(&cfg))
            .await
            .map(|_| ())
            .map_err(|e| {
                log::warn!("wifi: configuration rejected: {e:?}");
                Rejected::Driver
            })
    }

    async fn connect(&mut self) -> Result<Assoc, Option<u16>> {
        Self::forget_events();
        if let Err(e) = ctl::call(&Request::Connect).await {
            log::warn!("wifi: connect: {e:?}");
            return Err(None);
        }
        loop {
            match ctl::next_event().await {
                SlaveEvent::Connected { bssid, channel } => {
                    self.connected = true;
                    return Ok(Assoc { bssid, channel });
                }
                SlaveEvent::Disconnected { reason } => return Err(Some(reason)),
                SlaveEvent::Restarted => return Err(None),
                SlaveEvent::ScanDone => {}
            }
        }
    }

    async fn wait_for_disconnect(&mut self) -> Option<u16> {
        loop {
            match ctl::next_event().await {
                SlaveEvent::Disconnected { reason } => {
                    self.connected = false;
                    return Some(reason);
                }
                SlaveEvent::Restarted => {
                    self.connected = false;
                    return None;
                }
                SlaveEvent::Connected { .. } | SlaveEvent::ScanDone => {}
            }
        }
    }

    async fn disconnect(&mut self) {
        let was = core::mem::take(&mut self.connected);
        if ctl::call(&Request::Disconnect).await.is_ok() && was {
            // (the slave reports the end of the association it left)
            let _ = embassy_time::with_timeout(ctl::ANSWER, async {
                while !matches!(ctl::next_event().await, SlaveEvent::Disconnected { .. }) {}
            })
            .await;
        }
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn rssi(&mut self) -> Option<i32> {
        ctl::call(&Request::StaRssi).await.ok()?.msg().number().ok()
    }

    async fn set_power_saving(&mut self, on: bool) -> Result<(), ()> {
        if !self.up().await {
            return Err(());
        }
        let ps = if on { rpc::PS_MIN_MODEM } else { rpc::PS_NONE };
        ctl::call(&Request::SetPs(ps))
            .await
            .map(|_| ())
            .map_err(|e| log::warn!("wifi: {e:?}"))
    }

    fn link_error(r: u16, secured: bool) -> LinkError {
        use reason::*;
        match r {
            // what a wrong pre-shared key looks like: the 4-way handshake never completes
            FOUR_WAY_HANDSHAKE_TIMEOUT
            | HANDSHAKE_TIMEOUT
            | MIC_FAILURE
            | AUTH_FAIL
            | AUTH_8021X_FAILED
                if secured =>
            {
                LinkError::AuthFailed
            }
            // (not a verdict on the password: see the other chips' radio)
            AUTH_EXPIRE => LinkError::Timeout,
            NO_AP_FOUND
            | NO_AP_FOUND_W_COMPATIBLE_SECURITY
            | NO_AP_FOUND_IN_AUTHMODE_THRESHOLD
            | NO_AP_FOUND_IN_RSSI_THRESHOLD => LinkError::NotFound,
            BEACON_TIMEOUT | DISASSOC_DUE_TO_INACTIVITY => LinkError::Lost,
            ASSOC_FAIL | CONNECTION_FAIL | TIMEOUT | ASSOC_COMEBACK_TIME_TOO_LONG => {
                LinkError::Timeout
            }
            ASSOC_LEAVE | AUTH_LEAVE => LinkError::Lost,
            _ => LinkError::Other(0),
        }
    }

    fn not_found(r: u16) -> bool {
        r == reason::NO_AP_FOUND
    }

    fn auth(a: Option<u8>) -> WifiAuth {
        match a {
            // open, OWE
            None | Some(0) | Some(9) => WifiAuth::Open,
            Some(1) => WifiAuth::Wep,
            // WPA2 / WPA3 enterprise, WPA3 192-bit
            Some(5) | Some(10) | Some(14) | Some(15) => WifiAuth::Enterprise,
            Some(_) => WifiAuth::Psk,
        }
    }
}

/// A co-processor that did not come up: the WiFi driver still answers the station (every scan
/// and join fails), the link stays down.
pub struct Absent;

impl Radio for Absent {
    type Auth = u8;
    type Reason = u16;

    async fn scan(&mut self) -> Result<Vec<Ap<u8>>, ()> {
        Err(())
    }
    async fn configure(&mut self, _t: &Target<'_, u8>) -> Result<(), Rejected> {
        Err(Rejected::Driver)
    }
    async fn connect(&mut self) -> Result<Assoc, Option<u16>> {
        Err(None)
    }
    async fn wait_for_disconnect(&mut self) -> Option<u16> {
        core::future::pending().await
    }
    async fn disconnect(&mut self) {}
    fn is_connected(&self) -> bool {
        false
    }
    async fn rssi(&mut self) -> Option<i32> {
        None
    }
    async fn set_power_saving(&mut self, _on: bool) -> Result<(), ()> {
        Err(())
    }
    fn link_error(_r: u16, _secured: bool) -> LinkError {
        LinkError::Other(0)
    }
    fn not_found(_r: u16) -> bool {
        false
    }
    fn auth(a: Option<u8>) -> WifiAuth {
        Hosted::auth(a)
    }
}
