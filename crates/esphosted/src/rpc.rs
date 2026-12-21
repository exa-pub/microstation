//! The RPC messages of a WiFi station (`esp_hosted_rpc.proto`), written by hand.
//!
//! Every message is an `Rpc`: `msg_type` (1), `msg_id` (2), `uid` (3) and one payload whose
//! field number is the message id. Requests are 0x100 + n, their responses 0x200 + n, events
//! 0x300 + n; the ids and the fields used here are the same from 1.4 to 3.0 (the 3.0 slave
//! keeps this "variant-specific" RPC unless the host asks for another, see `init`).
//!
//! Values are IDF's: `wifi_mode_t`, `wifi_auth_mode_t`, `wifi_err_reason_t`, `wifi_ps_type_t`.
use alloc::vec::Vec;

use crate::pb::{Malformed, Reader, Value, Writer};

/// `RpcType`
pub const REQUEST: u32 = 1;
pub const RESPONSE: u32 = 2;
pub const EVENT: u32 = 3;

/// Request ids (a response's id is the request's + 0x100).
pub mod id {
    pub const GET_MAC: u32 = 257;
    pub const SET_MODE: u32 = 260;
    pub const SET_PS: u32 = 270;
    pub const SET_MAX_TX_POWER: u32 = 275;
    pub const WIFI_INIT: u32 = 278;
    pub const WIFI_START: u32 = 280;
    pub const WIFI_STOP: u32 = 281;
    pub const CONNECT: u32 = 282;
    pub const DISCONNECT: u32 = 283;
    pub const SET_CONFIG: u32 = 284;
    pub const SCAN_START: u32 = 286;
    pub const SCAN_AP_NUM: u32 = 288;
    pub const SCAN_AP_RECORDS: u32 = 289;
    pub const STA_AP_INFO: u32 = 294;
    pub const STA_RSSI: u32 = 341;
    pub const FW_VERSION: u32 = 350;

    /// The response to a request.
    pub const fn response(req: u32) -> u32 {
        req + 0x100
    }

    pub const EVENT_INIT: u32 = 769;
    pub const EVENT_HEARTBEAT: u32 = 770;
    pub const EVENT_NO_ARGS: u32 = 773;
    pub const EVENT_SCAN_DONE: u32 = 774;
    pub const EVENT_STA_CONNECTED: u32 = 775;
    pub const EVENT_STA_DISCONNECTED: u32 = 776;
}

/// `wifi_mode_t`: the station only.
pub const MODE_STA: u8 = 1;
/// `wifi_ps_type_t`
pub const PS_NONE: u8 = 0;
pub const PS_MIN_MODEM: u8 = 1;
/// `wifi_event_t` ids in [`Event::NoArgs`]
pub const WIFI_EVENT_STA_START: i32 = 2;
pub const WIFI_EVENT_STA_STOP: i32 = 3;

/// `wifi_init_config_t` as an ESP32-C6 slave of IDF 5.5 starts with
/// (`WIFI_INIT_CONFIG_DEFAULT`); the slave takes the host's values.
#[derive(Clone, Copy, Debug)]
pub struct InitConfig {
    pub static_rx_buf_num: i32,
    pub dynamic_rx_buf_num: i32,
    pub tx_buf_type: i32,
    pub dynamic_tx_buf_num: i32,
    pub ampdu_rx: bool,
    pub ampdu_tx: bool,
    pub rx_ba_win: i32,
    pub beacon_max_len: i32,
    pub mgmt_sbuf_num: i32,
    pub feature_caps: u64,
    pub sta_disconnected_pm: bool,
    pub espnow_max_encrypt_num: i32,
    pub rx_mgmt_buf_num: i32,
    pub tx_hetb_queue_num: i32,
}

impl InitConfig {
    pub const C6: InitConfig = InitConfig {
        static_rx_buf_num: 10,
        dynamic_rx_buf_num: 32,
        tx_buf_type: 1,
        dynamic_tx_buf_num: 32,
        ampdu_rx: true,
        ampdu_tx: true,
        rx_ba_win: 6,
        beacon_max_len: 752,
        mgmt_sbuf_num: 32,
        // (the C6 default of IDF 5.5: WPA3-SAE, FTM, GCMP, GMAC, 802.11r)
        feature_caps: 0x79,
        sta_disconnected_pm: true,
        espnow_max_encrypt_num: 7,
        rx_mgmt_buf_num: 5,
        tx_hetb_queue_num: 3,
    };
}

