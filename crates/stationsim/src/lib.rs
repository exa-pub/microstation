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

/// The touch screens of `ui/touch-rect`'s layout classes (its snapshot sets): width, height
/// and corner radius. Compact, portrait (rounded and square corners), landscape, and large
/// both ways and square: the sizes of the S3 touch boards of the first wave.
pub const TOUCH_SCREENS: &[(u16, u16, u16)] = &[
    (240, 240, 0),
    (240, 284, 40),
    (240, 320, 0),
    (320, 240, 0),
    (320, 480, 0),
    (480, 320, 0),
    (360, 360, 0),
];

/// A board with a touch screen of `width`×`height` (corners rounded by `radius`), no keys and
/// full-duplex audio with an echo reference: how the station sees an S3 touch board, until
/// those have descriptors of their own. The rest is the Core2's.
pub fn touch_board(width: u16, height: u16, radius: u16) -> station::platform::BoardCaps {
    use station::platform::KeyClass;
    let mut caps = boards::CORE2_V13;
    caps.name = "Touch screen (simulated)";
    caps.screen.width = width;
    caps.screen.height = height;
    caps.screen.corner_radius = radius;
    caps.input.keys = KeyClass::None;
    caps.audio.full_duplex = true;
    caps.audio.echo_ref = true;
    caps
}

/// The configuration a simulated station starts from: the defaults without dimming (scripts
/// wait for minutes and then tap, and the first touch on a dimmed screen only wakes it; the
/// tests of the dimming switch it on).
pub fn config() -> station::Config {
    let mut cfg = station::Config::default();
    cfg.tuning.dim = false;
    cfg
}
