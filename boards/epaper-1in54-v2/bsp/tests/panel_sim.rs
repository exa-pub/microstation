//! `Panel` against the simulated controller: does the glass show the frame after every flush,
//! whatever the dirty rectangles, the rotation, the "old plane" strategy and the reading of the
//! controller's ping-pong option?

mod common;

use epaper_1in54_v2_bsp::convert::{Mono, Rotation, Window};
use epaper_1in54_v2_bsp::epd::{Error, Stage};
use epaper_1in54_v2_bsp::panel::{OldRam, Panel, PanelConfig, PanelError, PartialPower};
use epaper_1in54_v2_bsp::policy::{IdleAction, PolicyConfig, RefreshKind};
use epaper_1in54_v2_bsp::{BeBytes, FlushReport};
use common::{block_on, Frame, PingPong, Rng, Sim, UpdateKind, BLACK, WHITE};

type P = Panel<common::SimSpi, common::SimDc, common::SimRst, common::SimBusy, common::SimDelay>;

fn panel(sim: &Sim, cfg: PanelConfig) -> P {
    Panel::new(sim.spi(), sim.dc(), sim.rst(), sim.busy(), sim.delay(), cfg)
}

fn flush(p: &mut P, sim: &Sim, f: &Frame, dirty: &[(i32, i32, i32, i32)]) -> FlushReport {
    block_on(p.flush(&f.view(), dirty.iter().copied(), sim.now_ms())).unwrap()
}

fn diff_bits(a: &[u8], b: &[u8]) -> u32 {
    a.iter().zip(b).map(|(x, y)| (x ^ y).count_ones()).sum()
}

const GREY: u16 = 0x8410;

/// Random drawing, random dirty lists; after every flush the glass must equal the frame, and a
/// partial update must have driven exactly the pixels that changed (which proves that the
/// controller's "old" plane always equalled the glass).
fn random_walk(pp: PingPong, old_ram: OldRam, rotation: Rotation, mono: Mono, seed: u64) {
    let sim = Sim::with_ping_pong(pp);
    let cfg = PanelConfig {
        rotation,
        mono,
        old_ram,
        policy: PolicyConfig {
            min_partial_gap_ms: 0,
            full_after_partials: 7,
            ..PolicyConfig::DEFAULT
        },
        ..PanelConfig::default()
    };
    let mut p = panel(&sim, cfg);
    let mut rng = Rng(seed);
    let mut frame = Frame::filled(WHITE);
    frame.fill_rect(10, 10, 60, 30, BLACK);
    let mut shown = sim.glass_bytes();
    let (mut fulls, mut partials) = (0, 0);
    for step in 0..60 {
        let n = 1 + rng.below(3) as usize;
        let mut dirty = Vec::new();
        for _ in 0..n {
            let (w, h) = (1 + rng.below(90) as i32, 1 + rng.below(70) as i32);
            let (x, y) = (rng.below(230) as i32 - 20, rng.below(230) as i32 - 20);
            let c = [BLACK, WHITE, GREY, 0x39E7, 0xC618][rng.below(5) as usize];
            frame.fill_rect(x, y, w, h, c);
            dirty.push((x, y, w, h));
        }
        let before = sim.updates().len();
        let rep = flush(&mut p, &sim, &frame, &dirty);
        let want = frame.expected(rotation, mono);
        assert_eq!(
            sim.glass_bytes(),
            want,
            "step {step}: glass differs from the frame ({pp:?}, {old_ram:?}, {rotation:?})"
        );
        match rep.kind {
            Some(RefreshKind::Full) => fulls += 1,
            Some(RefreshKind::Partial) => {
                partials += 1;
                let u = sim.updates()[before];
                assert_eq!(u.kind, UpdateKind::Partial);
                assert_eq!(
                    u.driven,
                    diff_bits(&shown, &want),
                    "step {step}: the old plane was not what is on the glass"
                );
            }
            None => assert_eq!(shown, want, "step {step}: nothing visible was dirty"),
        }
        shown = want;
        sim.advance_ms(rng.below(2_000));
    }
    sim.assert_clean();
    assert!(
        fulls >= 6 && partials >= 30,
        "{fulls} full, {partials} partial"
    );
}

