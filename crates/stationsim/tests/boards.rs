//! The boards' generated caps against the UI's presets.
use stationsim::boards::{
    ALL, BREAD_S3_OLED32, CORE2_V11, CORE2_V13, DOIT_AIBOX, EPAPER_1IN54_V2, ESP32_S3_BOX_3,
    P4_FUNC_EV_V16, S3_AUDIO_BOARD, TOUCH_LCD_1IN83,
};

#[test]
fn presets_map_to_the_ui_presets() {
    assert_eq!(ALL.len(), 59);
    assert_eq!(CORE2_V13.screen_desc(), uimodel::ScreenDesc::CORE2_V13);
    assert_eq!(
        EPAPER_1IN54_V2.screen_desc(),
        uimodel::ScreenDesc::EPAPER_1IN54_V2
    );
    // full duplex needs the reference for the echo control: without it, turns
    let mut caps = EPAPER_1IN54_V2;
    assert!(caps.duplex_calls());
    caps.audio.echo_ref = false;
    assert!(!caps.duplex_calls() && !caps.screen_desc().full_duplex);
    assert!(!CORE2_V13.duplex_calls());
    // the Core2 v1.1 is the v1.3 to the UI; the board-loopback boards talk full duplex
    assert_eq!(CORE2_V11.screen_desc(), CORE2_V13.screen_desc());
    assert!(!CORE2_V11.duplex_calls());
    for b in [ESP32_S3_BOX_3, TOUCH_LCD_1IN83] {
        assert!(b.duplex_calls(), "{}", b.id);
    }
    assert_eq!(TOUCH_LCD_1IN83.screen.corner_radius, 40);
    // the bring-up board: no screen, no audio
    assert_eq!(P4_FUNC_EV_V16.screen.width, 0);
    assert!(!P4_FUNC_EV_V16.audio.mic && !P4_FUNC_EV_V16.duplex_calls());
    assert!(P4_FUNC_EV_V16.screen_desc().headless());
    // headless: the light is the screen, a row of LEDs (a plain LED one 1-bit pixel)
    let ring = S3_AUDIO_BOARD.screen_desc();
    assert!(ring.headless() && ring.width == 7 && ring.full_duplex);
    let led = DOIT_AIBOX.screen_desc();
    assert!(led.headless() && led.width == 1 && led.color == uimodel::ColorClass::Mono);
    // an OLED: 1-bit and fast
    let oled = BREAD_S3_OLED32.screen_desc();
    assert!(!oled.headless() && oled.refresh == uimodel::RefreshClass::Fast);
}
