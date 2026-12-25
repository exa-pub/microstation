//! The repository's descriptors, and what the checks refuse.
use std::path::Path;

use boarddesc::Board;

fn boards() -> Vec<(String, Board)> {
    boarddesc::all(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards")).unwrap()
}

fn board(id: &str) -> Board {
    boards().into_iter().find(|(i, _)| i == id).unwrap().1
}

fn text(id: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../boards/{id}/board.toml"));
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn every_board_reads_and_writes_out() {
    let all = boards();
    let ids: Vec<&str> = all.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "aicoders3",
            "aipi-lite",
            "amoled-1in32",
            "amoled-1in43c",
            "amoled-1in75",
            "amoled-1in75c",
            "amoled-1in8",
            "amoled-1in8-v2",
            "amoled-2in06",
            "amoled-2in16",
            "assistcore-1in83",
            "assistcore-2in0",
            "atk-dnesp32s3",
            "atk-dnesp32s3m",
            "atk-s3-box",
            "atk-s3-box0",
            "atk-s3-box2",
            "atk-s3-box3",
            "atoms3r-echo",
            "atoms3r-pyramid",
            "box-lite",
            "bread-s3-lcd",
            "bread-s3-nt26",
            "bread-s3-oled32",
            "bread-s3-oled64",
            "bread-s3cam",
            "cam-lcd-1in83",
            "cam-lcd-2in0",
            "cam-lcd-2in8",
            "cam-lcd-3in5",
            "chain-captain",
            "chd-box-2in8",
            "chd-box-3in5",
            "chd-s3-eye",
            "core2-v10",
            "core2-v11",
            "core2-v13",
            "corep4x",
            "cores3",
            "cores3-se",
            "cyber-vocat-v20",
            "cyber-vocat-v21",
            "du-chatx",
            "eda-robot-pro",
            "eda-tv-pro",
            "electron-bot",
            "epaper-1in54-v2",
            "epaper-3in97",
            "es3c28p",
            "es3c35p",
            "es3c40p",
            "esp-sparkbot",
            "esp-vocat-v10",
            "esp-vocat-v12",
            "esp32-s3-box",
            "esp32-s3-box-3",
            "freenove-1in14",
            "freenove-3in5",
            "genjutech-1in54",
            "hu-087",
            "jc3636k718c",
            "jiuchuan-s3",
            "kevin-box-1",
            "kevin-box-2",
            "kevin-sp-v4",
            "korvo-2",
            "lc-s3-1in54",
            "lcd-0in85",
            "lcd-1in54",
            "lcd-ev-board",
            "lcd-ev-board-2",
            "lcd-ev-board-v14",
            "ledong-v2",
            "magiclick-2p4",
            "magiclick-2p5",
            "magiclick-2p5a1",
            "maza-ai-s3",
            "minispk-0in96",
            "minsi-k08-dual",
            "movecall-cuican",
            "movecall-moji",
            "mpython-v3",
            "muse-radio",
            "nulllab-vox-v3",
            "otto-robot",
            "otto-robot-cam",
            "p4-func-ev-v16",
            "p4-lcd-10in1",
            "p4-lcd-3in4c",
            "p4-lcd-4c",
            "p4-lcd-4in3",
            "p4-lcd-5",
            "p4-lcd-7",
            "p4-lcd-7b",
            "p4-lcd-8",
            "p4-nano-10in1a",
            "qebabe-xiaoche",
            "rlcd-4in2",
            "rymcu-bigsmart",
            "s3-box-3-tt21100",
            "sensecap-watcher",
            "sp-ball-v3-low",
            "sp-box-1in28",
            "sp-muma-1in54",
            "spotpear-ball-v1",
            "spotpear-ball-v3",
            "spotpear-tv",
            "stackchan",
            "sticks3",
            "stopwatch",
            "szpi-s3",
            "t-cameraplus-v11",
            "t-cameraplus-v12",
            "t-circle-s3-v10",
            "t-circle-s3-v11",
            "t-deck",
            "tab5-p4x",
            "taiji-pi-s3",
            "taiji-pi-s3-pdm",
            "touch-3in49-v2",
            "touch-lcd-1in46",
            "touch-lcd-1in54",
            "touch-lcd-1in83",
            "touch-lcd-1in85",
            "touch-lcd-1in85b",
            "touch-lcd-1in85c",
            "touch-lcd-3in49",
            "touch-lcd-3in5",
            "touch-lcd-3in5b",
            "touch-lcd-4b",
            "touch-lcd-4in3c",
            "touch-lcd-7c",
            "unihiker-k10",
            "wk-s3-dev",
            "xingzhi-abs-2in0",
            "xingzhi-metal",
            "xzcube-0in85",
            "xzcube-0in96",
            "xzcube-1in54",
            "xzvn-2in4-ml307",
            "xzvn-dtd",
            "xzvn-nvt",
            "yunliao-s3",
            "yuying-313lcd",
            "zectrix-note4",
            "zhengchen-1in54",
            "zhengchen-cam",
        ]
    );
    for (id, b) in &all {
        let fw = b.firmware().unwrap();
        assert!(fw.contains(&format!("id: {id:?}")), "{id}");
        assert!(b.cfgs().unwrap().iter().any(|(k, _)| *k == "ui_profile"));
    }
}

