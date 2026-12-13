//! The bytes on the panel's bus, compared with a transcription of the vendor's driver.
//!
//! Reference: `02_Example/ESP-IDF/V2/11_FactoryProgram/components/port_bsp/port_display.cpp` of
//! `github.com/waveshareteam/ESP32-S3-ePaper-1.54` at commit `16ab0e8` (the functions are
//! quoted by name and line). Where this crate deliberately differs (D1–D3 in
//! `src/epd/ssd1681.rs`), the test states the difference as an explicit edit of the vendor's
//! sequence, so the vendor's bytes stay visible.

mod common;

use epaper_1in54_v2_bsp::convert::{pack_window, Mono, Rotation, Window};
use epaper_1in54_v2_bsp::epd::lut::{LUT_FULL, LUT_PARTIAL};
use epaper_1in54_v2_bsp::epd::{Error, Ram, Ssd1681, Stage, Timeouts};
use common::Step::{self, Cmd, Delay, Rst, WaitBusy};
use common::{block_on, Frame, Sim, BLACK, WHITE};

type Epd =
    Ssd1681<common::SimSpi, common::SimDc, common::SimRst, common::SimBusy, common::SimDelay>;

fn epd(sim: &Sim) -> Epd {
    Ssd1681::new(
        sim.spi(),
        sim.dc(),
        sim.rst(),
        sim.busy(),
        sim.delay(),
        Timeouts::DEFAULT,
    )
}

// ---- the vendor's code, transcribed ----------------------------------------------------------

/// The reset pulse at the top of `EPD_Init` (lines 210–215) and `EPD_Init_Partial` (268–273).
fn vendor_reset() -> Vec<Step> {
    vec![
        Rst(true),
        Delay(50),
        Rst(false),
        Delay(20),
        Rst(true),
        Delay(50),
    ]
}

/// `EPD_SetLut` (lines 175–193).
fn vendor_set_lut(lut: &[u8; 159]) -> Vec<Step> {
    vec![
        Cmd(0x32, lut[..153].to_vec()),
        WaitBusy,
        Cmd(0x3F, vec![lut[153]]),
        Cmd(0x03, vec![lut[154]]),
        Cmd(0x04, vec![lut[155], lut[156], lut[157]]),
        Cmd(0x2C, vec![lut[158]]),
    ]
}

/// `EPD_Init` (lines 209–245).
fn vendor_init() -> Vec<Step> {
    let mut s = vendor_reset();
    s.extend([
        WaitBusy,                          // 217
        Cmd(0x12, vec![]),                 // 218 SWRESET
        WaitBusy,                          // 219
        Cmd(0x01, vec![0xC7, 0x00, 0x01]), // 221-224 driver output control
        Cmd(0x11, vec![0x01]),             // 226-227 data entry mode
        // 229 EPD_SetWindows(0, EPD_WIDTH-1, EPD_HEIGHT-1, 0): Xstart 0, Ystart 199, Xend 199, Yend 0
        Cmd(0x44, vec![0x00, 0x18]),             // 154-156: X >> 3
        Cmd(0x45, vec![0xC7, 0x00, 0x00, 0x00]), // 158-162
        Cmd(0x3C, vec![0x01]),                   // 231-232 border waveform
        Cmd(0x18, vec![0x80]),                   // 234-235 internal temperature sensor
        Cmd(0x22, vec![0xB1]),                   // 237-238 load temperature and waveform
        Cmd(0x20, vec![]),                       // 239
        // 241 EPD_SetCursor(0, EPD_HEIGHT-1)
        Cmd(0x4E, vec![0x00]),       // 167-168
        Cmd(0x4F, vec![0xC7, 0x00]), // 170-172
        WaitBusy,                    // 242
    ]);
    s.extend(vendor_set_lut(&LUT_FULL)); // 244
    s
}

