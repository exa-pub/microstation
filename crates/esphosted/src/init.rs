//! The start-up handshake on the PRIV interface.
//!
//! Once the host opens the data path, the slave sends `ESP_PRIV_EVENT_INIT` (a PRIV frame of
//! type [`PRIV_EVENT`](crate::frame::PRIV_EVENT)): its chip, capabilities, queue sizes, version
//! and SDIO mode as TLVs (`type`, `len`, value). The host answers with an event of the same
//! type that carries its own configuration ([`host_config`]). Tags a version does not know
//! are skipped, so one parser reads 1.4 to 3.0.
//!
//! A 3.0 slave also proposes a 20-byte header and its RPC version (tags 0x20, 0x22); a host
//! that acknowledges neither keeps the 12-byte header and the RPC of 2.x, which is what this
//! host speaks.

/// `event_type` of the start-up event, both ways.
pub const EVENT_INIT: u8 = 0x22;

// slave -> host
const CAPABILITY: u8 = 0x11;
const CHIP_ID: u8 = 0x12;
const RX_Q_SIZE: u8 = 0x14;
const TX_Q_SIZE: u8 = 0x15;
const CAP_EXT: u8 = 0x16;
const FW_VERSION: u8 = 0x17;
const SDIO_MODE: u8 = 0x18;
const SDIO_BUF_CONFIG: u8 = 0x1b;
const TRANSFER_SIZE: u8 = 0x1c;

// host -> slave
const HOST_CAPABILITIES: u8 = 0x44;
const RCVD_CHIP_ID: u8 = 0x45;
const TEST_RAW_TP: u8 = 0x46;
const THROTTLE_HIGH: u8 = 0x47;
const THROTTLE_LOW: u8 = 0x48;

/// Capability bit: the slave sums its frames (and checks ours).
pub const CAP_CHECKSUM: u8 = 1 << 7;
/// Capability bit: WiFi over SDIO.
pub const CAP_WLAN_SDIO: u8 = 1 << 0;

/// The chip id of an ESP32-C6 (`ESP_PRIV_FIRMWARE_CHIP_ESP32C6`).
pub const CHIP_C6: u8 = 0x0d;

/// What the slave said about itself. A tag it did not send stays `None` (1.4 sends neither its
/// version nor its SDIO mode).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Slave {
    pub chip: Option<u8>,
    pub caps: u8,
    pub ext_caps: Option<u32>,
    /// (major, minor, patch)
    pub version: Option<(u8, u8, u8)>,
    /// SDIO streaming mode: frames back to back in one read.
    pub streaming: Option<bool>,
    pub rx_queue: Option<u8>,
    pub tx_queue: Option<u8>,
    /// The largest frame it takes.
    pub transfer_size: Option<u32>,
    /// Its frames come aggregated (3.0's `SW_AGGR`): each padded to 4 bytes, a header of
    /// length 0 ends the aggregate.
    pub aggregated: bool,
}

impl Slave {
    pub fn checksums(&self) -> bool {
        self.caps & CAP_CHECKSUM != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a start-up event.
    NotInit,
    /// Shorter than its lengths say.
    Short,
}

/// Parses a PRIV event payload (`event_type`, `event_len`, the TLVs).
pub fn parse_init(payload: &[u8]) -> Result<Slave, Error> {
    let [kind, len, rest @ ..] = payload else {
        return Err(Error::Short);
    };
    if *kind != EVENT_INIT {
        return Err(Error::NotInit);
    }
    let mut tlvs = rest.get(..usize::from(*len)).ok_or(Error::Short)?;
    let mut s = Slave::default();
    while let [tag, n, more @ ..] = tlvs {
        let Some(v) = more.get(..usize::from(*n)) else {
            break;
        };
        let u32_le = || <[u8; 4]>::try_from(v).ok().map(u32::from_le_bytes);
        match (*tag, v) {
            (CAPABILITY, [c]) => s.caps = *c,
            (CHIP_ID, [c]) => s.chip = Some(*c),
            (RX_Q_SIZE, [q]) => s.rx_queue = Some(*q),
            (TX_Q_SIZE, [q]) => s.tx_queue = Some(*q),
            (CAP_EXT, _) => s.ext_caps = u32_le(),
            (FW_VERSION, _) => {
                s.version = u32_le().map(|v| ((v >> 16) as u8, (v >> 8) as u8, v as u8))
            }
            (SDIO_MODE, [m]) => s.streaming = Some(*m == 1),
            // (transport, slave-to-host mode, its size, host-to-slave mode, its size)
            (SDIO_BUF_CONFIG, [_, e2h, _, _, _]) => s.aggregated = *e2h == 0,
            (TRANSFER_SIZE, _) => s.transfer_size = u32_le(),
            _ => {}
        }
        tlvs = &more[v.len()..];
    }
    Ok(s)
}

/// The host's answer: the PRIV event payload (to send in a PRIV frame of type
/// [`PRIV_EVENT`](crate::frame::PRIV_EVENT)). No capabilities of its own, the slave's chip
/// acknowledged, no throughput test, no flow-control thresholds; the slave's transfer size
/// stays.
pub fn host_config(slave: &Slave) -> [u8; 17] {
    [
        EVENT_INIT,
        15,
        HOST_CAPABILITIES,
        1,
        0,
        RCVD_CHIP_ID,
        1,
        slave.chip.unwrap_or(0),
        TEST_RAW_TP,
        1,
        0,
        THROTTLE_HIGH,
        1,
        0,
        THROTTLE_LOW,
        1,
        0,
    ]
}
