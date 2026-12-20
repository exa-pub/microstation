//! The station on the host (see `README.md`): simulated time, a mock platform and a harness
//! that runs the station's three tasks next to a test script.

/// The repository's boards as the station sees them (generated from `boards/*/board.toml`).
pub mod boards {
    include!(concat!(env!("OUT_DIR"), "/boards.rs"));
}
mod clock;
mod fb;
mod frontend;
mod fw;
mod harness;
mod logger;
mod mock;
mod net;
mod text;

pub use clock::{now_micros, offload, run, TimeMode};
pub use fb::{read_png, write_png, FrameBuf};
pub use frontend::SimFrontend;
pub use fw::{
    board_id, fw_image, fw_manifest, fw_package, fw_version, FwBoot, FwWorld, SimUpdateFlash,
};
pub use harness::{
    decode_qr, password_sound, password_sound_with, run_station, run_station_with, Ctl, Outcome,
};
pub use logger::{init_logger, log_lines, take_log};
pub use mock::{
    http_date, Ap, AudioEvent, DisplayWorld, EchoPath, KvWorld, MicWorld, NetWorld, PowerWorld,
    SimClock, SimConn, SimDisplay, SimFlash, SimInject, SimInput, SimKv, SimMic, SimMicStream,
    SimNet, SimPlatform, SimPower, SimRng, SimScreen, SimSpeaker, SimSpeakerStream, SimSys,
    SimWifi, SpeakerWorld, WifiCall, WifiWorld, World,
};
pub use net::{tcp_connect, PumpConn, TcpNet};
pub use text::{find_text, find_text_in, paper_focused};
pub use station::trace::{Trace, TraceItem};

/// The configuration a simulated station starts from: the defaults without dimming (scripts
/// wait for minutes and then tap, and the first touch on a dimmed screen only wakes it; the
/// tests of the dimming switch it on).
pub fn config() -> station::Config {
    let mut cfg = station::Config::default();
    cfg.tuning.dim = false;
    cfg
}