#[test]
fn caps_and_choices_follow_the_wiring() {
    let (core2, paper) = (&board("core2-v13"), &board("epaper-1in54-v2"));
    let c = core2.caps("p");
    for want in [
        "keys: p::KeyClass::Abc",
        "full_duplex: false",
        "echo_ref: false",
        "psram_bytes: 4194304",
        "vibration: true",
        "imu: true",
        "touch: true",
    ] {
        assert!(c.contains(want), "core2: {want}\n{c}");
    }
    let c = paper.caps("p");
    for want in [
        "keys: p::KeyClass::Two",
        "full_duplex: true",
        "echo_ref: true",
        "psram_bytes: 8388608",
        "vibration: false",
        "imu: false",
        "color: p::ColorClass::Mono",
    ] {
        assert!(c.contains(want), "paper: {want}\n{c}");
    }
    assert_eq!(core2.ui_profile().unwrap(), "touch-rect");
    assert_eq!(paper.ui_profile().unwrap(), "epaper");
    let fw = core2.firmware().unwrap();
    // the AXP192's GPIO4 resets the panel, active low: on = low
    assert!(fw.contains("LINE_LCD_RESET: Remote = Remote { at: At::Axp192Gpio(4), high: false, bus: 0 }"));
    assert!(
        fw.contains(
            "PowerOp::Line(Remote { at: At::Axp192Gpio(4), high: false, bus: 0 }, true),\n        PowerOp::DelayMs(20),\n        PowerOp::Line(Remote { at: At::Axp192Gpio(4), high: false, bus: 0 }, false)"
        ),
        "{fw}"
    );
    assert!(fw.contains("($p:ident, spi dma) => { $p.DMA_SPI3 }"));
    let fw = paper.firmware().unwrap();
    assert!(
        fw.contains("let latch = esp_hal::gpio::Output::new($p.GPIO17, esp_hal::gpio::Level::High")
    );
    assert!(fw.contains(
        "let amp_enable = esp_hal::gpio::Output::new($p.GPIO46, esp_hal::gpio::Level::Low"
    ));
    assert!(fw.contains("($p:ident, i2s dma) => { $p.DMA_CH0 }"));
    assert!(fw.contains("($p:ident, key_pwr) => { $p.GPIO18 }"));
    // BOOT is A, PWR B and the power key
    assert!(fw.contains("Keys { count: 2, soc: 2, high: [false, false, false], of: [Key::A, Key::B, Key::C], power: Some(1), off_ms:"), "{fw}");
    assert!(fw.contains("($l:ident, latch) => { $crate::assemble::desc::take_line!($l, latch) }"));
}

#[test]
fn a_dsi_panel_is_data_and_the_p4_its_dma() {
    let p4 = board("p4-func-ev-v16");
    assert_eq!(p4.ui_profile().unwrap(), "touch-rect");
    let c = p4.caps("p");
    for want in [
        "chip: \"ESP32-P4\"",
        "width: 1024",
        "psram_bytes: 33554432",
        "full_duplex: true",
    ] {
        assert!(c.contains(want), "p4: {want}\n{c}");
    }
    let fw = p4.firmware().unwrap();
    for want in [
        "($p:ident, uart) => { $p.UART0 }",
        "($p:ident, screen) => { $p.MIPI_DSI }",
        "($p:ident, screen dma) => { $p.VDMA_CH0 }",
        // (the I2S on the AHB GDMA)
        "($p:ident, audio dma) => { $p.DMA_CH0 }",
        "controller: dsi_panel::Controller::Ek79007, lanes: 2, lane_mbps: 1000",
        "timing: dsi_panel::timing::EK79007_1024X600",
        "TABLE: &[dsi_panel::Cmd] = dsi_panel::init::EK79007;",
        "Screen::Dsi(Dsi { panel: &PANEL, setup: &SETUP, turned: false })",
    ] {
        assert!(fw.contains(want), "p4: {want}");
    }
    assert!(p4.cfgs().unwrap().contains(&("board_display", "dsi".into())));
    // a DSI panel names its lanes' rate; its mounting is its table's
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards/p4-func-ev-v16/board.toml"),
    )
    .unwrap();
    let e = Board::parse(&text.replace("lane_mbps = 1000\n", ""))
        .and_then(|b| b.firmware())
        .unwrap_err();
    assert!(e.contains("lane_mbps"), "{e}");
    let e = Board::parse(&text.replace("lane_mbps = 1000\n", "lane_mbps = 1000\nmirror_x = true\n"))
        .and_then(|b| b.firmware())
        .unwrap_err();
    assert!(e.contains("a DSI panel takes no"), "{e}");
}

fn paper_with(from: &str, to: &str) -> Result<Board, String> {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards/epaper-1in54-v2/board.toml");
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{from}");
    Board::parse(&text.replacen(from, to, 1))
}

#[test]
fn the_checks_refuse_broken_wiring() {
    let err = |from, to| paper_with(from, to).err().unwrap_or_default();
    assert!(err("cs = 11", "cs = 10").contains("GPIO10 used by"));
    assert!(err("cs = 11", "cs = 30").contains("not usable"));
    assert!(err("address = 0x51", "address = 0x18").contains("both at 0x18"));
    assert!(err("supply = \"epd_supply\"", "supply = \"nowhere\"").contains("no line"));
    // (a chip the firmware has no driver for is fine until a role takes it)
    assert!(paper_with("chip = \"shtc3\"", "chip = \"xyz\"").is_ok());
    assert!(err("chip = \"ssd1681\"", "chip = \"xyz\"").contains("no code for it"));
    assert!(err("bus = \"spi\"", "bus = \"spi9\"").contains("no bus"));
    assert!(err("[station]", "[station]\ncolour = 1").contains("unknown field"));
    assert!(err("[wiring]", "[wiring]\nload = 1").contains("unknown field"));
    assert!(err("color = \"mono\"", "color = \"rgb565\"").contains("no UI profile"));
    assert!(err("spi = { port = 2", "spi9 = { port = 2").contains("no bus \"spi9\" in the wiring"));
}

#[test]
fn an_input_only_pin_is_not_driven() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards/core2-v13/board.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let e = Board::parse(&text.replacen("cs = 5", "cs = 36", 1))
        .err()
        .unwrap();
    assert!(e.contains("input only"), "{e}");
    let e = Board::parse(&text.replacen("sclk = 18", "sclk = 21", 1))
        .err()
        .unwrap();
    assert!(e.contains("GPIO21 used by"), "{e}");
}