/// `EPD_Init_Partial` (lines 267–298).
fn vendor_init_partial() -> Vec<Step> {
    let mut s = vendor_reset();
    s.push(WaitBusy); // 275
    s.extend(vendor_set_lut(&LUT_PARTIAL)); // 277
    s.extend([
        // 279-289
        Cmd(
            0x37,
            vec![0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00],
        ),
        Cmd(0x3C, vec![0x80]), // 291-292
        Cmd(0x22, vec![0xC0]), // 294-295
        Cmd(0x20, vec![]),     // 296
        WaitBusy,              // 297
    ]);
    s
}

/// `EPD_DisplayPartBaseImage` (lines 258–265) with `EPD_TurnOnDisplay` (195–200).
fn vendor_base_image(buffer: &[u8]) -> Vec<Step> {
    vec![
        Cmd(0x24, buffer.to_vec()),
        Cmd(0x26, buffer.to_vec()),
        Cmd(0x22, vec![0xC7]),
        Cmd(0x20, vec![]),
        WaitBusy,
    ]
}

/// `EPD_DisplayPart` (lines 300–305) with `EPD_TurnOnDisplayPart` (202–207).
fn vendor_display_part(buffer: &[u8]) -> Vec<Step> {
    vec![
        Cmd(0x24, buffer.to_vec()),
        Cmd(0x22, vec![0xCF]),
        Cmd(0x20, vec![]),
        WaitBusy,
    ]
}

// ---- the documented differences, as edits of the vendor's sequence ------------------------------

/// D1 (one RAM orientation for both modes) and D2 (wait for BUSY before the next command).
fn apply_d1_d2(vendor: Vec<Step>) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    let mut held: Vec<Step> = Vec::new();
    for step in vendor {
        let step = match step {
            // D1: normal gate scan instead of reversed
            Cmd(0x01, d) if d == [0xC7, 0x00, 0x01] => Cmd(0x01, vec![0xC7, 0x00, 0x00]),
            // D1: Y increments instead of decrements
            Cmd(0x11, d) if d == [0x01] => Cmd(0x11, vec![0x03]),
            // D1: rows 0..199 instead of 199..0
            Cmd(0x45, d) if d == [0xC7, 0x00, 0x00, 0x00] => {
                Cmd(0x45, vec![0x00, 0x00, 0xC7, 0x00])
            }
            // D1: the address counter starts at row 0 instead of 199
            Cmd(0x4F, d) if d == [0xC7, 0x00] => Cmd(0x4F, vec![0x00, 0x00]),
            other => other,
        };
        match step {
            // D2: the two counter commands the vendor sends between master activation and
            // read_busy() move behind the wait
            Cmd(0x4E, _) | Cmd(0x4F, _) => held.push(step),
            WaitBusy => {
                out.push(WaitBusy);
                out.append(&mut held);
            }
            other => {
                assert!(held.is_empty(), "D2 only moves commands across a BUSY wait");
                out.push(other);
            }
        }
    }
    out
}

/// D3: this crate selects the RAM window before every RAM write; the vendor does not.
fn without_window_commands(steps: Vec<Step>) -> Vec<Step> {
    steps
        .into_iter()
        .filter(|s| !matches!(s, Cmd(0x44 | 0x45 | 0x4E | 0x4F, _)))
        .collect()
}

fn full_window_commands() -> Vec<Step> {
    vec![
        Cmd(0x44, vec![0x00, 0x18]),
        Cmd(0x45, vec![0x00, 0x00, 0xC7, 0x00]),
        Cmd(0x4E, vec![0x00]),
        Cmd(0x4F, vec![0x00, 0x00]),
    ]
}

fn test_frame() -> Frame {
    let mut f = Frame::filled(WHITE);
    f.fill_rect(0, 0, 200, 3, BLACK); // a bar at the top: tells top from bottom
    f.fill_rect(0, 0, 5, 120, BLACK); // and a bar at the left: tells left from right
    f.fill_rect(60, 80, 50, 20, BLACK);
    f
}