/// `WIFI_INIT_CONFIG_MAGIC`
const INIT_MAGIC: i32 = 0x1F2F_3F4F;

/// A station's configuration (`wifi_sta_config_t`).
#[derive(Clone, Copy, Debug, Default)]
pub struct StaConfig<'a> {
    pub ssid: &'a [u8],
    pub password: &'a [u8],
    /// Only this access point.
    pub bssid: Option<[u8; 6]>,
    /// Its channel (0: any).
    pub channel: u8,
    /// All channels are scanned and the strongest access point taken (`WIFI_ALL_CHANNEL_SCAN`),
    /// else the first one found (`WIFI_FAST_SCAN`).
    pub all_channels: bool,
}

/// A request.
#[derive(Clone, Copy, Debug)]
pub enum Request<'a> {
    /// The station's MAC address.
    GetMac,
    SetMode(u8),
    WifiInit(&'a InitConfig),
    WifiStart,
    WifiStop,
    SetConfig(&'a StaConfig<'a>),
    Connect,
    Disconnect,
    /// A scan of all channels with the driver's defaults; `block`: the response comes when it
    /// is done.
    ScanStart {
        block: bool,
    },
    ScanApNum,
    ScanApRecords(u16),
    SetPs(u8),
    /// In units of 0.25 dBm.
    SetMaxTxPower(i8),
    FwVersion,
    StaApInfo,
    StaRssi,
}

impl Request<'_> {
    pub fn id(&self) -> u32 {
        match self {
            Request::GetMac => id::GET_MAC,
            Request::SetMode(_) => id::SET_MODE,
            Request::WifiInit(_) => id::WIFI_INIT,
            Request::WifiStart => id::WIFI_START,
            Request::WifiStop => id::WIFI_STOP,
            Request::SetConfig(_) => id::SET_CONFIG,
            Request::Connect => id::CONNECT,
            Request::Disconnect => id::DISCONNECT,
            Request::ScanStart { .. } => id::SCAN_START,
            Request::ScanApNum => id::SCAN_AP_NUM,
            Request::ScanApRecords(_) => id::SCAN_AP_RECORDS,
            Request::SetPs(_) => id::SET_PS,
            Request::SetMaxTxPower(_) => id::SET_MAX_TX_POWER,
            Request::FwVersion => id::FW_VERSION,
            Request::StaApInfo => id::STA_AP_INFO,
            Request::StaRssi => id::STA_RSSI,
        }
    }

    /// Appends the `Rpc` message to `out`.
    pub fn encode(&self, uid: u32, out: &mut Vec<u8>) {
        let mut w = Writer(out);
        w.uint(1, u64::from(REQUEST));
        w.uint(2, u64::from(self.id()));
        w.uint(3, u64::from(uid));
        w.msg(self.id(), |w| match *self {
            Request::SetMode(m) => w.uint(1, u64::from(m)),
            Request::WifiInit(c) => w.msg(1, |w| {
                w.int(1, c.static_rx_buf_num);
                w.int(2, c.dynamic_rx_buf_num);
                w.int(3, c.tx_buf_type);
                w.int(5, c.dynamic_tx_buf_num);
                w.uint(8, u64::from(c.ampdu_rx));
                w.uint(9, u64::from(c.ampdu_tx));
                w.uint(11, 1); // nvs_enable
                w.int(13, c.rx_ba_win);
                w.int(15, c.beacon_max_len);
                w.int(16, c.mgmt_sbuf_num);
                w.uint(17, c.feature_caps);
                w.uint(18, u64::from(c.sta_disconnected_pm));
                w.int(19, c.espnow_max_encrypt_num);
                w.int(20, INIT_MAGIC);
                w.int(22, c.rx_mgmt_buf_num);
                w.int(23, c.tx_hetb_queue_num);
            }),
            Request::SetConfig(c) => {
                w.uint(1, 0); // WIFI_IF_STA
                w.msg(2, |w| {
                    w.msg(2, |w| {
                        w.bytes(1, c.ssid);
                        w.bytes(2, c.password);
                        w.uint(3, u64::from(c.all_channels));
                        if let Some(b) = c.bssid {
                            w.uint(4, 1);
                            w.bytes(5, &b);
                        }
                        w.uint(6, u64::from(c.channel));
                        // (both always there: the 1.4 slave reads them without looking; the
                        // threshold: any signal, any security)
                        w.msg(9, |_| {});
                        // (pmf: capable, not required)
                        w.msg(10, |w| w.uint(1, 1));
                    })
                })
            }
            Request::ScanStart { block } => w.uint(2, u64::from(block)),
            Request::ScanApRecords(n) => w.uint(1, u64::from(n)),
            Request::SetPs(t) => w.uint(1, u64::from(t)),
            Request::SetMaxTxPower(p) => w.int(1, i32::from(p)),
            Request::GetMac
            | Request::WifiStart
            | Request::WifiStop
            | Request::Connect
            | Request::Disconnect
            | Request::ScanApNum
            | Request::FwVersion
            | Request::StaApInfo
            | Request::StaRssi => {}
        });
    }
}