#[test]
fn glass_follows_the_frame_ping_pong_swap() {
    random_walk(PingPong::Swap, OldRam::PingPong, Rotation::R0, Mono::UI, 1);
    random_walk(
        PingPong::Swap,
        OldRam::PingPong,
        Rotation::R90,
        Mono::Bayer4,
        2,
    );
}

#[test]
fn glass_follows_the_frame_ping_pong_swap_with_reset_restoring_roles() {
    random_walk(
        PingPong::SwapResetRestores,
        OldRam::PingPong,
        Rotation::R0,
        Mono::UI,
        3,
    );
    random_walk(
        PingPong::SwapResetRestores,
        OldRam::PingPong,
        Rotation::R270,
        Mono::Bayer8,
        4,
    );
}

#[test]
fn glass_follows_the_frame_ping_pong_copy() {
    random_walk(PingPong::Copy, OldRam::PingPong, Rotation::R0, Mono::UI, 5);
    random_walk(
        PingPong::Copy,
        OldRam::PingPong,
        Rotation::R180,
        Mono::Bayer2,
        6,
    );
}

#[test]
fn glass_follows_the_frame_explicit_old_plane() {
    // with ping-pong off the controller's reading of the option does not matter
    for (i, pp) in [PingPong::Swap, PingPong::SwapResetRestores, PingPong::Copy]
        .into_iter()
        .enumerate()
    {
        random_walk(pp, OldRam::Explicit, Rotation::R0, Mono::UI, 7 + i as u64);
    }
    random_walk(
        PingPong::Swap,
        OldRam::Explicit,
        Rotation::R90,
        Mono::Bayer4,
        11,
    );
}

#[test]
fn first_flush_is_a_full_refresh_and_leaves_the_booster_off() {
    let sim = Sim::new();
    let mut p = panel(&sim, PanelConfig::default());
    let mut f = Frame::filled(WHITE);
    f.fill_rect(0, 0, 100, 10, BLACK);
    // only a small rectangle is "dirty", but there is no base image yet
    let rep = flush(&mut p, &sim, &f, &[(0, 0, 100, 10)]);
    assert_eq!(rep.kind, Some(RefreshKind::Full));
    assert_eq!(rep.window, Some(Window::FULL));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));
    assert!(!sim.0.borrow().analog_on());
    assert!(!p.policy().analog_on());
    assert_eq!(p.policy().totals(), (0, 1));
    sim.assert_clean();
}

#[test]
fn a_small_change_sends_a_small_window() {
    let sim = Sim::new();
    let mut p = panel(
        &sim,
        PanelConfig {
            mono: Mono::UI,
            ..PanelConfig::default()
        },
    );
    let mut f = Frame::filled(WHITE);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    sim.advance_ms(1_000);

    // 16×16 at (40, 100): bytes 5..=6, rows 100..=115
    f.fill_rect(40, 100, 16, 16, BLACK);
    let bytes0 = sim.0.borrow().spi_bytes;
    let rep = flush(&mut p, &sim, &f, &[(40, 100, 16, 16)]);
    let w = rep.window.unwrap();
    assert_eq!((w.xb0, w.xb1, w.y0, w.y1), (5, 6, 100, 115));
    // first partial after a full refresh: partial init (LUT 153 + tails + option) + 32 RAM bytes
    let sent = sim.0.borrow().spi_bytes - bytes0;
    assert!(sent < 260, "{sent} bytes for a 16x16 change");
    sim.advance_ms(1_000);

    // the next change elsewhere: the window is the union with the previous one (ping-pong)
    f.fill_rect(160, 20, 8, 8, BLACK);
    let bytes0 = sim.0.borrow().spi_bytes;
    let rep = flush(&mut p, &sim, &f, &[(160, 20, 8, 8)]);
    let w = rep.window.unwrap();
    assert_eq!((w.xb0, w.xb1, w.y0, w.y1), (5, 20, 20, 115));
    let sent = sim.0.borrow().spi_bytes - bytes0;
    assert_eq!(sent, 16 * 96 + 4 + 2 + 4 + 1 + 2 + 1 + 1 + 1 + 1);
    sim.advance_ms(1_000);

    // and the one after that only covers the last two
    f.fill_rect(0, 0, 8, 1, BLACK);
    let rep = flush(&mut p, &sim, &f, &[(0, 0, 8, 1)]);
    let w = rep.window.unwrap();
    assert_eq!((w.xb0, w.xb1, w.y0, w.y1), (0, 20, 0, 27));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::UI));
    sim.assert_clean();
}

