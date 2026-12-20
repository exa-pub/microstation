//! The boards' generated caps against the UI's presets.
use stationsim::boards::{ALL, CORE2_V13, EPAPER_1IN54_V2, P4_FUNCTION_EV_V16};

#[test]
fn presets_map_to_the_ui_presets() {
    assert_eq!(ALL.len(), 3);
    assert_eq!(CORE2_V13.screen_desc(), uimodel::ScreenDesc::CORE2_V13);
    assert_eq!(EPAPER_1IN54_V2.screen_desc(), uimodel::ScreenDesc::EPAPER_1IN54_V2);
    // full duplex needs the reference for the echo control: without it, turns
    let mut caps = EPAPER_1IN54_V2;
    assert!(caps.duplex_calls());
    caps.audio.echo_ref = false;
    assert!(!caps.duplex_calls() && !caps.screen_desc().full_duplex);
    assert!(!CORE2_V13.duplex_calls());
    // the bring-up board: no screen, no audio
    assert_eq!(P4_FUNCTION_EV_V16.screen.width, 0);
    assert!(!P4_FUNCTION_EV_V16.audio.mic && !P4_FUNCTION_EV_V16.duplex_calls());
}