#[test]
fn a_pmic_swap_is_data() {
    // the Core2 v1.1: the v1.3's code with the AXP2101's rails for the same lines
    let (v11, v13) = (board("core2-v11"), board("core2-v13"));
    let cfg = |b: &Board| b.cfgs().unwrap();
    let differ: Vec<_> = cfg(&v11)
        .into_iter()
        .zip(cfg(&v13))
        .filter(|(a, b)| a != b)
        .collect();
    assert_eq!(
        differ,
        [
            (
                ("board_pmic", "axp2101".into()),
                ("board_pmic", "axp192".into())
            ),
            (
                ("board_lines_on", "axp2101".into()),
                ("board_lines_on", "axp192".into())
            )
        ]
    );
    let fw = v11.firmware().unwrap();
    assert!(fw.contains(
        "LINE_SPEAKER: Remote = Remote { at: At::Axp2101Rail(axp2101::Rail::Aldo3), high: true, bus: 0 }"
    ));
    assert!(fw.contains("LINE_LCD_RESET: Remote = Remote { at: At::Axp2101Rail(axp2101::Rail::Aldo2), high: false, bus: 0 }"));
    assert!(fw.contains("Backlight::PmicMv(MvRail::Rail(axp2101::Rail::Bldo1), "), "{fw}");
    assert!(fw.contains("keep_on: axp2101::Rail::Dcdc1.enable().1 }"));
    // a source in place in the power-up: the 5 V boost
    assert!(fw.contains("PowerOp::Line(Remote { at: At::Axp2101Rail(axp2101::Rail::Bldo2), high: true, bus: 0 }, true)"), "{fw}");
}

#[test]
fn lines_in_m5emus_syntax() {
    let (v11, v13) = (board("core2-v11"), board("core2-v13"));
    // the AXP192's `speaker`: all of `pmic.on` (the SoC runs) and GPIO2
    let fw = v13.firmware().unwrap();
    assert!(fw.contains("LINE_SPEAKER: Remote = Remote { at: At::Axp192Gpio(2), high: true, bus: 0 }"));
    assert!(fw.contains("($l:ident, amp) => { $crate::assemble::desc::take_line!($l, speaker) };"));
    // the v1.1's LED is lit while the AXP2101 is on: a line the firmware cannot switch, fine
    // until something it uses names it
    assert!(!v11.firmware().unwrap().contains("LINE_LED"));
    let t = text("core2-v11").replacen(
        "{ line = \"vibration\", on = false },",
        "{ line = \"led\", on = false },",
        1,
    );
    let e = Board::parse(&t).err().unwrap();
    assert!(e.contains("\"led\": always on"), "{e}");
    // a line of two pins the firmware would have to switch as one
    let t = text("esp32-s3-box-3").replacen("speaker = 46", "speaker = { all = [46, 45] }", 1);
    let e = Board::parse(&t).err().unwrap();
    assert!(e.contains("all of several lines"), "{e}");
    // a part's line in place: its own pin, or one the board switches
    let paper = board("epaper-1in54-v2");
    assert!(paper
        .firmware()
        .unwrap()
        .contains("EPD_RESET_ACTIVE_HIGH: bool = false"));
}

#[test]
fn a_board_loopback_reference_and_its_slots() {
    let b = board("esp32-s3-box-3");
    let cfgs = b.cfgs().unwrap();
    for want in [
        ("board_display", "dcs-spi"),
        ("board_touch", "gt911"),
        ("board_touch_int", "gpio"),
        ("board_backlight", "pwm"),
        ("board_audio", "codec"),
        ("board_mic", "es7210"),
    ] {
        assert!(
            cfgs.iter().any(|(k, v)| (*k, v.as_str()) == want),
            "{want:?}"
        );
    }
    assert!(cfgs.contains(&("board_keys", "none".into())), "a touch board's keys are not the UI's");
    let fw = b.firmware().unwrap();
    assert!(fw.contains("slots: (4, 0, 1)"));
    assert!(
        fw.contains("mic: Mic::Es7210(0x40, 0x03, 0x04, ")
    );
    assert!(fw.contains("madctl: dcs_spi::madctl::MY | dcs_spi::madctl::MX | dcs_spi::madctl::BGR"));
    // INT low while the shared reset ends: 0x5D
    assert!(fw.contains("TouchChip::Gt911(gt911::Variant::Gt911, false), addr: 0x5d"));
    // the reset pulse on a SoC line: its first level at start, then the steps
    assert!(fw.contains(
        "let lcd_reset = esp_hal::gpio::Output::new($p.GPIO48, esp_hal::gpio::Level::High"
    ));
    assert!(
        fw.contains(
            "PowerOp::DelayMs(20),\n        PowerOp::Soc(1, false),\n        PowerOp::DelayMs(120),"
        ),
        "{fw}"
    );
    // the PWM backlight is not a power line
    assert!(!fw.contains("$p.GPIO47, esp_hal::gpio::Level"));
    assert!(fw.contains("($p:ident, screen_backlight) => { $p.GPIO47 };"));
    // the reference where the ADC's inputs put it
    let t = text("esp32-s3-box-3");
    let e = Board::parse(&t.replacen("ref_slot = 1", "ref_slot = 2", 1))
        .err()
        .unwrap();
    assert!(e.contains("not where part.adc's inputs arrive"), "{e}");
    let e = Board::parse(&t.replacen("ref_slot = 1\n", "", 1))
        .err()
        .unwrap();
    assert!(e.contains("mic_slot and ref_slot"), "{e}");
}