#[test]
fn explicit_strategy_writes_only_its_own_window_twice() {
    let sim = Sim::new();
    let mut p = panel(
        &sim,
        PanelConfig {
            mono: Mono::UI,
            old_ram: OldRam::Explicit,
            ..PanelConfig::default()
        },
    );
    let mut f = Frame::filled(WHITE);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    sim.advance_ms(1_000);
    f.fill_rect(40, 100, 16, 16, BLACK);
    flush(&mut p, &sim, &f, &[(40, 100, 16, 16)]);
    assert!(!sim.0.borrow().ping_pong_enabled());
    sim.advance_ms(1_000);
    f.fill_rect(160, 20, 8, 8, BLACK);
    sim.take_log();
    let rep = flush(&mut p, &sim, &f, &[(160, 20, 8, 8)]);
    let w = rep.window.unwrap();
    assert_eq!((w.xb0, w.xb1, w.y0, w.y1), (20, 20, 20, 27));
    let steps = sim.steps();
    let rams: Vec<(u8, usize)> = steps
        .iter()
        .filter_map(|s| match s {
            common::Step::Cmd(c @ (0x24 | 0x26), d) => Some((*c, d.len())),
            _ => None,
        })
        .collect();
    assert_eq!(rams, vec![(0x24, 8), (0x26, 8)]);
    sim.assert_clean();
}

#[test]
fn unchanged_pixels_are_not_driven() {
    // Redrawing the same content (a "dirty" rectangle whose pixels did not change) must not
    // drive anything: this is what keeps partial updates from wearing on static areas.
    let sim = Sim::new();
    let mut p = panel(&sim, PanelConfig::default());
    let mut f = Frame::filled(WHITE);
    f.fill_rect(20, 20, 100, 100, BLACK);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    for _ in 0..3 {
        sim.advance_ms(500);
        flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
        let u = *sim.updates().last().unwrap();
        assert_eq!((u.kind, u.driven), (UpdateKind::Partial, 0));
    }
    sim.assert_clean();
}

#[test]
fn every_nth_update_is_full_and_time_forces_one_too() {
    let sim = Sim::new();
    let cfg = PanelConfig {
        policy: PolicyConfig {
            min_partial_gap_ms: 0,
            full_after_partials: 5,
            full_after_ms: 60_000,
            ..PolicyConfig::DEFAULT
        },
        ..PanelConfig::default()
    };
    let mut p = panel(&sim, cfg);
    let mut f = Frame::filled(WHITE);
    let mut kinds = Vec::new();
    for i in 0..13 {
        f.fill_rect(i * 10, 50, 5, 5, BLACK);
        kinds.push(flush(&mut p, &sim, &f, &[(i * 10, 50, 5, 5)]).kind.unwrap());
    }
    use RefreshKind::{Full as F, Partial as Pa};
    assert_eq!(kinds, [F, Pa, Pa, Pa, Pa, Pa, F, Pa, Pa, Pa, Pa, Pa, F]);
    // one partial, then a long pause: the next change comes with a full refresh
    f.fill_rect(0, 100, 5, 5, BLACK);
    assert_eq!(flush(&mut p, &sim, &f, &[(0, 100, 5, 5)]).kind, Some(Pa));
    sim.advance_ms(61_000);
    f.fill_rect(10, 100, 5, 5, BLACK);
    assert_eq!(flush(&mut p, &sim, &f, &[(10, 100, 5, 5)]).kind, Some(F));
    // no partial since: a pause alone does not force another one
    sim.advance_ms(120_000);
    f.fill_rect(20, 100, 5, 5, BLACK);
    assert_eq!(flush(&mut p, &sim, &f, &[(20, 100, 5, 5)]).kind, Some(Pa));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));
    sim.assert_clean();
}

