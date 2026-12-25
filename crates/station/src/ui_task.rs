//! The UI task: the only owner of the frontend (`uimodel::Frontend`: the board's screens'
//! state machine), the framebuffer and the input devices, and so the only writer of system
//! screens.
//!
//! One loop: wait for input, a message from the other tasks, a level-meter sample or the tick
//! the UI asked for; feed everything that is already waiting; render once; flush the dirty
//! rectangles. No polling: with a static screen and no input the task sleeps.

use embassy_futures::select::{select, select4, Either, Either4};
use embassy_time::{Duration, Instant, Timer};
use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{Point, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::primitives::Rectangle;
use uimodel::{Event, Frontend, Model};

use crate::dim::{self, Level, Scene};

/// Bring-up (`quiet on|off` on the console): the UI task leaves the level meters and its
/// animation ticks alone while this is set; messages and input are handled as always.
#[cfg(feature = "bringup")]
pub static BRINGUP_QUIET: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// Bring-up (`colors`, `lcd` on the console): the UI task calls the display driver once, with
/// nothing to draw, for the request the driver holds.
#[cfg(feature = "bringup")]
pub static BRINGUP_FLUSH: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
use crate::platform::{BoardCaps, Display, Input, InputEvent};
use crate::strip::StripKind;
use crate::{AudioState, Shared, UiMsg};

/// Messages handled per wake-up before rendering (keeps a flood from starving the picture).
const DRAIN_MAX: usize = 16;
/// Handling an event for this long is worth a line in the log.
const SLOW: Duration = Duration::from_millis(100);

fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

/// Something new for the user on the screen: it is lit up for it. Not news: what the
/// station refreshes by itself all day (the status bar, level meters, lists, settings
/// pages, pictures) and what ends something (a card or a dialog withdrawn).
fn is_news(msg: &UiMsg) -> bool {
    match msg {
        UiMsg::Go(_) => true,
        // (a bot at work on the station: its banner; not the banner going away)
        UiMsg::Model(Model::Remote(what)) => *what != uimodel::RemoteActivity::Idle,
        UiMsg::Model(m) => matches!(
            m,
            Model::Wifi(_)
                | Model::Sonic(_)
                | Model::SignIn(_)
                | Model::Skill(_)
                | Model::Home(_)
                | Model::Chat(_)
                | Model::Dictation(_)
                | Model::Call(_)
                | Model::Caption(_)
                | Model::CallCut
                | Model::Permission(Some(_))
                | Model::Toast(..)
                | Model::App(Some(_))
                | Model::WakeCall(Some(_))
                | Model::WakeProceed
                | Model::UpdateAsk(Some(_))
                | Model::Talk(Some(_))
        ),
    }
}

/// Let every task that became ready meanwhile run before this one goes on. The executor takes
/// the ready tasks in batches, the last one woken first: after a single yield this task is the
/// first of the batch the others wait in, and would draw its next frame before them.
async fn let_others_run() {
    embassy_futures::yield_now().await;
    embassy_futures::yield_now().await;
}

/// Bring-up (`redraw` on the console): whole screens for as long as this runs, each asked for
/// while the one before is drawn, as a call's events come.
#[cfg(feature = "bringup")]
pub async fn bringup_redraw(shared: &Shared) -> ! {
    use uimodel::Route::*;
    for route in [SignIn, Home, Chat, Call, Settings, Skill].into_iter().cycle() {
        while !shared.to_ui.is_empty() {
            Timer::after(Duration::from_millis(1)).await;
        }
        shared.send_ui(UiMsg::Go(route)).await;
    }
    unreachable!()
}

/// Run the UI forever, with the board's frontend `F`.
pub async fn ui_task<F: Frontend, D: Display, I: Input>(
    shared: &Shared,
    caps: &BoardCaps,
    mut display: D,
    mut input: I,
) -> ! {
    let mut ui = F::new(&caps.screen_desc());
    log::info!(
        "ui: {}x{} {:?}/{:?} touch={} keys={:?}",
        caps.screen.width,
        caps.screen.height,
        caps.screen.color,
        caps.screen.refresh,
        caps.input.touch,
        caps.input.keys
    );
    let mut route = ui.route();
    let mut next_tick: Option<Instant> = Some(Instant::now());
    let mut frames = 0u32;
    // what the app service was last told about the app's area
    let mut surface: Option<uimodel::AppSurface> = None;
    shared.app_surface.signal(None);
    // ---- the backlight's level (`crate::dim`): when the user last did or was shown
    // something, the level in force, and whether a touch or key press that only woke the
    // screen is still held down (it is swallowed up to its release)
    let mut last_active = Instant::now();
    let mut level = Level::Full;
    let mut waking = false;
    loop {
        // ---- paint what changed
        if ui.needs_render() {
            let t0 = Instant::now();
            let dirty = ui.render(display.frame());
            if ui.screen_changed() {
                display.prefer_full();
            }
            let t1 = Instant::now();
            display.flush(dirty.rects()).await;
            // the audio engine, the microphone and a call's reader share this core: a frame is
            // the longest the UI holds it
            let_others_run().await;
            frames += 1;
            if frames == 1 {
                shared
                    .ui_ready
                    .store(true, core::sync::atomic::Ordering::Release);
            }
            if frames <= 3 || log::log_enabled!(log::Level::Debug) {
                let area: i32 = dirty.rects().iter().map(|r| r.area()).sum();
                log::info!(
                    "ui: frame {} drew {} px in {} us, flushed in {} us",
                    frames,
                    area,
                    (t1 - t0).as_micros(),
                    t1.elapsed().as_micros()
                );
            }
        }
        #[cfg(feature = "bringup")]
        if BRINGUP_FLUSH.swap(false, core::sync::atomic::Ordering::Relaxed) {
            display.flush(&[]).await;
        }
        if ui.route() != route {
            route = ui.route();
            log::info!("ui: route {route:?}");
        }
        // ---- the app's area: tell the app service when it changed
        if ui.app_surface() != surface {
            surface = ui.app_surface();
            shared.app_surface.signal(surface);
        }
        // ---- how bright the screen is to be, and when that changes by time alone
        let dim_due = if caps.screen.backlight
            && shared
                .dim_enabled
                .load(core::sync::atomic::Ordering::Relaxed)
        {
            let audio = shared
                .audio_state
                .load(core::sync::atomic::Ordering::Relaxed);
            let scene = Scene {
                route,
                home_app: surface.is_some_and(|s| s.owner == uimodel::AppOwner::Home),
                listening: audio == AudioState::Sonic as u8
                    || audio == AudioState::Recording as u8
                    || audio == AudioState::Both as u8
                    || audio == AudioState::PreRoll as u8,
            };
            let now = Instant::now();
            if scene.holds() {
                // (what holds the light counts as being used: the time starts when it ends)
                last_active = now;
            }
            let idle = now - last_active;
            let want = dim::level(idle, &scene);
            if want != level {
                level = want;
                shared
                    .screen_level
                    .store(level as u8, core::sync::atomic::Ordering::Relaxed);
                shared.screen_level_changed.signal(());
                log::info!("ui: backlight {level:?}");
            }
            match dim::next_step(idle, &scene) {
                Some(at) => Some(last_active + at),
                // (listening ends without an event of its own: look again)
                None if scene.listening => Some(now + dim::DIM_AFTER),
                None => None,
            }
        } else {
            if level != Level::Full {
                level = Level::Full;
                shared
                    .screen_level
                    .store(0, core::sync::atomic::Ordering::Relaxed);
                shared.screen_level_changed.signal(());
            }
            None
        };
        // ---- when does the UI want time to pass
        match ui.tick_interval_ms() {
            Some(ms) => {
                let due = Instant::now() + Duration::from_millis(ms as u64);
                next_tick = Some(next_tick.map_or(due, |t| t.min(due)));
            }
            None => next_tick = None,
        }
        let tick = async {
            // (the UI's own tick, or the backlight's next step: a tick too many is harmless)
            match (next_tick, dim_due) {
                (Some(t), Some(d)) => Timer::at(t.min(d)).await,
                (Some(t), None) | (None, Some(t)) => Timer::at(t).await,
                (None, None) => core::future::pending().await,
            }
        };
        // ---- wait for the next thing
        let message = async { shared.to_ui.receive().await.receive() };
        // (bring-up `quiet on`: the level meters and the UI's own ticks are not drawn, for a
        // measurement of what the drawing costs the other core)
        #[cfg(feature = "bringup")]
        let other = {
            let quiet = BRINGUP_QUIET.load(core::sync::atomic::Ordering::Relaxed);
            let mic_level = &shared.mic_level;
            let levels = async move {
                if quiet {
                    core::future::pending().await
                } else {
                    mic_level.wait().await
                }
            };
            let tick = async move {
                if quiet {
                    Timer::after(Duration::from_millis(500)).await
                } else {
                    tick.await
                }
            };
            select4(input.next(), message, levels, tick)
        };
        #[cfg(not(feature = "bringup"))]
        let other = select4(input.next(), message, shared.mic_level.wait(), tick);
        let first = match select(other, shared.strips.next()).await {
            Either::First(first) => first,
            Either::Second(head) => {
                // a piece of the app's picture: only into the area the app owns right now
                let ours = surface.filter(|s| {
                    s.generation == head.generation
                        && head.rect.x >= s.rect.x
                        && head.rect.y >= s.rect.y
                        && head.rect.x + head.rect.w <= s.rect.x + s.rect.w
                        && head.rect.y + head.rect.h <= s.rect.y + s.rect.h
                });
                let area = Rectangle::new(
                    Point::new(head.rect.x, head.rect.y),
                    Size::new(head.rect.w.max(0) as u32, head.rect.h.max(0) as u32),
                );
                match (head.kind, ours) {
                    (StripKind::Pixels, Some(_)) => shared.strips.take(&head, |px| {
                        let colors = px.iter().map(|&p| Rgb565::from(RawU16::new(p)));
                        let Ok(()) = display.frame().fill_contiguous(&area, colors);
                    }),
                    (StripKind::Present, Some(_)) => {
                        display.flush(&[head.rect]).await;
                        shared.strips.take(&head, |_| ());
                    }
                    // stale (the UI has painted there since): dropped
                    (_, None) => shared.strips.take(&head, |_| ()),
                }
                continue;
            }
        };
        let mut pending = Some(first);
        let mut handled = 0;
        while let Some(ev) = pending.take() {
            if let Either4::First((_, at)) = &ev {
                // (the updater does not restart the station under the user's fingers)
                shared.last_input.store(
                    at.as_secs() as u32 + 1,
                    core::sync::atomic::Ordering::Release,
                );
                // (nor is the radio left asleep under them: whatever they are about to ask
                // for finds it awake)
                if shared
                    .radio_dozes
                    .load(core::sync::atomic::Ordering::Relaxed)
                {
                    shared.input_wake.signal(());
                }
            }
            // The backlight: input and news light the screen at once (the level follows
            // before the next wait); the press that wakes a dimmed screen does nothing else.
            match &ev {
                Either4::First((input, _)) => {
                    last_active = Instant::now();
                    let (down, up) = match input {
                        InputEvent::Touch { phase, .. } => (
                            *phase == uimodel::TouchPhase::Down,
                            matches!(phase, uimodel::TouchPhase::Up | uimodel::TouchPhase::Cancel),
                        ),
                        InputEvent::Key { down, .. } => (*down, !*down),
                    };
                    if down {
                        // (a spoken reply stops at it, whatever else the press does)
                        shared
                            .presses
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    }
                    if down && level != Level::Full {
                        waking = true;
                    }
                    if waking {
                        waking = !up;
                        handled += 1;
                        continue;
                    }
                }
                Either4::Second(msg) if is_news(msg) => last_active = Instant::now(),
                _ => {}
            }
            let began = Instant::now();
            let action = match ev {
                Either4::First((InputEvent::Touch { phase, x, y }, at)) => {
                    ui.handle_at(at.as_millis() as u32, Event::Touch { phase, x, y })
                }
                Either4::First((InputEvent::Key { key, down }, at)) => {
                    ui.handle_at(at.as_millis() as u32, Event::Key { key, down })
                }
                Either4::Second(UiMsg::Go(r)) => ui.handle_at(now_ms(), Event::Go(r)),
                Either4::Second(UiMsg::Model(m)) => ui.handle_at(now_ms(), Event::Model(m)),
                Either4::Third((mic, speaker)) => {
                    ui.handle_at(now_ms(), Event::Model(Model::AudioLevel { mic, speaker }))
                }
                Either4::Fourth(()) => {
                    next_tick = None;
                    ui.tick(now_ms())
                }
            };
            // (whatever else runs on this executor, the audio task on the firmware, waited)
            if began.elapsed() >= SLOW {
                log::info!(
                    "ui: an event took {} ms to handle",
                    began.elapsed().as_millis()
                );
            }
            if let Some(action) = action {
                log::debug!("ui: action {action:?}");
                // Never wait here: the app task may be waiting to send to this task, and two
                // bounded channels waiting on each other would be a deadlock. Eight queued
                // actions mean the user is far ahead of the station; the ninth is dropped.
                if shared.actions.try_send(action).is_err() {
                    log::warn!("ui: action queue full, input dropped");
                }
            }
            handled += 1;
            if handled < DRAIN_MAX {
                // whatever else is already there is folded into the same frame
                if let Ok(m) = shared.to_ui.try_receive() {
                    pending = Some(Either4::Second(m.receive()));
                }
            }
        }
    }
}