// ---- tests ----------------------------------------------------------------------------------------

#[test]
fn init_full_is_the_vendor_init_with_d1_and_d2() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(e.init_full()).unwrap();
    assert_eq!(sim.steps(), apply_d1_d2(vendor_init()));
    sim.assert_clean();
    // the vendor's own order sends two commands while BUSY is high; the model notices
    let s = sim.0.borrow();
    assert_eq!(s.border, 0x01);
    assert_eq!(s.temp_sensor, 0x80);
}

#[test]
fn the_vendor_init_is_only_changed_where_documented() {
    // The edits D1/D2 touch exactly four parameter blocks and one ordering.
    let v = vendor_init();
    let m = apply_d1_d2(vendor_init());
    assert_eq!(v.len(), m.len());
    let changed: Vec<_> = v.iter().zip(&m).filter(|(a, b)| a != b).collect();
    // 0x01, 0x11, 0x45 changed in place; 0x4E, 0x4F and the wait rotated (3 positions)
    assert_eq!(changed.len(), 6, "{changed:#?}");
}

#[test]
fn init_partial_is_the_vendor_sequence_exactly() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(e.init_partial(true)).unwrap();
    assert_eq!(sim.steps(), vendor_init_partial());
    sim.assert_clean();
    assert!(sim.0.borrow().ping_pong_enabled());
    assert!(sim.0.borrow().analog_on());
    assert_eq!(sim.0.borrow().border, 0x80);
}

#[test]
fn init_partial_without_ping_pong_differs_only_in_the_option_byte() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(e.init_partial(false)).unwrap();
    let mut want = vendor_init_partial();
    for s in &mut want {
        if let Cmd(0x37, d) = s {
            d[5] = 0x00;
        }
    }
    assert_eq!(sim.steps(), want);
    assert!(!sim.0.borrow().ping_pong_enabled());
}

#[test]
fn waveform_registers_receive_the_table_tails() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(e.init_full()).unwrap();
    {
        let s = sim.0.borrow();
        assert_eq!(s.lut_tail[&0x3F], [0x22]);
        assert_eq!(s.lut_tail[&0x03], [0x17]);
        assert_eq!(s.lut_tail[&0x04], [0x41, 0x00, 0x32]);
        assert_eq!(s.lut_tail[&0x2C], [0x20]);
    }
    block_on(e.init_partial(true)).unwrap();
    let s = sim.0.borrow();
    assert_eq!(s.lut_tail[&0x3F], [0x02]);
    assert_eq!(s.lut_tail[&0x03], [0x17]);
    assert_eq!(s.lut_tail[&0x04], [0x41, 0xB0, 0x32]);
    assert_eq!(s.lut_tail[&0x2C], [0x28]);
}

#[test]
fn base_image_is_the_vendor_sequence_plus_window_selection() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    let frame = test_frame();
    let bits = frame.expected(Rotation::R0, Mono::UI);
    block_on(async {
        e.init_full().await.unwrap();
        sim.take_log();
        for ram in [Ram::New, Ram::Old] {
            e.write_ram(ram, Window::FULL, |py, out| {
                out.copy_from_slice(&bits[py as usize * 25..py as usize * 25 + 25])
            })
            .await
            .unwrap();
        }
        e.update_full().await.unwrap();
    });
    let steps = sim.steps();
    // D3: window and counter before each plane
    let mut want = full_window_commands();
    want.push(Cmd(0x24, bits.clone()));
    want.extend(full_window_commands());
    want.push(Cmd(0x26, bits.clone()));
    want.extend([Cmd(0x22, vec![0xC7]), Cmd(0x20, vec![]), WaitBusy]);
    assert_eq!(steps, want);
    // and without them it is the vendor's EPD_DisplayPartBaseImage
    assert_eq!(without_window_commands(steps), vendor_base_image(&bits));
    sim.assert_clean();
    // the glass shows the picture the right way up
    assert_eq!(sim.glass_bytes(), bits);
}