#[test]
fn partial_updates_are_paced() {
    let sim = Sim::new();
    let cfg = PanelConfig {
        policy: PolicyConfig {
            min_partial_gap_ms: 400,
            ..PolicyConfig::DEFAULT
        },
        ..PanelConfig::default()
    };
    let mut p = panel(&sim, cfg);
    let mut f = Frame::filled(WHITE);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    let mut ends = vec![sim.now_ms()];
    let mut starts = Vec::new();
    for i in 0..4 {
        f.fill_rect(i * 20, 0, 10, 10, BLACK);
        flush(&mut p, &sim, &f, &[(i * 20, 0, 10, 10)]);
        let u = *sim.updates().last().unwrap();
        starts.push(u.at_ms);
        ends.push(sim.now_ms());
    }
    for (start, prev_end) in starts.iter().zip(&ends) {
        assert!(
            start - prev_end >= 400,
            "update started {} ms after the previous one ended",
            start - prev_end
        );
    }
    // after a pause longer than the gap there is no waiting
    sim.advance_ms(5_000);
    let t0 = sim.now_ms();
    f.fill_rect(100, 100, 10, 10, BLACK);
    let rep = flush(&mut p, &sim, &f, &[(100, 100, 10, 10)]);
    let u = *sim.updates().last().unwrap();
    assert!(u.at_ms - t0 < 5, "{}", u.at_ms - t0);
    // the report counts waiting; the bytes on the wire (10 MHz in the model) come on top
    assert!((sim.now_ms() - t0).abs_diff(rep.total_ms as u64) <= 1);
    sim.assert_clean();
}

#[test]
fn reported_times_match_the_clock_and_the_estimates() {
    use epaper_1in54_v2_bsp::epd::timing;
    let sim = Sim::new();
    let mut p = panel(
        &sim,
        PanelConfig {
            policy: PolicyConfig {
                min_partial_gap_ms: 0,
                ..PolicyConfig::DEFAULT
            },
            ..PanelConfig::default()
        },
    );
    let mut f = Frame::filled(WHITE);
    let t0 = sim.now_ms();
    let full = flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    // two planes of 5000 bytes at 10 MHz are 8 ms that the report (waiting only) does not see
    let wire = sim.now_ms() - t0 - full.total_ms as u64;
    assert!((7..=9).contains(&wire), "{wire}");
    f.fill_rect(0, 0, 50, 50, BLACK);
    let first = flush(&mut p, &sim, &f, &[(0, 0, 50, 50)]);
    f.fill_rect(50, 50, 50, 50, BLACK);
    let t1 = sim.now_ms();
    let second = flush(&mut p, &sim, &f, &[(50, 50, 50, 50)]);
    assert!((sim.now_ms() - t1).abs_diff(second.total_ms as u64) <= 1);
    println!(
        "simulated: full cycle {} ms (busy {}), first partial after full {} ms (busy {}), partial {} ms (busy {})",
        full.total_ms, full.busy_ms, first.total_ms, first.busy_ms, second.total_ms, second.busy_ms
    );
    // The model uses the same assumptions as `timing` (50 Hz frames, 100 / 140 ms power on / off).
    assert!(full.busy_ms.abs_diff(timing::FULL_UPDATE_MS) <= 10);
    assert!(second.busy_ms.abs_diff(timing::PARTIAL_TYPICAL_MS) <= 10);
    // full cycle: reset + init + two planes + update (the partial init comes with the next update)
    assert!((1_850..2_000).contains(&full.total_ms), "{}", full.total_ms);
    // first partial: reset, LUT, power-on, then the update without its own power-on
    assert!((680..760).contains(&first.total_ms), "{}", first.total_ms);
    assert!((575..600).contains(&second.total_ms), "{}", second.total_ms);
}