#[test]
fn lines_on_an_expander() {
    // the BOX-3's amplifier enable moved to a TCA9554's P1, as on the Korvo-2
    let t = text("esp32-s3-box-3")
        .replacen("speaker = 46", "speaker = \"io.p1\"", 1)
        .replacen("[[wiring.part]]", "[[wiring.part]]\nid = \"io\"\nchip = \"tca9554\"\nbus = \"i2c\"\naddress = 0x20\n\n[[wiring.part]]", 1);
    let b = Board::parse(&t).unwrap();
    assert!(b
        .cfgs()
        .unwrap()
        .contains(&("board_lines_on", "tca9554".into())));
    let fw = b.firmware().unwrap();
    assert!(fw.contains("LINE_SPEAKER: Remote = Remote { at: At::Tca9554(0x20, 1), high: true, bus: 0 }"));
    assert!(fw.contains("Expander { chip: ExpChip::Tca9554(tca9554::Variant::Tca9554), addr: 0x20, outputs: 0x0002, levels: 0x0000, bus: 0 }"));
    // set up before its first line in the power-up
    assert!(
        fw.contains("PowerOp::Expander(0),\n        PowerOp::Line(Remote { at: At::Tca9554(0x20, 1), high: true, bus: 0 }, false),"),
        "{fw}"
    );
    let e = Board::parse(&t.replacen("\"io.p1\"", "\"io.p9\"", 1))
        .err()
        .unwrap();
    assert!(e.contains("p0..p7"), "{e}");
}

#[test]
fn a_panel_without_a_chip_select() {
    // the Waveshare 3.5" ties it active; the RYMCU BigSmart's expander line holds it
    for id in ["touch-lcd-3in5", "rymcu-bigsmart"] {
        let b = board(id);
        assert!(b.cfgs().unwrap().contains(&("board_screen_cs", "none".into())), "{id}");
        assert!(!b.firmware().unwrap().contains("screen_cs)"), "{id}");
    }
    assert!(!board("esp32-s3-box-3").cfgs().unwrap().iter().any(|(k, _)| *k == "board_screen_cs"));
    // only a panel alone on its bus
    let t = text("rymcu-bigsmart").replacen(
        "[[wiring.part]]\nid = \"codec\"",
        "[[wiring.part]]\nid = \"sd\"\nchip = \"sdcard\"\nbus = \"spi\"\ncs = 47\n\n[[wiring.part]]\nid = \"codec\"",
        1,
    );
    let e = Board::parse(&t).err().unwrap();
    assert!(e.contains("no chip select, but \"sd\" shares its bus"), "{e}");
}

#[test]
fn an_adc_battery_has_no_backlight_yet() {
    let t = text("touch-lcd-1in54")
        .replacen("[wiring]\n", "[wiring]\nbattery = { pin = 1, ratio = 0.333 }\n", 1)
        .replacen("[station.power]\n", "[station.power]\nbattery = \"adc\"\n", 1);
    let e = Board::parse(&t).err().unwrap();
    assert!(e.contains("an ADC battery with a backlight"), "{e}");
}

#[test]
fn the_ui_profile_follows_the_glass_and_the_input_or_the_station() {
    let touch = text("touch-lcd-1in83");
    // a round glass
    let round = touch
        .replace("pixels = [240, 284]", "pixels = [240, 240]")
        .replace("corner_radius = 40", "corner_radius = 120");
    assert_eq!(Board::parse(&round).unwrap().ui_profile().unwrap(), "round");
    // keys and no touch: compact, with the key class of the count
    let keys = touch
        .replace("touch = \"touch\"\n", "")
        .replace("id = \"touch\"", "id = \"touchpad\"");
    let b = Board::parse(&keys).unwrap();
    assert_eq!(b.ui_profile().unwrap(), "compact");
    assert!(b.caps("p").contains("keys: p::KeyClass::One"));
    // the station names it
    let named = touch.replace("[station]\n", "[station]\nui = \"round\"\n");
    assert_eq!(Board::parse(&named).unwrap().ui_profile().unwrap(), "round");
    let wrong = touch.replace("[station]\n", "[station]\nui = \"oval\"\n");
    assert!(Board::parse(&wrong).is_err());
}

#[test]
fn compact_and_round_pilots() {
    // one key, three keys in the order the station names: compact
    let one = board("aicoders3");
    assert_eq!(one.ui_profile().unwrap(), "compact");
    assert!(one.caps("p").contains("keys: p::KeyClass::One"));
    let three = board("magiclick-2p5");
    assert!(three.caps("p").contains("keys: p::KeyClass::Three"));
    let fw = three.firmware().unwrap();
    assert!(fw.contains("[esp_hal::gpio::AnyPin::from($p.GPIO47), esp_hal::gpio::AnyPin::from($p.GPIO21), esp_hal::gpio::AnyPin::from($p.GPIO0)]"), "{fw}");
    // a quad SPI panel with the table RDDID picks
    let qspi = board("touch-lcd-1in85c");
    assert_eq!(qspi.ui_profile().unwrap(), "round");
    let cfgs = qspi.cfgs().unwrap();
    assert!(cfgs.contains(&("board_display", "dcs-qspi".into())));
    let fw = qspi.firmware().unwrap();
    assert!(fw.contains("rddid: Some(([0, 2, 127, 127], dcs_qspi::init::ST77916_V2))"));
    assert!(fw.contains("($p:ident, screen_d3) => { $p.GPIO41 }"));
    // GC9A01 on SPI, the touch chip on an I2C bus of its own
    let gc = board("sp-box-1in28");
    assert_eq!(gc.ui_profile().unwrap(), "round");
    assert!(gc.cfgs().unwrap().contains(&("board_touch_bus", "own".into())));
    assert!(gc.firmware().unwrap().contains("($p:ident, touchbus) => { $p.I2C1 }"));
}

#[test]
fn a_knob_is_the_knob_class_and_its_push_is_b() {
    let t = text("magiclick-2p5")
        .replace("  { id = \"left\", pin = 0 },\n", "  { id = \"dial\", encoder = [1, 2] },\n")
        .replace("keys = [\"right\", \"main\", \"left\"]", "keys = [\"main\"]");
    let b = Board::parse(&t).unwrap();
    assert!(b.caps("p").contains("keys: p::KeyClass::Knob"));
    let fw = b.firmware().unwrap();
    assert!(fw.contains("count: 1, soc: 1, high: [false, false, false], of: [Key::B, Key::B, Key::B]"));
    assert!(fw.contains("($p:ident, knob_a) => { $p.GPIO1 }"));
    assert!(b.cfgs().unwrap().contains(&("board_knob", "gpio".into())));
    // a knob with more than its push
    let two = t.replace("keys = [\"main\"]", "keys = [\"main\", \"right\"]");
    assert!(Board::parse(&two).unwrap_err().contains("with a knob, one key"));
}