#[test]
fn partial_update_is_the_vendor_sequence_plus_window_selection() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    let mut frame = test_frame();
    let base = frame.expected(Rotation::R0, Mono::UI);
    frame.fill_rect(120, 120, 40, 40, BLACK);
    let next = frame.expected(Rotation::R0, Mono::UI);
    block_on(async {
        e.init_full().await.unwrap();
        for ram in [Ram::New, Ram::Old] {
            e.write_ram(ram, Window::FULL, |py, out| {
                out.copy_from_slice(&base[py as usize * 25..py as usize * 25 + 25])
            })
            .await
            .unwrap();
        }
        e.update_full().await.unwrap();
        e.init_partial(true).await.unwrap();
        sim.take_log();
        e.write_ram(Ram::New, Window::FULL, |py, out| {
            out.copy_from_slice(&next[py as usize * 25..py as usize * 25 + 25])
        })
        .await
        .unwrap();
        e.update_partial(false).await.unwrap();
    });
    let steps = sim.steps();
    assert_eq!(
        without_window_commands(steps.clone()),
        vendor_display_part(&next)
    );
    assert_eq!(&steps[..4], &full_window_commands()[..]);
    sim.assert_clean();
    assert_eq!(sim.glass_bytes(), next);
    // only the changed square was driven
    let u = *sim.updates().last().unwrap();
    assert_eq!(u.kind, common::UpdateKind::Partial);
    assert_eq!(u.driven, 40 * 40);
}

#[test]
fn window_commands_address_bytes_and_rows() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    let w = Window {
        xb0: 3,
        xb1: 7,
        y0: 150,
        y1: 199,
    };
    block_on(async {
        e.init_partial(true).await.unwrap();
        sim.take_log();
        e.write_ram(Ram::New, w, |py, out| out.fill(py as u8))
            .await
            .unwrap();
    });
    let steps = sim.steps();
    assert_eq!(steps[0], Cmd(0x44, vec![3, 7]));
    assert_eq!(steps[1], Cmd(0x45, vec![150, 0, 199, 0]));
    assert_eq!(steps[2], Cmd(0x4E, vec![3]));
    assert_eq!(steps[3], Cmd(0x4F, vec![150, 0]));
    let Cmd(0x24, data) = &steps[4] else {
        panic!("{:?}", steps[4])
    };
    assert_eq!(data.len(), 5 * 50);
    // rows arrive top to bottom, five bytes each
    for (r, row) in data.chunks(5).enumerate() {
        assert!(row.iter().all(|b| *b == (150 + r) as u8));
    }
    assert_eq!(steps.len(), 5);
    sim.assert_clean();
}

#[test]
fn ram_data_goes_out_in_strips_of_whole_rows() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(async {
        e.init_partial(true).await.unwrap();
        sim.take_log();
        sim.0.borrow_mut().spi_transactions = 0;
        e.write_ram(Ram::New, Window::FULL, |_, out| out.fill(0xFF))
            .await
            .unwrap();
    });
    let log = sim.take_log();
    let chunks: Vec<usize> = log
        .iter()
        .filter_map(|e| match e {
            common::Ev::Data(d) if d.len() > 4 => Some(d.len()),
            _ => None,
        })
        .collect();
    // 200 rows of 25 bytes in strips of 10 rows
    assert_eq!(chunks, vec![250; 20]);
    // a narrow window packs more rows into a strip, never splitting a row
    let w = Window {
        xb0: 0,
        xb1: 6,
        y0: 0,
        y1: 99,
    };
    block_on(e.write_ram(Ram::New, w, |_, out| out.fill(0))).unwrap();
    let log = sim.take_log();
    let chunks: Vec<usize> = log
        .iter()
        .filter_map(|e| match e {
            common::Ev::Data(d) if d.len() > 4 => Some(d.len()),
            _ => None,
        })
        .collect();
    assert_eq!(chunks.iter().sum::<usize>(), 700);
    assert!(chunks.iter().all(|c| c % 7 == 0 && *c <= 250));
    assert_eq!(chunks[0], 245);
}

