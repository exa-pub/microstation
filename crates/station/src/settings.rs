//! Persistent settings on a [`KvStore`]: volume, brightness, permission mode and the saved
//! WiFi networks.
//!
//! Keys: `cfg` (fixed-size record) and `wifi` (the network list). Both start with a version
//! byte; an unknown version or a damaged value reads as "absent" (defaults), never as an error
//! that would keep the station from starting.

use alloc::string::String;
use alloc::vec::Vec;

use crate::platform::{KvError, KvStore};

const KEY_CFG: &str = "cfg";
const KEY_WIFI: &str = "wifi";
const VERSION: u8 = 1;

/// Most networks remembered; the least recently used one is dropped.
pub const MAX_SAVED_NETWORKS: usize = 8;

/// A remembered network.
#[derive(Clone, PartialEq, Eq)]
pub struct SavedNetwork {
    /// SSID.
    pub ssid: String,
    /// Password bytes (empty = open network).
    pub password: Vec<u8>,
}

impl core::fmt::Debug for SavedNetwork {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SavedNetwork({:?})", self.ssid)
    }
}

/// How remote requests are authorised (stored for the remote-control stage).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Permission {
    /// Ask on screen.
    #[default]
    Ask,
    /// Allow everything.
    Always,
    /// Refuse everything.
    Never,
}

/// Everything the station remembers across reboots (in this slice).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Speaker volume 0..=100.
    pub volume: u8,
    /// Backlight 0..=100.
    pub brightness: u8,
    /// Permission mode.
    pub permission: Permission,
    /// Local time = UTC + this many minutes (default 0; set from the account later).
    pub utc_offset_min: i16,
    /// "Hey Grok".
    pub wake: crate::wake::WakeSettings,
    /// "Firmware updates": `fwupdate::Mode` as a number (0 = Automatic, 1 = Ask, 2 = Off).
    pub update_mode: u8,
    /// "Release candidates" (off by default).
    pub update_candidates: bool,
    /// Saved networks, most recently used first.
    pub networks: Vec<SavedNetwork>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 60,
            brightness: 80,
            permission: Permission::Ask,
            utc_offset_min: 0,
            wake: crate::wake::WakeSettings::default(),
            update_mode: 0,
            update_candidates: false,
            networks: Vec::new(),
        }
    }
}

impl Settings {
    /// Read the settings; anything missing or unreadable falls back to the default.
    pub async fn load<K: KvStore>(kv: &mut K) -> Self {
        let mut s = Settings::default();
        let mut buf = alloc::vec![0u8; 1024];
        match kv.get(KEY_CFG, &mut buf).await {
            Ok(Some(n)) => s.decode_cfg(&buf[..n]),
            Ok(None) => {}
            Err(e) => log::warn!("settings: cfg unreadable: {e}"),
        }
        match kv.get(KEY_WIFI, &mut buf).await {
            Ok(Some(n)) => match decode_networks(&buf[..n]) {
                Some(nets) => s.networks = nets,
                None => log::warn!("settings: saved networks damaged, ignored"),
            },
            Ok(None) => {}
            Err(e) => log::warn!("settings: networks unreadable: {e}"),
        }
        buf.fill(0);
        s
    }

    fn decode_cfg(&mut self, b: &[u8]) {
        if b.len() >= 4 && b[0] == VERSION {
            self.volume = b[1].min(100);
            self.brightness = b[2].min(100);
            self.permission = match b[3] {
                1 => Permission::Always,
                2 => Permission::Never,
                _ => Permission::Ask,
            };
            // later records carry the time-zone offset
            if b.len() >= 6 {
                self.utc_offset_min = i16::from_le_bytes([b[4], b[5]]).clamp(-14 * 60, 14 * 60);
            }
            // ... and the wake word: bit 7 = "the user has chosen", bit 0 = on, bits 1-2 =
            // sensitivity, bit 3 = what it does (0 = call, 1 = message; older records: call).
            // A record without the choice keeps the firmware's default.
            if b.len() >= 7 && b[6] & 0x80 != 0 {
                self.wake = crate::wake::WakeSettings {
                    enabled: b[6] & 1 != 0,
                    sensitivity: (b[6] >> 1 & 3).min(2),
                    message: b[6] & 8 != 0,
                };
            }
            // ... and the firmware-update choice (a record without it: Automatic)
            if b.len() >= 8 {
                self.update_mode = fwupdate::Mode::from_u8(b[7]).to_u8();
            }
            // ... and "Release candidates" (bit 0; a record without it: off)
            if b.len() >= 9 {
                self.update_candidates = b[8] & 1 != 0;
            }
        }
    }

    /// Write volume, brightness and permission mode.
    pub async fn save_cfg<K: KvStore>(&self, kv: &mut K) -> Result<(), KvError> {
        let p = match self.permission {
            Permission::Ask => 0,
            Permission::Always => 1,
            Permission::Never => 2,
        };
        let tz = self.utc_offset_min.to_le_bytes();
        kv.set(
            KEY_CFG,
            &[
                VERSION,
                self.volume,
                self.brightness,
                p,
                tz[0],
                tz[1],
                0x80 | self.wake.enabled as u8
                    | self.wake.sensitivity.min(2) << 1
                    | (self.wake.message as u8) << 3,
                self.update_mode,
                self.update_candidates as u8,
            ],
        )
        .await
    }