#[test]
fn a_knob_with_touch_and_a_push_on_an_expander() {
    let w = board("sensecap-watcher");
    assert!(w.caps("p").contains("keys: p::KeyClass::Knob"));
    let cfgs = w.cfgs().unwrap();
    for want in [
        ("board_input", "both"),
        ("board_keys", "gpio-expander"),
        ("board_knob", "gpio"),
        ("board_touch", "spd2010"),
        ("board_mic", "es7243e"),
    ] {
        assert!(cfgs.contains(&(want.0, want.1.into())), "{want:?}");
    }
    let fw = w.firmware().unwrap();
    assert!(fw.contains("polled: Polled::Expander(&[At::Tca9555(0x21, 3)])"));
}

#[test]
fn an_amoled_s_brightness_is_the_panel_s() {
    let b = board("amoled-1in75");
    assert_eq!(b.ui_profile().unwrap(), "round");
    assert!(b.caps("p").contains("backlight: true"));
    let cfgs = b.cfgs().unwrap();
    for want in [("board_backlight", "panel"), ("board_touch", "cst92xx"), ("board_touch_int", "gpio")] {
        assert!(cfgs.contains(&(want.0, want.1.into())), "{want:?}");
    }
    // only an emissive panel without a backlight line
    let t = text("touch-lcd-1in85c").replace("corner_radius = 180\n", "corner_radius = 180\nbacklight = \"panel\"\n");
    assert!(Board::parse(&t).unwrap_err().contains("is an AMOLED's"));
    let t = text("amoled-1in75").replace("backlight = \"panel\"", "backlight = \"pwm\"");
    assert!(Board::parse(&t).is_err());
}

#[test]
fn a_supply_that_feeds_a_chip_s_i2c_side_stays_on() {
    // ESP-VoCat V1.2: GPIO48 supplies the codecs, which answer on I2C only while it is on
    let b = board("esp-vocat-v12");
    let fw = b.firmware().unwrap();
    assert!(fw.contains("pub type AudioSupplyLine = super::lines::NoLine;"), "{fw}");
    assert!(fw.contains("($l:ident, amp) => { $crate::assemble::desc::take_line!($l, amp_enable) };"));
    // `up` switches it on, once, and never off
    let t = text("esp-vocat-v12").replace("  { line = \"codecs\", on = true },\n", "");
    assert!(Board::parse(&t).unwrap_err().contains("bus_power"));
    let t = text("esp-vocat-v12").replace(
        "  { line = \"codecs\", on = true },\n",
        "  { line = \"codecs\", on = true },\n  { line = \"codecs\", on = false },\n",
    );
    assert!(Board::parse(&t).unwrap_err().contains("bus_power"));
    // without `bus_power` the engine switches it
    let t = text("esp-vocat-v12").replace("bus_power = \"codecs\"\n", "");
    assert!(!Board::parse(&t).unwrap().firmware().unwrap().contains("AudioSupplyLine = super::lines::NoLine"));
}

#[test]
fn the_console_on_uart0_of_an_s3() {
    let b = board("cyber-vocat-v21");
    assert!(b.cfgs().unwrap().contains(&("board_console", "uart".into())));
    let fw = b.firmware().unwrap();
    assert!(fw.contains("($p:ident, uart_rx) => { $p.GPIO44 };"), "{fw}");
    // GPIO19 and GPIO20 are the board's: not the USB port
    let t = text("cyber-vocat-v21").replace("console = \"uart\"", "console = \"usb-serial-jtag\"");
    let e = Board::parse(&t).unwrap_err();
    assert!(e.contains("usb.dm"), "{e}");
}

#[test]
fn an_es8311_without_mclk_is_clocked_from_bclk() {
    let b = board("atk-s3-box0");
    assert!(b.cfgs().unwrap().contains(&("board_mclk", "bclk".into())));
    assert!(!board("aicoders3").cfgs().unwrap().iter().any(|(k, _)| *k == "board_codec_clock"));
    // only an ES8311 that also takes the microphone (32 bit clocks a frame)
    let t = text("touch-lcd-1in83").replace("mclk = 16, ", "");
    assert!(t != text("touch-lcd-1in83"));
    assert!(Board::parse(&t).unwrap_err().contains("without MCLK"));
}

#[test]
fn a_panel_s_own_touch_side() {
    let b = board("touch-lcd-3in5b");
    let cfgs = b.cfgs().unwrap();
    assert!(cfgs.contains(&("board_touch", "axs15231b".into())));
    assert!(!cfgs.iter().any(|(k, _)| *k == "board_touch_int"));
    assert!(b.firmware().unwrap().contains("chip: dcs_qspi::chip::AXS15231B"));
}

#[test]
fn keys_of_a_keypad_and_the_knob_of_two_encoders() {
    // the T-Deck's Enter and Space, read from its keyboard beside the touch panel
    let b = board("t-deck");
    let cfgs = b.cfgs().unwrap();
    for want in [("board_keys", "gpio-keypad"), ("board_input", "both"), ("board_mic", "es7210"), ("board_mic_port", "own")] {
        assert!(cfgs.contains(&(want.0, want.1.into())), "{want:?}");
    }
    assert!(b.caps("p").contains("keys: p::KeyClass::Two"));
    let fw = b.firmware().unwrap();
    assert!(fw.contains("&[(3, 3), (5, 0)])"), "{fw}");
    // the Muse Radio's Tune encoder, Volume not read
    let r = board("muse-radio");
    assert!(r.firmware().unwrap().contains("($p:ident, knob_a) => { $p.GPIO7 }"));
    let t = text("muse-radio").replace("knob = \"tune\"\n", "");
    assert!(Board::parse(&t).unwrap_err().contains("name the knob"));
}