#[test]
fn deep_sleep_is_the_data_sheet_sequence_and_reset_wakes() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(e.init_full()).unwrap();
    sim.take_log();
    block_on(e.deep_sleep()).unwrap();
    // EPD_1IN54_V2_Sleep: 0x10, 0x01, 100 ms (after making sure the chip is idle)
    assert_eq!(
        sim.steps(),
        vec![WaitBusy, Cmd(0x10, vec![0x01]), Delay(100)]
    );
    assert!(sim.0.borrow().asleep());
    // BUSY stays high in deep sleep (data sheet p. 20)
    assert!(e.is_busy().unwrap());
    // a reset (part of every init) wakes it
    block_on(e.init_partial(true)).unwrap();
    assert!(!sim.0.borrow().asleep());
    sim.assert_clean();
}

#[test]
fn stay_on_update_and_power_off_bytes() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(async {
        e.init_partial(true).await.unwrap();
        e.write_ram(Ram::New, Window::FULL, |_, o| o.fill(0xFF))
            .await
            .unwrap();
        sim.take_log();
        e.update_partial(true).await.unwrap();
    });
    assert_eq!(
        sim.steps(),
        vec![Cmd(0x22, vec![0xCC]), Cmd(0x20, vec![]), WaitBusy]
    );
    assert!(sim.0.borrow().analog_on());
    block_on(e.power_off()).unwrap();
    assert_eq!(
        sim.steps(),
        vec![Cmd(0x22, vec![0x03]), Cmd(0x20, vec![]), WaitBusy]
    );
    assert!(!sim.0.borrow().analog_on());
    sim.assert_clean();
}

#[test]
fn a_panel_that_never_releases_busy_times_out() {
    let sim = Sim::new();
    sim.0.borrow_mut().stuck_busy = true;
    let mut e = epd(&sim);
    let t0 = sim.now_ms();
    assert_eq!(
        block_on(e.init_full()),
        Err(Error::BusyTimeout(Stage::Reset))
    );
    // reset pulse (120 ms) + the short time-out (1 s), not forever
    let took = sim.now_ms() - t0;
    assert!((1_120..1_200).contains(&took), "{took}");
    assert_eq!(e.waited_ms(), took);
    // nothing was sent to a busy controller
    assert!(sim
        .take_log()
        .iter()
        .all(|e| !matches!(e, common::Ev::Cmd(_) | common::Ev::Data(_))));
}

#[test]
fn a_refresh_that_hangs_times_out_in_its_own_stage() {
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(async {
        e.init_full().await.unwrap();
        e.write_ram(Ram::New, Window::FULL, |_, o| o.fill(0xFF))
            .await
            .unwrap();
        e.write_ram(Ram::Old, Window::FULL, |_, o| o.fill(0xFF))
            .await
            .unwrap();
    });
    sim.0.borrow_mut().timing.frame_ms = 1_000; // a 74 s "refresh"
    let t0 = sim.now_ms();
    assert_eq!(
        block_on(e.update_full()),
        Err(Error::BusyTimeout(Stage::FullRefresh))
    );
    let took = sim.now_ms() - t0;
    assert!((10_000..10_050).contains(&took), "{took}");
}

#[test]
fn an_unpowered_panel_reads_busy_and_is_reported() {
    let sim = Sim::new();
    sim.0.borrow_mut().set_power(false);
    let mut e = epd(&sim);
    assert_eq!(
        block_on(e.init_partial(true)),
        Err(Error::BusyTimeout(Stage::Reset))
    );
}

#[test]
fn spi_errors_surface() {
    let sim = Sim::new();
    sim.0.borrow_mut().fail_spi_after = Some(3);
    let mut e = epd(&sim);
    assert_eq!(block_on(e.init_full()), Err(Error::Spi(common::BusFault)));
}

