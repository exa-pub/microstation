use dsi_panel::{
    init, send, sequence_len, timing, write_sequence, Cmd, Controller, Link, Panel, Timing,
    COLMOD_RGB565,
};
use testkit::{block_on, CountDelay};

fn panel(controller: Controller, lanes: u8, timing: Timing) -> &'static Panel {
    Box::leak(Box::new(Panel { controller, lanes, lane_mbps: 1000, madctl: 0, timing }))
}

fn seq(table: &'static [Cmd], p: &'static Panel) -> Vec<Cmd> {
    let mut v = vec![Cmd::new(0, &[]); sequence_len(p.controller, table)];
    assert_eq!(write_sequence(table, p, &mut v), v.len());
    v
}

fn codes(v: &[Cmd]) -> Vec<(u8, Vec<u8>)> {
    v.iter().map(|c| (c.cmd, c.data.to_vec())).collect()
}

#[test]
fn each_controller_sends_its_drivers_prefix_before_the_table() {
    let t = timing::EK79007_1024X600;
    let tail = Cmd::new(0xAA, &[1]);
    let table: &'static [Cmd] = Box::leak(Box::new([tail]));
    let pre = |c, lanes| {
        let v = seq(table, panel(c, lanes, t));
        assert_eq!(*v.last().unwrap(), tail, "the table comes last");
        codes(&v[..v.len() - 1])
    };
    assert_eq!(pre(Controller::Ek79007, 2), vec![(0xB2, vec![0x10])]);
    assert_eq!(pre(Controller::Ek79007, 4), vec![(0xB2, vec![0x00])]);
    assert_eq!(
        pre(Controller::Ili9881c, 2),
        vec![
            (0xFF, vec![0x98, 0x81, 0x01]),
            (0xB7, vec![0x03]),
            (0xFF, vec![0x98, 0x81, 0x00]),
            (0x11, vec![]),
            (0x36, vec![0x00]),
            (0x3A, vec![COLMOD_RGB565]),
        ]
    );
    assert_eq!(
        pre(Controller::Jd9365, 2),
        vec![(0xE0, vec![0]), (0x36, vec![0]), (0x3A, vec![0x55]), (0x80, vec![0x01])]
    );
    assert_eq!(
        pre(Controller::St7701, 2),
        vec![(0xFF, vec![0x77, 0x01, 0, 0, 0]), (0x36, vec![0]), (0x3A, vec![0x55])]
    );
    assert_eq!(
        pre(Controller::Hx8394, 2),
        vec![(0x11, vec![]), (0x36, vec![0]), (0x3A, vec![0x55]), (0xBA, vec![0x61])]
    );
    assert!(pre(Controller::St7102, 2).is_empty());
    // sleep out waits as the drivers do
    let v = seq(table, panel(Controller::Hx8394, 2, t));
    assert_eq!(v[0].ms, 120);
}

#[test]
fn every_table_wakes_the_glass() {
    // (sleep out, from the table or the prefix; the EK79007 shows the stream without DISPON)
    for (name, table, c) in [
        ("EK79007", init::EK79007, Controller::Ek79007),
        ("EK79007_FUNCTION_EV", init::EK79007_FUNCTION_EV, Controller::Ek79007),
        ("ILI9881C_TAB5", init::ILI9881C_TAB5, Controller::Ili9881c),
        ("ILI9881C_WAVESHARE_7", init::ILI9881C_WAVESHARE_7, Controller::Ili9881c),
        ("JD9365_WAVESHARE_10_1", init::JD9365_WAVESHARE_10_1, Controller::Jd9365),
        ("JD9365_WAVESHARE_8", init::JD9365_WAVESHARE_8, Controller::Jd9365),
        ("JD9365_WAVESHARE_3_4C", init::JD9365_WAVESHARE_3_4C, Controller::Jd9365),
        ("JD9365_WAVESHARE_4C", init::JD9365_WAVESHARE_4C, Controller::Jd9365),
        ("ST7701_WAVESHARE_4_3", init::ST7701_WAVESHARE_4_3, Controller::St7701),
        ("HX8394_WAVESHARE_5", init::HX8394_WAVESHARE_5, Controller::Hx8394),
        ("ST7102_COREP4X", init::ST7102_COREP4X, Controller::St7102),
    ] {
        let v = seq(table, panel(c, 2, timing::EK79007_1024X600));
        let slpout = v.iter().any(|c| c.cmd == 0x11 && c.data.len() <= 1 && c.ms >= 20);
        assert!(slpout, "{name}: no sleep out with its wait");
        if c != Controller::Ek79007 {
            let on = v.iter().rposition(|c| c.cmd == 0x29 && c.data.len() <= 1);
            assert!(on.is_some(), "{name}: no display on");
        }
        assert!(table.len() > 5, "{name}: a table");
    }
}