#[test]
fn keys_on_a_resistor_ladder() {
    let b = board("box-lite");
    assert_eq!(b.ui_profile().unwrap(), "compact");
    assert!(b.caps("p").contains("keys: p::KeyClass::Three"));
    let cfgs = b.cfgs().unwrap();
    for want in [("board_keys", "gpio-ladder"), ("board_codec", "es8156"), ("board_mic", "es7243e")] {
        assert!(cfgs.contains(&(want.0, want.1.into())), "{want:?}");
    }
    let fw = b.firmware().unwrap();
    // next 0.82 V, enter 1.98 V, prev 2.41 V, the pad at rest 3.3 V: halfway between neighbours
    assert!(fw.contains("Polled::Ladder(&[(0, 1400), (1400, 2195), (2195, 2855)])"), "{fw}");
    assert!(fw.contains("($p:ident, ladder) => { $p.GPIO1 }"));
    assert!(fw.contains("($p:ident, adc) => { $p.ADC1 }"));
    // a SoC key first, then the ladder's
    let t = text("box-lite").replace("keys = [\"next\", \"enter\", \"prev\"]", "keys = [\"boot\", \"enter\", \"prev\"]");
    let b = Board::parse(&t).unwrap();
    assert!(b.firmware().unwrap().contains("[(1400, 2195), (2195, 2855)]"));
    let t = text("box-lite").replace("keys = [\"next\", \"enter\", \"prev\"]", "keys = [\"enter\", \"boot\"]");
    assert!(Board::parse(&t).unwrap_err().contains("SoC pins first"));
    // a pad without its rest, a pad off ADC1, a voltage without its pad
    let t = text("box-lite").replace("ladder = [\n  { pin = 1, idle_v = 3.3 },\n]\n", "");
    assert!(Board::parse(&t).unwrap_err().contains("no pad 1"));
    let t = text("box-lite").replace("ladder = 1,", "ladder = 11,").replace("pin = 1, idle_v", "pin = 11, idle_v");
    assert!(Board::parse(&t).unwrap_err().contains("not on ADC1"));
    let t = text("box-lite").replace("{ id = \"prev\", ladder = 1, volts = 2.41 }", "{ id = \"prev\", ladder = 1 }");
    assert!(Board::parse(&t).unwrap_err().contains("ladder and volts"));
    // an ES8156 plays only
    let t = text("box-lite")
        .replace("mic = \"adc\"", "mic = \"dac\"")
        .replace("[station.adc]\nmic_inputs = [1]\nmic_db = 30\nmic_loud_db = 12\nref_db = 0\n", "");
    let e = Board::parse(&t).unwrap_err();
    assert!(e.contains("DAC only"), "{e}");
}

#[test]
fn audio_without_a_codec_and_the_es8388() {
    // an I2S MEMS microphone and an I2S amplifier on ports of their own, no I2C bus
    let bread = board("bread-s3-lcd");
    let cfgs = bread.cfgs().unwrap();
    for want in [
        ("board_audio", "codec"),
        ("board_mic", "i2s"),
        ("board_mic_port", "own"),
        ("board_i2c", "none"),
    ] {
        assert!(cfgs.contains(&(want.0, want.1.into())), "{want:?}");
    }
    assert!(cfgs.contains(&("board_codec", "none".into())));
    let fw = bread.firmware().unwrap();
    assert!(fw.contains("($p:ident, mic) => { $p.I2S0 }"), "{fw}");
    assert!(fw.contains("($p:ident, audio) => { $p.I2S1 }"));
    assert!(fw.contains("($p:ident, mic_bclk) => { Some(esp_hal::gpio::AnyPin::from($p.GPIO5)) }"));
    assert!(fw.contains("mic_pga_db: 0, mic_db: 24,"));
    // a PDM microphone; the amplifier switched by its supply
    let pdm = board("t-circle-s3-v11");
    assert!(pdm.cfgs().unwrap().contains(&("board_mic", "pdm".into())));
    assert!(pdm.firmware().unwrap().contains("($l:ident, amp) => { $crate::assemble::desc::take_line!($l, speaker) }"));
    // one supply for the microphone and the amplifier: on with the audio, not with the speaker
    let fw = board("t-cameraplus-v12").firmware().unwrap();
    assert!(fw.contains("($l:ident, audio_supply) => { $crate::assemble::desc::take_line!($l, audio) }"), "{fw}");
    assert!(fw.contains("($l:ident, amp) => { $crate::assemble::desc::take_line!($l, none) }"));
    let t = text("t-circle-s3-v11");
    let port1 = t.replace("pdm = { port = 0 }", "pdm = { port = 2 }");
    assert!(Board::parse(&port1).unwrap_err().contains("I2S0"));
    let twice = t.replace("pdm = { port = 0 }", "pdm = { port = 1 }");
    assert!(Board::parse(&twice).unwrap_err().contains("port 1 runs"));
    // buses named as their roles (`mic`, `amp`)
    let ball = board("spotpear-ball-v1").firmware().unwrap();
    assert_eq!(ball.matches("pub type MicPeriph").count(), 1);
    // ... on the speaker's port: its slots 32 bits wide
    let cam = board("otto-robot-cam").cfgs().unwrap();
    assert!(cam.contains(&("board_mic_port", "speaker".into())));
    // the ES8388: its output pair, the speaker's signal on the right ADC
    let es = board("yunliao-s3");
    assert!(es.cfgs().unwrap().contains(&("board_codec", "es8388".into())));
    assert!(es.caps("p").contains("echo_ref: true"));
    let fw = es.firmware().unwrap();
    assert!(fw.contains("es8388::Output::Out1)"));
    assert!(fw.contains("slots: (2, 0, 1)"));
    // an ES7243E without a codec: the NS4168 plays on its port
    let k10 = board("unihiker-k10").cfgs().unwrap();
    assert!(k10.contains(&("board_mic", "es7243e".into())));
    assert!(k10.contains(&("board_codec", "none".into())) && k10.contains(&("board_mic_port", "codec".into())));
    let left = text("yunliao-s3").replace("echo_inputs = [2]", "echo_inputs = [1]");
    assert!(Board::parse(&left).unwrap_err().contains("mic_slot and ref_slot"));
}