#[test]
fn full_refresh_and_partial_refresh_use_their_own_waveforms() {
    // The model refuses an update with the wrong table loaded.
    let sim = Sim::new();
    let mut e = epd(&sim);
    block_on(async {
        e.init_full().await.unwrap();
        e.write_ram(Ram::New, Window::FULL, |_, o| o.fill(0xFF))
            .await
            .unwrap();
        e.update_partial(false).await.unwrap(); // wrong on purpose
    });
    assert!(sim.violations()[0].contains("wrong waveform"));
}

#[test]
fn conversion_feeds_the_driver_row_by_row() {
    // write_ram + pack_row put the same bytes on the bus as a whole-frame conversion
    let sim = Sim::new();
    let mut e = epd(&sim);
    let frame = test_frame();
    let view = frame.view();
    let w = Window {
        xb0: 2,
        xb1: 20,
        y0: 70,
        y1: 110,
    };
    block_on(async {
        e.init_partial(true).await.unwrap();
        sim.take_log();
        e.write_ram(Ram::New, w, |py, out| {
            epaper_1in54_v2_bsp::convert::pack_row(
                &view,
                Rotation::R0,
                Mono::Bayer4,
                py,
                w.xb0 as usize,
                out,
            )
        })
        .await
        .unwrap();
    });
    let steps = sim.steps();
    let Cmd(0x24, data) = &steps[4] else { panic!() };
    let mut want = vec![0u8; w.bytes()];
    pack_window(&view, Rotation::R0, Mono::Bayer4, w, &mut want);
    assert_eq!(data, &want);
}

// ---- the vendor's bytes replayed verbatim against the model -----------------------------------

/// Execute a transcription as it stands (no driver involved).
fn replay(sim: &Sim, steps: &[Step]) {
    use embedded_hal::digital::{InputPin, OutputPin};
    use embedded_hal_async::delay::DelayNs;
    use embedded_hal_async::spi::SpiDevice;
    let (mut spi, mut dc, mut rst, mut busy, mut delay) =
        (sim.spi(), sim.dc(), sim.rst(), sim.busy(), sim.delay());
    block_on(async {
        for step in steps {
            match step {
                Rst(true) => rst.set_high().unwrap(),
                Rst(false) => rst.set_low().unwrap(),
                Delay(ms) => delay.delay_ms(*ms).await,
                WaitBusy => {
                    let mut guard = 0;
                    while busy.is_high().unwrap() {
                        delay.delay_ms(5).await; // port_display.cpp:61
                        guard += 1;
                        assert!(guard < 10_000, "BUSY never released");
                    }
                }
                Cmd(c, data) => {
                    dc.set_low().unwrap();
                    spi.write(&[*c]).await.unwrap();
                    if !data.is_empty() {
                        dc.set_high().unwrap();
                        spi.write(data).await.unwrap();
                    }
                }
            }
        }
    });
}

#[test]
fn vendor_orientation_and_ours_show_a_buffer_the_same_way_up() {
    // EPD_Init + EPD_DisplayPartBaseImage, byte for byte, with a picture that is not symmetric.
    let bits = test_frame().expected(Rotation::R0, Mono::UI);
    let vendor = Sim::new();
    replay(&vendor, &vendor_init());
    replay(&vendor, &vendor_base_image(&bits));
    // reversed scan + decrementing rows from 199 (vendor) == normal scan + incrementing rows
    // from 0 (this crate): buffer row 0 ends up on gate line 0 either way
    assert_eq!(vendor.glass_bytes(), bits);

    // D2: the vendor's order sends the two address-counter commands while BUSY is still high
    // after master activation; the model flags exactly those two.
    let v = vendor.violations();
    assert_eq!(v.len(), 4, "{v:#?}");
    assert!(v.iter().all(|m| m.contains("while BUSY")), "{v:#?}");
    assert!(
        v[0].contains("command 0x4E") && v[2].contains("command 0x4F"),
        "{v:#?}"
    );
}

