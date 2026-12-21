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

/// The small screens of `ui/compact`'s snapshot sizes, with the keys of a board of each size.
pub const COMPACT_SCREENS: &[(u16, u16, station::platform::KeyClass)] = {
    use station::platform::KeyClass::*;
    &[
        (128, 128, One),
        (160, 80, Three),
        (128, 160, One),
        (240, 135, Two),
        (135, 240, Two),
        (240, 240, Three),
        (280, 240, Three),
        (284, 76, Two),
    ]
};

/// A board with a colour screen of `width`×`height` without touch and `keys`, full duplex with
/// an echo reference: how the station sees the boards of `ui/compact`. The rest is the Core2's.
pub fn compact_board(
    width: u16,
    height: u16,
    keys: station::platform::KeyClass,
) -> station::platform::BoardCaps {
    let mut caps = touch_board(width, height, 0);
    caps.name = "Compact screen (simulated)";
    caps.input.touch = false;
    caps.input.keys = keys;
    caps
}

/// The round screens of `ui/round`'s snapshot sizes: diameter, touch, keys.
pub const ROUND_SCREENS: &[(u16, bool, station::platform::KeyClass)] = {
    use station::platform::KeyClass::*;
    &[
        (240, true, Knob),
        (240, false, One),
        (360, true, None),
        (412, true, Knob),
        (466, true, None),
    ]
};

/// A board with a round colour screen `d` across, with or without touch, and `keys`: how the
/// station sees the boards of `ui/round`.
pub fn round_board(
    d: u16,
    touch: bool,
    keys: station::platform::KeyClass,
) -> station::platform::BoardCaps {
    let mut caps = touch_board(d, d, d / 2);
    caps.name = "Round screen (simulated)";
    caps.input.touch = touch;
    caps.input.keys = keys;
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