    /// Write the saved networks.
    pub async fn save_networks<K: KvStore>(&self, kv: &mut K) -> Result<(), KvError> {
        let mut out = encode_networks(&self.networks);
        let r = kv.set(KEY_WIFI, &out).await;
        out.fill(0);
        r
    }

    /// The saved network with this SSID.
    pub fn network(&self, ssid: &str) -> Option<&SavedNetwork> {
        self.networks.iter().find(|n| n.ssid == ssid)
    }

    /// Remember a network that just connected: it becomes the most recently used one. Returns
    /// true if the stored list changed.
    pub fn remember(&mut self, ssid: &str, password: &[u8]) -> bool {
        if let Some(first) = self.networks.first() {
            if first.ssid == ssid && first.password == password {
                return false;
            }
        }
        self.networks.retain(|n| n.ssid != ssid);
        self.networks.insert(
            0,
            SavedNetwork {
                ssid: ssid.into(),
                password: password.to_vec(),
            },
        );
        self.networks.truncate(MAX_SAVED_NETWORKS);
        true
    }

    /// Forget a network. Returns true if it was saved.
    pub fn forget(&mut self, ssid: &str) -> bool {
        let n = self.networks.len();
        self.networks.retain(|x| x.ssid != ssid);
        self.networks.len() != n
    }
}

fn encode_networks(nets: &[SavedNetwork]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + nets.len() * 48);
    out.push(VERSION);
    out.push(nets.len() as u8);
    for n in nets {
        out.push(n.ssid.len() as u8);
        out.extend_from_slice(n.ssid.as_bytes());
        out.push(n.password.len() as u8);
        out.extend_from_slice(&n.password);
    }
    out
}

fn decode_networks(b: &[u8]) -> Option<Vec<SavedNetwork>> {
    if b.len() < 2 || b[0] != VERSION {
        return None;
    }
    let mut nets = Vec::new();
    let mut i = 2;
    for _ in 0..b[1] {
        let sl = *b.get(i)? as usize;
        let ssid = core::str::from_utf8(b.get(i + 1..i + 1 + sl)?).ok()?;
        i += 1 + sl;
        let pl = *b.get(i)? as usize;
        let password = b.get(i + 1..i + 1 + pl)?;
        i += 1 + pl;
        if nets.len() < MAX_SAVED_NETWORKS {
            nets.push(SavedNetwork {
                ssid: ssid.into(),
                password: password.to_vec(),
            });
        }
    }
    Some(nets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks_round_trip_and_reject_garbage() {
        let mut s = Settings::default();
        assert!(s.remember("home", b"secret-1"));
        assert!(s.remember("Кафе", b""));
        assert!(!s.remember("Кафе", b""));
        assert!(s.remember("home", b"secret-2"));
        assert_eq!(s.networks[0].ssid, "home");
        assert_eq!(s.networks[0].password, b"secret-2");
        assert_eq!(s.networks.len(), 2);
        let enc = encode_networks(&s.networks);
        assert_eq!(decode_networks(&enc).unwrap(), s.networks);
        assert!(decode_networks(&enc[..enc.len() - 3]).is_none());
        assert!(decode_networks(&[9, 1, 2]).is_none());
        assert!(s.forget("home"));
        assert!(!s.forget("home"));
    }

    #[test]
    fn records_without_the_update_choice_read_as_automatic() {
        let mut s = Settings {
            update_mode: 2,
            ..Settings::default()
        };
        // as written before the choice existed: version, volume, brightness, permission,
        // time zone, wake word
        s.decode_cfg(&[VERSION, 40, 50, 1, 60, 0, 0x81]);
        assert_eq!((s.volume, s.brightness, s.update_mode), (40, 50, 2));
        let mut s = Settings::default();
        s.decode_cfg(&[VERSION, 40, 50, 1, 60, 0, 0x81]);
        assert_eq!(s.update_mode, fwupdate::Mode::Automatic.to_u8());
        // Ask and Off are kept; a number from a later firmware is Automatic
        for (stored, read) in [(1, 1), (2, 2), (7, 0)] {
            s.decode_cfg(&[VERSION, 40, 50, 1, 60, 0, 0x81, stored]);
            assert_eq!(s.update_mode, read);
        }
        // "Release candidates": off unless stored on
        assert!(!s.update_candidates);
        s.decode_cfg(&[VERSION, 40, 50, 1, 60, 0, 0x81, 1, 1]);
        assert!(s.update_candidates && s.update_mode == 1);
        s.decode_cfg(&[VERSION, 40, 50, 1, 60, 0, 0x81, 1, 0]);
        assert!(!s.update_candidates);
    }

    #[test]
    fn the_list_is_bounded_and_mru_ordered() {
        let mut s = Settings::default();
        for i in 0..12 {
            s.remember(&alloc::format!("net{i}"), b"password");
        }
        assert_eq!(s.networks.len(), MAX_SAVED_NETWORKS);
        assert_eq!(s.networks[0].ssid, "net11");
        assert!(s.network("net0").is_none());
    }
}