#[test]
fn the_tables_are_the_sources_byte_for_byte_at_their_ends() {
    // spot checks against the C sources
    assert_eq!(init::EK79007[0], Cmd::new(0x80, &[0x8B]));
    assert_eq!(*init::EK79007.last().unwrap(), Cmd::wait(0x11, &[], 120));
    // (the Function-EV's glass: the same and both scan directions reversed)
    let (turn, same) = init::EK79007_FUNCTION_EV.split_last().unwrap();
    assert_eq!((same, *turn), (init::EK79007, Cmd::new(0x36, &[0x03])));
    assert_eq!(init::HX8394_WAVESHARE_5[0], Cmd::new(0xB9, &[0xFF, 0x83, 0x94]));
    assert_eq!(*init::HX8394_WAVESHARE_5.last().unwrap(), Cmd::wait(0x29, &[], 80));
    assert_eq!(init::ST7102_COREP4X[0], Cmd::new(0x99, &[0x71, 0x02, 0xA2]));
    // (`0b11` in the source: both scan directions reversed)
    assert!(init::ST7102_COREP4X.contains(&Cmd::new(0x36, &[0x03])));
    assert_eq!(init::ILI9881C_TAB5[0].cmd, 0xFF);
    assert_eq!(init::ST7701_WAVESHARE_4_3[0], Cmd::new(0xFF, &[0x77, 0x01, 0x00, 0x00, 0x13]));
}

#[test]
fn timings_give_the_refresh_their_notes_say() {
    let hz = |t: Timing| (t.refresh_mhz() + 500) / 1000;
    assert_eq!(hz(timing::EK79007_1024X600), 60);
    assert_eq!(hz(timing::ILI9881C_TAB5), 48);
    assert_eq!(hz(timing::ILI9881C_WAVESHARE_7), 58);
    assert_eq!(hz(timing::JD9365_800X1280), 69);
    assert_eq!(hz(timing::JD9365_NANO_10_1), 69);
    assert_eq!(hz(timing::JD9365_800X800), 62);
    assert_eq!(hz(timing::JD9365_720X720), 76);
    assert_eq!(hz(timing::ST7701_480X800), 60);
    assert_eq!(hz(timing::HX8394_720X1280), 55);
    assert_eq!(hz(timing::ST7102_480X480), 62);
    assert_eq!(timing::JD9365_800X1280.frame_bytes(), 800 * 1280 * 2);
    // a 800 x 1280 picture at 69 Hz reads about 140 MB/s of PSRAM
    let r = timing::JD9365_800X1280.read_bytes_per_s();
    assert!((139_000_000..142_000_000).contains(&r), "{r}");
}

#[test]
fn two_lanes_carry_each_known_stream_at_its_sources_rate() {
    for (t, mbps) in [
        (timing::EK79007_1024X600, 900),
        (timing::ILI9881C_TAB5, 1000),
        (timing::ILI9881C_WAVESHARE_7, 1000),
        (timing::JD9365_800X1280, 1500),
        (timing::JD9365_800X800, 1500),
        (timing::ST7701_480X800, 500),
        (timing::HX8394_720X1280, 700),
        (timing::ST7102_480X480, 600),
    ] {
        let p = Panel { controller: Controller::Jd9365, lanes: 2, lane_mbps: mbps, madctl: 0, timing: t };
        assert!(p.lanes_carry_stream(), "{t:?} at {mbps}");
    }
    let slow = Panel {
        controller: Controller::Jd9365,
        lanes: 1,
        lane_mbps: 500,
        madctl: 0,
        timing: timing::JD9365_800X1280,
    };
    assert!(!slow.lanes_carry_stream());
}

#[derive(Default)]
struct Rec {
    sent: Vec<(u8, Vec<u8>)>,
    fail_at: Option<usize>,
}
impl Link for Rec {
    type Error = usize;
    fn write(&mut self, cmd: u8, data: &[u8]) -> Result<(), usize> {
        if self.fail_at == Some(self.sent.len()) {
            return Err(self.sent.len());
        }
        self.sent.push((cmd, data.to_vec()));
        Ok(())
    }
}

#[test]
fn send_writes_each_command_and_waits_its_time() {
    static P: Panel = Panel {
        controller: Controller::Hx8394,
        lanes: 2,
        lane_mbps: 700,
        madctl: 0,
        timing: timing::HX8394_720X1280,
    };
    static SEQ: [Cmd; sequence_len(Controller::Hx8394, init::HX8394_WAVESHARE_5)] =
        dsi_panel::sequence(init::HX8394_WAVESHARE_5, &P);
    let mut link = Rec::default();
    let mut d = CountDelay::default();
    block_on(send(&mut link, &SEQ, &mut d)).unwrap();
    assert_eq!(link.sent.len(), SEQ.len());
    assert_eq!(link.sent[3], (0xBA, vec![0x61]));
    let waits: u64 = SEQ.iter().map(|c| c.ms as u64).sum();
    assert_eq!(d.total_ms(), waits);
    // a failed write stops the set-up
    let mut link = Rec { fail_at: Some(2), ..Default::default() };
    assert_eq!(block_on(send(&mut link, &SEQ, &mut d)), Err(2));
}