/// A received `Rpc`: its kind, id, uid and payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Msg<'a> {
    pub kind: u32,
    pub id: u32,
    pub uid: u32,
    pub body: &'a [u8],
}

pub fn decode(data: &[u8]) -> Result<Msg<'_>, Malformed> {
    let mut m = Msg {
        kind: 0,
        id: 0,
        uid: 0,
        body: &[],
    };
    let mut payload = None;
    for f in Reader(data) {
        match f? {
            (1, v) => m.kind = v.uint() as u32,
            (2, v) => m.id = v.uint() as u32,
            (3, v) => m.uid = v.uint() as u32,
            (n, Value::Bytes(b)) => payload = Some((n, b)),
            _ => {}
        }
    }
    if let Some((n, b)) = payload
        && n == m.id
    {
        m.body = b;
    }
    Ok(m)
}

fn field(body: &[u8], n: u32) -> Result<Option<Value<'_>>, Malformed> {
    let mut found = None;
    for f in Reader(body) {
        let (k, v) = f?;
        if k == n {
            found = Some(v);
        }
    }
    Ok(found)
}

fn mac6(b: &[u8]) -> [u8; 6] {
    let mut m = [0; 6];
    let n = b.len().min(6);
    m[..n].copy_from_slice(&b[..n]);
    m
}

