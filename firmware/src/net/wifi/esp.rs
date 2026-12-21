//! The radio of the ESP32 and ESP32-S3: esp-radio's `WifiController`.
use alloc::{string::String, vec::Vec};

use esp_radio::wifi::{
    AuthenticationMethod, AuthenticationMethodConfig, Config, ConnectionError, DisconnectReason,
    PowerSaveMode, WifiController,
    scan::ScanConfig,
    sta::{ScanMethod, StationConfig},
};
use station::platform::{LinkError, WifiAuth};

use super::{Ap, Assoc, Radio, Rejected, Scan, Target};

impl Radio for WifiController<'static> {
    type Auth = AuthenticationMethod;
    type Reason = DisconnectReason;

    async fn scan(&mut self) -> Result<Vec<Ap<AuthenticationMethod>>, ()> {
        let aps = self
            .scan_async(&ScanConfig::default().with_max(32))
            .await
            .map_err(|e| log::warn!("wifi: scan: {e:?}"))?;
        Ok(aps
            .into_iter()
            .map(|ap| Ap {
                ssid: String::from(ap.ssid.as_str()),
                auth: ap.auth_method,
                bssid: ap.bssid,
                rssi: ap.signal_strength,
                channel: ap.channel,
            })
            .collect())
    }

    async fn configure(&mut self, t: &Target<'_, AuthenticationMethod>) -> Result<(), Rejected> {
        let auth = if t.password.is_empty() {
            AuthenticationMethodConfig::Open
        } else {
            let pw = t.password.try_into().map_err(|_| Rejected::Credentials)?;
            match t.auth {
                Some(AuthenticationMethod::Wep) => AuthenticationMethodConfig::Wep(pw),
                Some(AuthenticationMethod::Wpa) => AuthenticationMethodConfig::Wpa(pw),
                Some(AuthenticationMethod::WpaWpa2Personal) => {
                    AuthenticationMethodConfig::WpaWpa2Personal(pw)
                }
                _ => AuthenticationMethodConfig::Wpa2Personal(pw),
            }
        };
        let ssid = t.ssid.try_into().map_err(|_| Rejected::Credentials)?;
        let mut cfg = StationConfig::default()
            .with_ssid(ssid)
            .with_authentication(auth);
        if let Some(b) = t.bssid {
            cfg = cfg.with_bssid(b);
        }
        if let Some(ch) = t.channel {
            cfg = cfg.with_channel(ch);
        }
        match t.scan {
            Scan::Default => {}
            Scan::Fast => cfg = cfg.with_scan_method(ScanMethod::Fast),
            Scan::AllChannels => cfg = cfg.with_scan_method(ScanMethod::AllChannels),
        }
        self.set_config(&Config::Station(cfg)).map_err(|e| {
            log::warn!("wifi: configuration rejected: {e:?}");
            Rejected::Driver
        })
    }

    async fn connect(&mut self) -> Result<Assoc, Option<DisconnectReason>> {
        match self.connect_async().await {
            Ok(info) => Ok(Assoc {
                bssid: info.bssid,
                channel: info.channel,
            }),
            Err(ConnectionError::Failed(d)) => Err(Some(d.reason)),
            Err(other) => {
                log::warn!("wifi: connect: {other:?}");
                Err(None)
            }
        }
    }

    async fn wait_for_disconnect(&mut self) -> Option<DisconnectReason> {
        self.wait_for_disconnect_async()
            .await
            .ok()
            .map(|d| d.reason)
    }

    async fn disconnect(&mut self) {
        let _ = self.disconnect_async().await;
    }

    fn is_connected(&self) -> bool {
        WifiController::is_connected(self)
    }

    async fn rssi(&mut self) -> Option<i32> {
        WifiController::rssi(self).ok()
    }

    async fn set_power_saving(&mut self, on: bool) -> Result<(), ()> {
        let mode = if on {
            PowerSaveMode::Minimum
        } else {
            PowerSaveMode::None
        };
        WifiController::set_power_saving(self, mode).map_err(|e| log::warn!("wifi: {e:?}"))
    }

    fn link_error(reason: DisconnectReason, secured: bool) -> LinkError {
        use DisconnectReason as R;
        match reason {
            // what a wrong pre-shared key looks like: the 4-way handshake never completes
            R::FourWayHandshakeTimeout
            | R::HandshakeTimeout
            | R::MicFailure
            | R::AuthenticationFailed
            | R::_802_1xAuthenticationFailed
                if secured =>
            {
                LinkError::AuthFailed
            }
            // Not a verdict on the password: an access point that still holds the association
            // from before a reset answers the first attempt like this (seen on the first board
            // after every reset). The next attempt goes through.
            R::AuthenticationExpired => LinkError::Timeout,
            R::NoAccessPointFound
            | R::NoAccessPointFoundWithCompatibleSecurity
            | R::NoAccessPointFoundInAuthmodeThreshold
            | R::NoAccessPointFoundInRssiThreshold => LinkError::NotFound,
            R::BeaconTimeout | R::DisassociatedDueToInactivity => LinkError::Lost,
            R::AssociationFailed
            | R::ConnectionFailed
            | R::Timeout
            | R::AssociationComebackTimeTooLong => LinkError::Timeout,
            R::AssociationLeave | R::AuthenticationLeave => LinkError::Lost,
            _ => LinkError::Other(0),
        }
    }

    fn not_found(reason: DisconnectReason) -> bool {
        reason == DisconnectReason::NoAccessPointFound
    }

    fn auth(m: Option<AuthenticationMethod>) -> WifiAuth {
        use AuthenticationMethod as A;
        match m {
            None | Some(A::None) | Some(A::Owe) => WifiAuth::Open,
            Some(A::Wep) => WifiAuth::Wep,
            Some(A::Wpa2Enterprise) | Some(A::Wpa3EntSuiteB192Bit) => WifiAuth::Enterprise,
            Some(_) => WifiAuth::Psk,
        }
    }
}
