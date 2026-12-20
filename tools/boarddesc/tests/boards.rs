//! The repository's descriptors, and what the checks refuse.
use std::path::Path;

use boarddesc::Board;

fn boards() -> Vec<(String, Board)> {
    boarddesc::all(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards")).unwrap()
}

#[test]
fn every_board_reads_and_writes_out() {
    let all = boards();
    let ids: Vec<&str> = all.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["core2-v13", "epaper-1in54-v2", "p4-function-ev-v16"]);
    for (id, b) in &all {
        let fw = b.firmware().unwrap();
        assert!(fw.contains(&format!("id: {id:?}")), "{id}");
        assert!(b.cfgs().unwrap().iter().any(|(k, _)| *k == "ui_profile"));
    }
}

#[test]
fn caps_and_choices_follow_the_wiring() {
    let all = boards();
    let (core2, paper) = (&all[0].1, &all[1].1);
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
    assert!(
        fw.contains(
            "PowerOp::Gpio(4, false),\n    PowerOp::DelayMs(20),\n    PowerOp::Gpio(4, true)"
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
    assert!(fw.contains("($p:ident, key_power) => { $p.GPIO18 }"));
}

#[test]
fn a_board_without_a_screen_has_no_ui_profile() {
    let all = boards();
    let p4 = &all[2].1;
    assert_eq!(p4.ui_profile().unwrap(), "none");
    let c = p4.caps("p");
    for want in ["chip: \"ESP32-P4\"", "width: 0", "psram_bytes: 33554432", "mic: false"] {
        assert!(c.contains(want), "p4: {want}\n{c}");
    }
    assert!(p4.firmware().unwrap().contains("($p:ident, uart) => { $p.UART0 }"));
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
    assert!(err("addr = 0x51", "addr = 0x18").contains("both at 0x18"));
    assert!(err("supply = \"epd_supply\"", "supply = \"nowhere\"").contains("no line"));
    assert!(err("chip = \"shtc3\"", "chip = \"xyz\"").contains("unknown chip"));
    assert!(err("bus = \"spi\"", "bus = \"spi9\"").contains("no bus"));
    assert!(err("[station]", "[station]\ncolour = 1").contains("unknown field"));
    assert!(err("color = \"mono\"", "color = \"rgb565\"").contains("no UI profile"));
    assert!(paper_with("pull = \"up\" },", "pull = \"up\" },").is_ok());
}

#[test]
fn an_input_only_pin_is_not_driven() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards/core2-v13/board.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let e = Board::parse(&text.replacen("cs = 5", "cs = 36", 1))
        .err()
        .unwrap();
    assert!(e.contains("input only"), "{e}");
    let e = Board::parse(&text.replacen("0 = [\"i2s_mic.clk\", \"i2s_spk.ws\"]", "", 1))
        .err()
        .unwrap();
    assert!(e.contains("GPIO0 used by"), "{e}");
}