#[test]
fn rgb_and_i80_panels() {
    // an RGB panel set up over a TCA9554's pins: its pins, timing and the copy's channel
    let ev = board("lcd-ev-board");
    let cfgs = ev.cfgs().unwrap();
    assert!(cfgs.contains(&("board_display", "rgb".into())));
    assert!(cfgs.contains(&("board_panel_setup", "tca9554".into())));
    let fw = ev.firmware().unwrap();
    assert!(fw.contains("timing: rgb_panel::timing::RGB_480X480"), "{fw}");
    assert!(fw.contains("RgbSetup::Tca9554(0x20, 1, 2, 3)"));
    assert!(fw.contains("($p:ident, screen) => { $p.LCD_CAM }"));
    assert!(fw.contains("($p:ident, screen_d15) => { $p.GPIO1 }"));
    assert!(fw.contains("($p:ident, screen copy) => { $p.DMA_CH2 }"));
    // expander pins written as m5emu's lines from 100 on
    assert!(board("touch-lcd-4b").firmware().unwrap().contains("RgbSetup::Tca9554(0x20, 0, 2, 1)"));
    // set-up pins the stream takes over afterwards: shared on purpose
    let yy = board("yuying-313lcd");
    assert!(yy.cfgs().unwrap().contains(&("board_panel_setup", "gpio".into())));
    assert!(yy.firmware().unwrap().contains("($p:ident, setup_scl) => { $p.GPIO17 }"));
    // a strapped ST7262: no set-up
    assert!(board("touch-lcd-4in3c").cfgs().unwrap().contains(&("board_panel_setup", "none".into())));
    // the 3-wire lines on two parts, a mirror the table owns, a height the buffers do not divide
    let t = text("lcd-ev-board");
    let split = t.replace("mosi = { from = \"io.p3\"", "mosi = { from = \"gpio4\"");
    assert!(Board::parse(&split).unwrap_err().contains("one TCA9554"));
    let mirror = t.replace("timing = \"RGB_480X480\"", "timing = \"RGB_480X480\"\nmirror_x = true");
    assert!(Board::parse(&mirror).unwrap_err().contains("table sets them"));
    let odd = t.replace("timing = \"RGB_480X480\"", "timing = \"RGB_480X480\"\nbounce_lines = 7");
    assert!(Board::parse(&odd).unwrap_err().contains("bounce_lines"));
    // an i80 DCS panel: LCD_CAM, its strobe and eight data lines
    let box_ = board("atk-s3-box");
    assert!(box_.cfgs().unwrap().contains(&("board_display", "dcs-i80".into())));
    let fw = box_.firmware().unwrap();
    assert!(fw.contains("($p:ident, screen_wr) => { $p.GPIO42 }"));
    assert!(fw.contains("Dcs { hz: 20000000"));
}

#[test]
fn a_board_without_a_screen_is_refused() {
    let t = text("bread-s3-lcd");
    let at = t.find("[station.screen]").unwrap();
    let end = at + 1 + t[at + 1..].find("\n[").unwrap();
    let e = Board::parse(&format!("{}{}", &t[..at], &t[end..])).unwrap_err();
    assert!(e.contains("a board needs a screen"), "{e}");
}

#[test]
fn oled_pilots() {
    for (id, h) in [("bread-s3-oled64", 64), ("bread-s3-oled32", 32)] {
        let b = board(id);
        assert_eq!(b.ui_profile().unwrap(), "oled");
        assert!(b
            .cfgs()
            .unwrap()
            .contains(&("board_display", "ssd1306".into())));
        let fw = b.firmware().unwrap();
        assert!(
            fw.contains(&format!(
                "width: 128, height: {h}, x_offset: 0, mirror_x: true, mirror_y: true"
            )),
            "{fw}"
        );
    }
    // an SH1106 is the same driver; an OLED off the board's I2C bus is refused
    let t = text("bread-s3-oled64");
    let sh = Board::parse(&t.replace("chip = \"ssd1306\"", "chip = \"sh1106\"")).unwrap();
    assert!(sh
        .cfgs()
        .unwrap()
        .contains(&("board_display", "ssd1306".into())));
    assert!(sh.firmware().unwrap().contains("ssd1306::Chip::Sh1106"));
}

#[test]
fn an_oled_on_a_bus_of_its_own() {
    let b = board("kevin-box-1");
    let cfgs = b.cfgs().unwrap();
    assert!(cfgs.contains(&("board_screen_bus", "own".into())));
    assert!(b.firmware().unwrap().contains("pub const SCREENBUS_KHZ: u32 = 400;"));
    // a second part on the OLED's bus is refused
    let t = text("kevin-box-1").replace(
        "id = \"adc\"\nchip = \"es7210\"\nbus = \"i2c\"",
        "id = \"adc\"\nchip = \"es7210\"\nbus = \"oled\"",
    );
    assert!(Board::parse(&t).unwrap_err().contains("own bus holds only it"));
}

#[test]
fn the_mono_glasses_take_the_e_paper_profile() {
    for (id, display) in [
        ("epaper-1in54-v2", "ssd16xx"),
        ("epaper-3in97", "ssd16xx"),
        ("maza-ai-s3", "ssd16xx"),
        ("zectrix-note4", "ssd2683"),
        ("rlcd-4in2", "st7305"),
    ] {
        let b = board(id);
        assert_eq!(b.ui_profile().unwrap(), "epaper", "{id}");
        assert!(b.cfgs().unwrap().contains(&("board_display", display.into())), "{id}");
    }
    // the picture, turned and scaled onto the glass
    let fw = board("maza-ai-s3").firmware().unwrap();
    assert!(fw.contains("Spec::ssd1608(ssd16xx::Glass::of_logical(296, 128, ssd16xx::Rotation::R270))"), "{fw}");
    let fw = board("epaper-3in97").firmware().unwrap();
    assert!(fw.contains("Glass::of_logical(800, 480, ssd16xx::Rotation::R0)") && fw.contains("scale: 2"), "{fw}");
    assert!(board("epaper-1in54-v2").cfgs().unwrap().contains(&("board_screen_supply", "gpio".into())));
    // rotation and scale are an e-paper's only
    let t = text("kevin-box-1").replace("pixels = [128, 64]", "pixels = [128, 64]\nscale = 2");
    assert!(Board::parse(&t).unwrap_err().contains("an e-paper's"));
    let t = text("maza-ai-s3").replace("rotation = 270", "rotation = 45");
    assert!(Board::parse(&t).is_err());
}