#[test]
fn stay_on_mode_is_faster_and_housekeeping_switches_the_booster_off() {
    let sim = Sim::new();
    let cfg = PanelConfig {
        partial_power: PartialPower::StayOn,
        policy: PolicyConfig {
            min_partial_gap_ms: 0,
            analog_off_after_ms: 2_000,
            ..PolicyConfig::DEFAULT
        },
        ..PanelConfig::default()
    };
    let mut p = panel(&sim, cfg);
    let mut f = Frame::filled(WHITE);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    f.fill_rect(0, 0, 50, 50, BLACK);
    flush(&mut p, &sim, &f, &[(0, 0, 50, 50)]);
    f.fill_rect(50, 50, 50, 50, BLACK);
    let rep = flush(&mut p, &sim, &f, &[(50, 50, 50, 50)]);
    assert!((335..360).contains(&rep.total_ms), "{}", rep.total_ms);
    assert!(sim.0.borrow().analog_on());
    assert!(p.policy().analog_on());
    // nothing to do yet
    assert_eq!(
        block_on(p.idle(&f.view(), sim.now_ms() + 100)).unwrap(),
        IdleAction::None
    );
    let deadline = p.policy().next_idle_deadline().unwrap();
    sim.advance_ms(deadline - sim.now_ms());
    assert_eq!(
        block_on(p.idle(&f.view(), sim.now_ms())).unwrap(),
        IdleAction::PowerOffAnalog
    );
    assert!(!sim.0.borrow().analog_on());
    assert_eq!(
        block_on(p.idle(&f.view(), sim.now_ms())).unwrap(),
        IdleAction::None
    );
    // and the next update still works
    f.fill_rect(100, 100, 50, 50, BLACK);
    flush(&mut p, &sim, &f, &[(100, 100, 50, 50)]);
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));
    sim.assert_clean();
}

#[test]
fn idle_cleanup_runs_a_full_refresh_when_configured() {
    let sim = Sim::new();
    let cfg = PanelConfig {
        policy: PolicyConfig {
            min_partial_gap_ms: 0,
            idle_full_after_ms: 10_000,
            idle_full_min_partials: 3,
            ..PolicyConfig::DEFAULT
        },
        ..PanelConfig::default()
    };
    let mut p = panel(&sim, cfg);
    let mut f = Frame::filled(WHITE);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    for i in 0..3 {
        f.fill_rect(i * 30, 0, 20, 20, BLACK);
        flush(&mut p, &sim, &f, &[(i * 30, 0, 20, 20)]);
    }
    sim.advance_ms(9_000);
    assert_eq!(
        block_on(p.idle(&f.view(), sim.now_ms())).unwrap(),
        IdleAction::None
    );
    sim.advance_ms(1_100);
    assert_eq!(
        block_on(p.idle(&f.view(), sim.now_ms())).unwrap(),
        IdleAction::FullRefresh
    );
    assert_eq!(sim.updates().last().unwrap().kind, UpdateKind::Full);
    assert_eq!(p.policy().partials_since_full(), 0);
    sim.advance_ms(60_000);
    assert_eq!(
        block_on(p.idle(&f.view(), sim.now_ms())).unwrap(),
        IdleAction::None
    );
    sim.assert_clean();
}

#[test]
fn sleep_then_wake_with_a_full_refresh() {
    let sim = Sim::new();
    let mut p = panel(&sim, PanelConfig::default());
    let mut f = Frame::filled(WHITE);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    f.fill_rect(0, 0, 30, 30, BLACK);
    flush(&mut p, &sim, &f, &[(0, 0, 30, 30)]);
    let before = sim.glass_bytes();
    block_on(p.sleep()).unwrap();
    assert!(sim.0.borrow().asleep());
    assert_eq!(sim.glass_bytes(), before, "the picture stays");
    // sleeping twice is harmless (BUSY is high in deep sleep, so nothing may be sent)
    block_on(p.sleep()).unwrap();
    sim.advance_ms(3_600_000);
    f.fill_rect(100, 100, 30, 30, BLACK);
    let rep = flush(&mut p, &sim, &f, &[(100, 100, 30, 30)]);
    assert_eq!(rep.kind, Some(RefreshKind::Full));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));
    sim.assert_clean();
}

#[test]
fn power_cut_and_return() {
    let sim = Sim::new();
    let mut p = panel(&sim, PanelConfig::default());
    let mut f = Frame::filled(WHITE);
    f.fill_rect(0, 0, 30, 30, BLACK);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    block_on(p.prepare_power_cut()).unwrap();
    sim.assert_clean();
    sim.0.borrow_mut().set_power(false);
    sim.advance_ms(10_000);
    sim.0.borrow_mut().set_power(true);
    sim.advance_ms(20);
    f.fill_rect(50, 50, 30, 30, BLACK);
    let rep = flush(&mut p, &sim, &f, &[(50, 50, 30, 30)]);
    assert_eq!(rep.kind, Some(RefreshKind::Full));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));
    sim.assert_clean();
}