#[test]
fn why_d1_the_vendor_flow_leaves_the_old_plane_upside_down() {
    // In the vendor's flow the base image is written with rows counted down from 199 under a
    // reversed scan, and partial updates are then written with rows counted up from 0 under a
    // normal scan (the hardware reset in EPD_Init_Partial restores the power-on values). The
    // glass is right both times, but the "old" plane that the first partial update compares
    // against holds the base image upside down. With the vendor's blank base image that is
    // invisible. With a real picture, a partial update that changes nothing drives pixels.
    let bits = test_frame().expected(Rotation::R0, Mono::UI);
    let vendor = Sim::new();
    replay(&vendor, &vendor_init());
    replay(&vendor, &vendor_base_image(&bits));
    replay(&vendor, &vendor_init_partial());
    replay(&vendor, &vendor_display_part(&bits)); // the same picture again
    let u = *vendor.updates().last().unwrap();
    assert_eq!(u.kind, common::UpdateKind::Partial);
    assert!(u.driven > 1_000, "driven {}", u.driven);

    // The same three steps through this crate's sequences: nothing is driven when nothing
    // changed.
    let ours = Sim::new();
    let mut e = epd(&ours);
    block_on(async {
        e.init_full().await.unwrap();
        for ram in [Ram::New, Ram::Old] {
            e.write_ram(ram, Window::FULL, |py, out| {
                out.copy_from_slice(&bits[py as usize * 25..py as usize * 25 + 25])
            })
            .await
            .unwrap();
        }
        e.update_full().await.unwrap();
        e.init_partial(true).await.unwrap();
        e.write_ram(Ram::New, Window::FULL, |py, out| {
            out.copy_from_slice(&bits[py as usize * 25..py as usize * 25 + 25])
        })
        .await
        .unwrap();
        e.update_partial(false).await.unwrap();
    });
    assert_eq!(ours.updates().last().unwrap().driven, 0);
    assert_eq!(ours.glass_bytes(), bits);
    ours.assert_clean();
}

#[test]
fn why_d1_a_missed_pixel_in_the_vendor_flow() {
    // The concrete failure D1 prevents, in the model: base image with a black bar at the top;
    // first partial update adds a black bar at the bottom. In the vendor's flow the old plane
    // (upside down) already has black at the bottom, so the controller sees "no change" there
    // and does not drive the new bar: it stays white on the glass.
    let mut frame = Frame::filled(WHITE);
    frame.fill_rect(0, 0, 200, 3, BLACK);
    let base = frame.expected(Rotation::R0, Mono::UI);
    frame.fill_rect(0, 197, 200, 3, BLACK);
    let next = frame.expected(Rotation::R0, Mono::UI);

    let vendor = Sim::new();
    replay(&vendor, &vendor_init());
    replay(&vendor, &vendor_base_image(&base));
    replay(&vendor, &vendor_init_partial());
    replay(&vendor, &vendor_display_part(&next));
    assert_ne!(
        vendor.glass_bytes(),
        next,
        "the model shows the missing bar"
    );
    assert_eq!(vendor.glass_bytes(), base, "nothing was drawn at all");

    let ours = Sim::new();
    let mut e = epd(&ours);
    block_on(async {
        e.init_full().await.unwrap();
        for ram in [Ram::New, Ram::Old] {
            e.write_ram(ram, Window::FULL, |py, out| {
                out.copy_from_slice(&base[py as usize * 25..py as usize * 25 + 25])
            })
            .await
            .unwrap();
        }
        e.update_full().await.unwrap();
        e.init_partial(true).await.unwrap();
        e.write_ram(Ram::New, Window::FULL, |py, out| {
            out.copy_from_slice(&next[py as usize * 25..py as usize * 25 + 25])
        })
        .await
        .unwrap();
        e.update_partial(false).await.unwrap();
    });
    assert_eq!(ours.glass_bytes(), next);
}