#[test]
fn every_board_has_one_value_of_each_choice() {
    // a shared image's enums have the values of all its boards: `none` must be one by name
    for (id, b) in boards() {
        let cfgs = b.cfgs().unwrap();
        for flag in [
            "board_backlight", "board_pmic", "board_keys", "board_codec", "board_mic", "board_mic_port",
            "board_amp", "board_mclk", "ui_profile",
        ] {
            assert_eq!(cfgs.iter().filter(|(k, _)| *k == flag).count(), 1, "{id}: {flag}");
        }
    }
}

#[test]
fn an_image_holds_the_boards_of_its_chip_and_ui() {
    use boarddesc::image::{self, Image};
    let all = boards();
    // every board has an image, and its id fits an update package's 16 bytes
    let mut images: Vec<String> = all.iter().map(|(_, b)| Image::of(b).unwrap()).collect();
    images.sort();
    images.dedup();
    assert_eq!(
        images,
        ["esp32-touch-rect", "p4", "s3-compact", "s3-epaper", "s3-oled", "s3-round", "s3-touch-rect"]
    );
    assert!(images.iter().all(|i| i.len() <= 16));
    // (the scripts and the CI read their names)
    let mut listed: Vec<String> = std::fs::read_to_string("../../firmware/images.txt").unwrap().lines().map(String::from).collect();
    listed.sort();
    assert_eq!(listed, images);
    let compact = Image::parse("s3-compact").unwrap().boards(&all);
    assert!(compact.iter().any(|b| b.station.id == "sticks3"));
    assert!(!compact.iter().any(|b| b.station.id == "esp32-s3-box-3"));
    let both = Image::parse("s3-compact+oled").unwrap().boards(&all);
    assert!(both.len() > compact.len());
    // a chip's name alone: all its boards, whatever their screens
    let p4 = Image::parse("p4").unwrap().boards(&all);
    assert!(p4.iter().any(|b| b.station.id == "p4-lcd-8") && p4.iter().any(|b| b.station.id == "p4-lcd-4c"));
    let fw = image::firmware(&p4).unwrap();
    for want in [
        "ui: Ui::TouchRect",
        "ui: Ui::Round",
        "wifi: WifiWires { clk: 12, cmd: 13, data: [11, 10, 9, 8], enable: 49 }",
        "Screen::Dsi(Dsi { panel: &PANEL, setup: &SETUP, turned: true })",
    ] {
        assert!(fw.contains(want), "p4: {want}");
    }
    for bad in ["s4", "s3-", "c6-compact", "s3-watch", "sticks3"] {
        assert!(Image::parse(bad).is_err(), "{bad}");
    }
    // the flags of all of them, each once
    let cfgs = image::cfgs(&compact).unwrap();
    for want in [("board_console", "uart"), ("board_console", "usb-serial-jtag"), ("board_codec", "none"), ("board_codec", "es8311")] {
        assert_eq!(cfgs.iter().filter(|c| (c.0, c.1.as_str()) == want).count(), 1, "{want:?}");
    }
    let fw = image::firmware(&compact).unwrap();
    assert!(fw.contains(&format!("BOARDS: [Desc; {}]", compact.len())));
    // a flash without an id belongs to the board released before there were ids, by its size
    assert!(fw.contains("WITHOUT_ID: Option<(usize, Option<usize>)> = None;"));
    let paper = Image::parse("s3-epaper").unwrap().boards(&all);
    let i = paper.iter().position(|b| b.station.id == "epaper-1in54-v2").unwrap();
    let old = image::firmware(&paper).unwrap();
    assert!(old.contains(&format!("WITHOUT_ID: Option<(usize, Option<usize>)> = Some(({i}, Some(8388608)));")), "{old}");
    let small = Board::parse(&text("zectrix-note4").replace("flash_mb = 16", "flash_mb = 8")).unwrap();
    let mut two = paper.clone();
    two.push(&small);
    assert!(image::firmware(&two).unwrap_err().contains("nothing tells the two apart"));
    // pins and peripherals as numbers: an MCLK-less codec on the second I2C bus's board
    assert!(fw.contains("i2c: I2cWires { port: 0, sda: 38, scl: 39, khz: 400 }, i2caux: I2cWires { port: 1, sda: 45, scl: 0, khz: 400 }"), "{fw}");
}

#[test]
fn an_esp32_image_takes_the_core2_without_an_id() {
    use boarddesc::image::{self, Image};
    let mut all = boards();
    let of = |all: &[(String, Board)], name: &str| image::firmware(&Image::parse(name).unwrap().boards(all));
    let fw = of(&all, "esp32-touch-rect").unwrap();
    // (in the order of the ids: core2-v10, core2-v11, core2-v13)
    assert!(fw.contains("BOARDS: [Desc; 3]") && fw.contains("WITHOUT_ID: Option<(usize, Option<usize>)> = Some((2, None));"), "{fw}");
    // the PDM microphone's clock is the speaker's word select
    assert!(fw.contains("audio: I2sWires { port: 1, mclk: 255, bclk: 12, ws: 0, dout: 2, din: 255 }, mic: I2sWires { port: 0, mclk: 255, bclk: 255, ws: 0, dout: 255, din: 34 }"), "{fw}");
    // one board of an image at most
    all.iter_mut().find(|(id, _)| id == "core2-v10").unwrap().1.station.without_id = true;
    assert!(of(&all, "esp32-touch-rect").unwrap_err().contains("a second board without an id"));
}