#[test]
fn power_cut_preparation_parks_the_pins_even_if_the_panel_is_already_dead() {
    let sim = Sim::new();
    sim.0.borrow_mut().set_power(false);
    let mut p = panel(&sim, PanelConfig::default());
    // BUSY reads high on an unpowered panel: the sleep command cannot be sent ...
    assert_eq!(
        block_on(p.prepare_power_cut()),
        Err(PanelError::Epd(Error::BusyTimeout(Stage::Idle)))
    );
    // ... but RST was still driven low (D/C is not visible in the log; RST is)
    assert_eq!(sim.take_log().last(), Some(&common::Ev::Rst(false)));
}

#[test]
fn an_error_makes_the_next_flush_start_over() {
    let sim = Sim::new();
    let mut p = panel(&sim, PanelConfig::default());
    let mut f = Frame::filled(WHITE);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    f.fill_rect(0, 0, 30, 30, BLACK);
    flush(&mut p, &sim, &f, &[(0, 0, 30, 30)]);

    // the controller hangs during the next partial update
    sim.0.borrow_mut().timing.frame_ms = 10_000;
    f.fill_rect(40, 40, 30, 30, BLACK);
    let r = block_on(p.flush(&f.view(), [(40, 40, 30, 30)], sim.now_ms()));
    assert_eq!(
        r,
        Err(PanelError::Epd(Error::BusyTimeout(Stage::PartialRefresh)))
    );
    assert!(!p.policy().base_valid());

    // it recovers (here: time passes); the next flush resets and refreshes fully
    sim.0.borrow_mut().timing.frame_ms = 20;
    sim.advance_ms(200_000);
    f.fill_rect(80, 80, 30, 30, BLACK);
    let rep = flush(&mut p, &sim, &f, &[(80, 80, 30, 30)]);
    assert_eq!(rep.kind, Some(RefreshKind::Full));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));

    // a bus error is reported and recovered from in the same way
    sim.0.borrow_mut().fail_spi_after = Some(2);
    f.fill_rect(120, 120, 30, 30, BLACK);
    let r = block_on(p.flush(&f.view(), [(120, 120, 30, 30)], sim.now_ms()));
    assert_eq!(r, Err(PanelError::Epd(Error::Spi(common::BusFault))));
    sim.0.borrow_mut().fail_spi_after = None;
    let rep = flush(&mut p, &sim, &f, &[(120, 120, 30, 30)]);
    assert_eq!(rep.kind, Some(RefreshKind::Full));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));
}

#[test]
fn nothing_dirty_nothing_sent() {
    let sim = Sim::new();
    let mut p = panel(&sim, PanelConfig::default());
    let f = Frame::filled(WHITE);
    assert_eq!(flush(&mut p, &sim, &f, &[]), FlushReport::NOTHING);
    assert_eq!(
        flush(
            &mut p,
            &sim,
            &f,
            &[(300, 300, 10, 10), (-50, 0, 20, 20), (5, 5, 0, 9)]
        ),
        FlushReport::NOTHING
    );
    assert!(sim.take_log().is_empty());
}

#[test]
fn wrong_frame_size_is_refused() {
    let sim = Sim::new();
    let mut p = panel(&sim, PanelConfig::default());
    let data = vec![0u16; 320 * 240];
    let view = epaper_1in54_v2_bsp::Words::new(&data, 320, 240).unwrap();
    assert_eq!(
        block_on(p.flush(&view, [(0, 0, 10, 10)], 0)),
        Err(PanelError::FrameSize)
    );
    assert_eq!(
        block_on(p.refresh_full(&view, 0)),
        Err(PanelError::FrameSize)
    );
    assert!(sim.take_log().is_empty());
}