impl Msg<'_> {
    /// A response's `esp_err_t` (0: done).
    pub fn status(&self) -> Result<i32, Malformed> {
        let n = if self.id == id::response(id::GET_MAC) {
            2
        } else {
            1
        };
        Ok(field(self.body, n)?.map_or(0, Value::int))
    }

    /// GetMac's address.
    pub fn mac(&self) -> Result<[u8; 6], Malformed> {
        Ok(mac6(field(self.body, 1)?.map_or(&[][..], Value::bytes)))
    }

    /// FwVersion's (major, minor, patch).
    pub fn fw_version(&self) -> Result<(u32, u32, u32), Malformed> {
        let v = |n| Ok::<_, Malformed>(field(self.body, n)?.map_or(0, |v| v.uint() as u32));
        Ok((v(2)?, v(3)?, v(4)?))
    }

    /// ScanApNum's count; StaRssi's dBm (field 2 of both).
    pub fn number(&self) -> Result<i32, Malformed> {
        Ok(field(self.body, 2)?.map_or(0, Value::int))
    }

    /// ScanApRecords' access points.
    pub fn ap_records(&self) -> impl Iterator<Item = Result<ApRecord<'_>, Malformed>> {
        Reader(self.body).filter_map(|f| match f {
            Ok((3, Value::Bytes(b))) => Some(ApRecord::decode(b)),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
    }

    /// StaApInfo's access point.
    pub fn ap_info(&self) -> Result<Option<ApRecord<'_>>, Malformed> {
        field(self.body, 2)?
            .map(|v| ApRecord::decode(v.bytes()))
            .transpose()
    }

    /// The event this message carries.
    pub fn event(&self) -> Result<Event<'_>, Malformed> {
        let b = self.body;
        let u = |n| Ok::<_, Malformed>(field(b, n)?.map_or(0, Value::uint));
        Ok(match self.id {
            id::EVENT_INIT => Event::Init,
            id::EVENT_HEARTBEAT => Event::Heartbeat(u(1)? as u32),
            id::EVENT_NO_ARGS => Event::NoArgs(u(2)? as i32),
            id::EVENT_SCAN_DONE => {
                let s = field(b, 2)?.map_or(&[][..], Value::bytes);
                let u = |n| Ok::<_, Malformed>(field(s, n)?.map_or(0, Value::uint));
                Event::ScanDone {
                    status: u(1)? as u32,
                    number: u(2)? as u16,
                }
            }
            id::EVENT_STA_CONNECTED => {
                let s = field(b, 2)?.map_or(&[][..], Value::bytes);
                let ssid = ssid_of(s)?;
                let u = |n| Ok::<_, Malformed>(field(s, n)?.map_or(0, Value::uint));
                Event::StaConnected {
                    ssid,
                    bssid: mac6(field(s, 3)?.map_or(&[][..], Value::bytes)),
                    channel: u(4)? as u8,
                    authmode: u(5)? as u8,
                }
            }
            id::EVENT_STA_DISCONNECTED => {
                let s = field(b, 2)?.map_or(&[][..], Value::bytes);
                let ssid = ssid_of(s)?;
                let u = |n| Ok::<_, Malformed>(field(s, n)?.map_or(0, Value::uint));
                Event::StaDisconnected {
                    ssid,
                    bssid: mac6(field(s, 3)?.map_or(&[][..], Value::bytes)),
                    reason: u(4)? as u16,
                    rssi: u(5)? as i32 as i8,
                }
            }
            other => Event::Other(other),
        })
    }
}

/// An event's `ssid` (field 1) cut to its `ssid_len` (field 2).
fn ssid_of(s: &[u8]) -> Result<&[u8], Malformed> {
    let ssid = field(s, 1)?.map_or(&[][..], Value::bytes);
    let n = field(s, 2)?.map_or(ssid.len(), |v| v.uint() as usize);
    Ok(&ssid[..n.min(ssid.len())])
}

/// What the slave reports on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// The slave (re)started its RPC.
    Init,
    Heartbeat(u32),
    /// A WiFi event without data (`wifi_event_t`: STA_START, STA_STOP, ...).
    NoArgs(i32),
    ScanDone {
        status: u32,
        number: u16,
    },
    StaConnected {
        ssid: &'a [u8],
        bssid: [u8; 6],
        channel: u8,
        authmode: u8,
    },
    StaDisconnected {
        ssid: &'a [u8],
        bssid: [u8; 6],
        /// `wifi_err_reason_t`
        reason: u16,
        rssi: i8,
    },
    Other(u32),
}

/// An access point a scan saw (`wifi_ap_record_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApRecord<'a> {
    pub bssid: [u8; 6],
    pub ssid: &'a [u8],
    pub channel: u8,
    pub rssi: i8,
    /// `wifi_auth_mode_t`
    pub authmode: u8,
}

impl<'a> ApRecord<'a> {
    pub fn decode(b: &'a [u8]) -> Result<Self, Malformed> {
        let mut r = ApRecord {
            bssid: [0; 6],
            ssid: &[],
            channel: 0,
            rssi: 0,
            authmode: 0,
        };
        for f in Reader(b) {
            match f? {
                (1, v) => r.bssid = mac6(v.bytes()),
                (2, v) => {
                    // (a C string in a 33-byte array: up to its first NUL)
                    let s = v.bytes();
                    r.ssid = &s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())];
                }
                (3, v) => r.channel = v.uint() as u8,
                (5, v) => r.rssi = v.int() as i8,
                (6, v) => r.authmode = v.uint() as u8,
                _ => {}
            }
        }
        Ok(r)
    }
}