#[test]
fn rotation_puts_the_logical_origin_in_the_right_corner() {
    for (rot, corner) in [
        (Rotation::R0, (0usize, 0usize)),
        (Rotation::R90, (199, 0)),
        (Rotation::R180, (199, 199)),
        (Rotation::R270, (0, 199)),
    ] {
        let sim = Sim::new();
        let mut p = panel(
            &sim,
            PanelConfig {
                rotation: rot,
                mono: Mono::UI,
                ..PanelConfig::default()
            },
        );
        let mut f = Frame::filled(WHITE);
        f.fill_rect(0, 0, 1, 1, BLACK); // one black pixel at the logical origin
        flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
        let s = sim.0.borrow();
        let black: Vec<(usize, usize)> = (0..200)
            .flat_map(|g| (0..200).map(move |x| (x, g)))
            .filter(|&(x, g)| !s.glass[g][x])
            .collect();
        assert_eq!(black, vec![corner], "{rot:?}");
    }
}

#[test]
fn rotated_dirty_rectangles_update_the_right_place() {
    let sim = Sim::new();
    let mut p = panel(
        &sim,
        PanelConfig {
            rotation: Rotation::R90,
            mono: Mono::UI,
            ..PanelConfig::default()
        },
    );
    let mut f = Frame::filled(WHITE);
    flush(&mut p, &sim, &f, &[(0, 0, 200, 200)]);
    f.fill_rect(10, 20, 30, 5, BLACK);
    let rep = flush(&mut p, &sim, &f, &[(10, 20, 30, 5)]);
    // logical (10..40, 20..25) → panel x 175..180, y 10..40
    let w = rep.window.unwrap();
    assert_eq!((w.xb0, w.xb1, w.y0, w.y1), (21, 22, 10, 39));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R90, Mono::UI));
    assert_eq!(sim.updates().last().unwrap().driven, 150);
}

#[test]
fn the_firmware_framebuffer_layout_gives_the_same_picture() {
    // firmware/src/fb/mod.rs keeps RGB565 as big-endian byte pairs
    let mut f = Frame::filled(WHITE);
    f.fill_rect(13, 17, 90, 60, 0x39E7);
    f.fill_rect(50, 90, 100, 80, 0xF800);
    let be: Vec<u8> = f.0.iter().flat_map(|p| p.to_be_bytes()).collect();
    let view = BeBytes::new(&be, 200, 200).unwrap();
    let sim = Sim::new();
    let mut p = panel(&sim, PanelConfig::default());
    block_on(p.flush(&view, [(0, 0, 200, 200)], 0)).unwrap();
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));
}

#[test]
fn works_through_the_blocking_adapters() {
    // The crash-screen path: blocking buses wrapped for the async driver.
    use epaper_1in54_v2_bsp::blocking::{BlockingDelay, BlockingSpi};

    struct Spi(common::SimSpi);
    impl embedded_hal::spi::ErrorType for Spi {
        type Error = common::BusFault;
    }
    impl embedded_hal::spi::SpiDevice for Spi {
        fn transaction(
            &mut self,
            ops: &mut [embedded_hal::spi::Operation<'_, u8>],
        ) -> Result<(), Self::Error> {
            block_on(embedded_hal_async::spi::SpiDevice::transaction(
                &mut self.0,
                ops,
            ))
        }
    }
    struct Delay(common::SimDelay);
    impl embedded_hal::delay::DelayNs for Delay {
        fn delay_ns(&mut self, ns: u32) {
            block_on(embedded_hal_async::delay::DelayNs::delay_ns(
                &mut self.0,
                ns,
            ))
        }
    }

    let sim = Sim::new();
    let mut p = Panel::new(
        BlockingSpi(Spi(sim.spi())),
        sim.dc(),
        sim.rst(),
        sim.busy(),
        BlockingDelay(Delay(sim.delay())),
        PanelConfig::default(),
    );
    let mut f = Frame::filled(WHITE);
    f.fill_rect(30, 30, 140, 20, BLACK);
    let rep = block_on(p.refresh_full(&f.view(), 0)).unwrap();
    assert_eq!(rep.kind, Some(RefreshKind::Full));
    assert_eq!(sim.glass_bytes(), f.expected(Rotation::R0, Mono::Bayer4));
    sim.assert_clean();
}
