//! The app manager: loading with admission control, the two app places (foreground and home),
//! lifecycle against the UI's surface, supervision, events and the `/proc/apps` text.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::convert::Infallible;
use core::fmt::Write as _;
use core::future::{poll_fn, Future};
use core::pin::{pin, Pin};
use core::task::Poll;

use apprt::{App, AppStats, Control, Event, ExitReason, Key, LoadOptions};
use embassy_futures::join::join4;
use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use vfs::{OpenFlags, Vfs};

use crate::audio::AudioQueue;
use crate::canvas::Canvas;
use crate::config::Config;
use crate::fsmap;
use crate::host::AppHost;
use crate::platform::{Board, Parts, Platform, Rect, Settings, Surface, System};
use crate::shared::{
    AppShared, Ended, InputState, KillReason, LogRing, MemUse, Slot, Ticket, Watch,
};

/// Settings key of the home app: the absolute path of its `.wasm` (absent or empty = the
/// built-in clock).
pub const KEY_HOME: &str = "app.home";
/// Settings key of the build server URL (absent or empty = [`Config::build_url`]).
pub const KEY_BUILD_URL: &str = "build.url";

/// Events kept for the station when it does not collect them.
const MAX_EVENTS: usize = 16;
/// Ended runs remembered for `/proc/apps`.
const MAX_HISTORY: usize = 4;

/// Where an app may draw right now: what `uimodel::Frontend::app_surface()` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceState {
    /// The rectangle in screen coordinates.
    pub rect: Rect,
    /// Repaint generation: when it changes, the UI has painted inside the rectangle and the
    /// app's picture is copied there again in full.
    pub generation: u32,
}

/// The app that owns the surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenApp {
    /// App name (manifest `name`, else the file stem).
    pub name: String,
    /// The app asks for the whole screen (`fullscreen` in its manifest): the surface should
    /// be [`Board::app_rect`]`(true)`, otherwise the area below the status bar.
    pub fullscreen: bool,
    /// Foreground or home.
    pub slot: Slot,
}

/// What the station (and through it the UI) is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    /// The owner of the app surface changed. `Some`: show the surface for this app (send
    /// `uimodel::Model::Home` with it; for a foreground app also navigate there) and report the
    /// rectangle with [`crate::AppService::surface`]. `None`: no app wants the surface, the
    /// UI draws its built-in home screen.
    Screen(Option<ScreenApp>),
    /// An app ended. `ok` is false for crashes, limits and the watchdog; `message` is a
    /// one-line reason fit for a toast ("clock: trap: integer division by zero").
    Exited {
        /// App name.
        name: String,
        /// Where it ran.
        slot: Slot,
        /// Ended normally (or was stopped by the system or the user).
        ok: bool,
        /// One line for humans.
        message: String,
    },
    /// A detached launch ([`crate::AppService::launch`]) could not start.
    LaunchFailed {
        /// The path that was asked for.
        path: String,
        /// Why.
        message: String,
    },
    /// The home app failed; the built-in clock is shown instead. With `disabled` it stays
    /// off until `home set` is used again or the file changes.
    HomeFallback {
        /// App name.
        name: String,
        /// One line for humans.
        reason: String,
        /// Failed repeatedly: no more automatic restarts.
        disabled: bool,
    },
}

pub(crate) struct Launch {
    path: String,
    arg: String,
    ticket: Rc<Ticket>,
    detached: bool,
}

#[derive(Default)]
struct HomeCfg {
    path: String,
    crashes: u8,
    disabled: bool,
    stopped: bool,
    retry_at: Option<Instant>,
    /// Size and mtime of the file when the app was disabled.
    failed_file: Option<(u64, u64)>,
    checked_at: Option<Instant>,
    /// Name and kind of the home app once its file has been looked at: what the UI is told
    /// to make room for. `None` while unknown or while the built-in clock stands in.
    offer: Option<ScreenApp>,
}

struct LastRun {
    slot: Slot,
    ok: bool,
    message: String,
    at: Instant,
    frames: u64,
    fuel: u64,
}

pub(crate) struct State {
    surface: Option<SurfaceState>,
    fore: Option<Rc<AppShared>>,
    home: Option<Rc<AppShared>>,
    fore_loading: bool,
    pending: Option<Launch>,
    /// The run the foreground task is working on.
    running: Option<Rc<Ticket>>,
    home_cfg: HomeCfg,
    home_hidden_since: Option<Instant>,
    audio_enabled: bool,
    system_busy: bool,
    announced: Option<ScreenApp>,
    booted: bool,
    history: VecDeque<LastRun>,
}

/// The app service. Generic over the platform; the station holds it as
/// `Rc<dyn `[`crate::AppService`]`>`.
///
/// Single-threaded: every method must be called from the executor that polls
/// [`crate::AppService::run`] (the one that also runs the shell session, since both share the
/// `Vfs`).
pub struct Service<P: Platform> {
    pub(crate) cfg: Config,
    pub(crate) board: Board,
    pub(crate) vfs: Rc<Vfs>,
    pub(crate) surface: Mutex<NoopRawMutex, P::Surface>,
    pub(crate) audio_out: Mutex<NoopRawMutex, P::AudioOut>,
    pub(crate) audio_in: Mutex<NoopRawMutex, P::AudioIn>,
    pub(crate) http: P::Http,
    pub(crate) sys: P::System,
    pub(crate) settings: Mutex<NoopRawMutex, P::Settings>,
    pub(crate) st: RefCell<State>,
    /// Lifecycle changes: surface, slots, launches, home configuration.
    pub(crate) watch: Watch,
    pub(crate) audio: AudioQueue,
    /// Serialises loads, so that two admissions cannot both spend the same memory.
    load_lock: Mutex<NoopRawMutex, ()>,
    events: RefCell<VecDeque<AppEvent>>,
    events_watch: Watch,
    next_id: Cell<u32>,
}

struct Loaded {
    app: App<'static>,
    shared: Rc<AppShared>,
}

enum Admit {
    Ok,
    Refuse(String),
    EvictHome(Rc<AppShared>),
}

fn kb(bytes: usize) -> usize {
    bytes.div_ceil(1024)
}

/// Shell exit status and the one-line reason of an ended run.
fn describe(shared: &AppShared, reason: &ExitReason) -> Ended {
    let (code, message) = match reason {
        ExitReason::Exited(0) => (0, None),
        ExitReason::Exited(c) => (
            if (1..=255).contains(c) { *c } else { 1 },
            Some(reason.to_string()),
        ),
        ExitReason::Launch { .. } => (0, Some(reason.to_string())),
        ExitReason::Killed => (
            137,
            Some(String::from(
                shared.kill_reason.get().map_or("killed", |k| k.text()),
            )),
        ),
        ExitReason::Watchdog => (124, Some(reason.to_string())),
        ExitReason::Panic(_) => (134, Some(reason.to_string())),
        ExitReason::Trap(_) | ExitReason::Fault(_) => (139, Some(reason.to_string())),
    };
    Ended { code, message }
}

/// Does `what` (a name, a file name, or a path as typed after `stop`) mean this app?
fn names_app(app: &AppShared, what: &str) -> bool {
    let base = vfs::path::basename(&app.path);
    let stem = base.rsplit_once('.').map_or(base, |(s, _)| s);
    what == app.name
        || what == app.path
        || what == base
        || what == stem
        || (what.contains('/') && vfs::path::normalize(what) == app.path)
}

impl<P: Platform> Service<P> {
    /// Builds the service. Nothing runs until [`crate::AppService::run`] is polled.
    pub fn new(parts: Parts<P>, board: Board, cfg: Config) -> Self {
        Service {
            cfg,
            board,
            vfs: parts.vfs,
            surface: Mutex::new(parts.surface),
            audio_out: Mutex::new(parts.audio_out),
            audio_in: Mutex::new(parts.audio_in),
            http: parts.http,
            sys: parts.system,
            settings: Mutex::new(parts.settings),
            st: RefCell::new(State {
                surface: None,
                fore: None,
                home: None,
                fore_loading: false,
                pending: None,
                running: None,
                home_cfg: HomeCfg::default(),
                home_hidden_since: None,
                audio_enabled: true,
                system_busy: false,
                announced: None,
                booted: false,
                history: VecDeque::new(),
            }),
            watch: Watch::new(),
            audio: AudioQueue::new(),
            load_lock: Mutex::new(()),
            events: RefCell::new(VecDeque::new()),
            events_watch: Watch::new(),
            next_id: Cell::new(1),
        }
    }

    /// The board descriptor the service was built with.
    pub fn board(&self) -> &Board {
        &self.board
    }

    /// The configuration the service was built with.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Runs `f` on the platform's surface (tests and tools; waits while a present is in
    /// flight).
    pub async fn with_surface<R>(&self, f: impl FnOnce(&mut P::Surface) -> R) -> R {
        f(&mut *self.surface.lock().await)
    }

    /// The platform's system object.
    pub fn system(&self) -> &P::System {
        &self.sys
    }

    /// The platform's HTTP client.
    pub fn http(&self) -> &P::Http {
        &self.http
    }

    // -------------------------------------------------------------------------------------
    // small state helpers

    pub(crate) fn audio_enabled(&self) -> bool {
        self.st.borrow().audio_enabled
    }

    fn owner(st: &State) -> Option<&Rc<AppShared>> {
        st.fore.as_ref().or(st.home.as_ref())
    }

    /// The surface, if `app` owns it right now.
    pub(crate) fn visible_surface(&self, app: &AppShared) -> Option<SurfaceState> {
        let st = self.st.borrow();
        match Self::owner(&st) {
            Some(o) if o.id == app.id => st.surface,
            _ => None,
        }
    }

    pub(crate) fn push_event(&self, ev: AppEvent) {
        let mut q = self.events.borrow_mut();
        if q.len() >= MAX_EVENTS {
            q.pop_front();
        }
        q.push_back(ev);
        drop(q);
        self.events_watch.notify();
    }

    pub(crate) fn take_event(&self) -> Option<AppEvent> {
        self.events.borrow_mut().pop_front()
    }

    pub(crate) async fn wait_event(&self) -> AppEvent {
        loop {
            let seen = self.events_watch.gen();
            if let Some(ev) = self.take_event() {
                return ev;
            }
            self.events_watch.changed(seen).await;
        }
    }

    /// The app the surface is for: the foreground app, else the home app (also before it is
    /// loaded, so that the UI makes room for it).
    fn screen_of(st: &State) -> Option<ScreenApp> {
        if let Some(a) = &st.fore {
            return Some(ScreenApp {
                name: a.name.clone(),
                fullscreen: a.fullscreen,
                slot: a.slot,
            });
        }
        let c = &st.home_cfg;
        if c.path.is_empty() || c.stopped || c.disabled {
            return None;
        }
        c.offer.clone()
    }

    pub(crate) fn screen_app(&self) -> Option<ScreenApp> {
        Self::screen_of(&self.st.borrow())
    }

    fn remember(&self, shared: &AppShared, ok: bool, message: &str) {
        let mut st = self.st.borrow_mut();
        if st.history.len() >= MAX_HISTORY {
            st.history.pop_front();
        }
        st.history.push_back(LastRun {
            slot: shared.slot,
            ok,
            message: String::from(message),
            at: Instant::now(),
            frames: shared.frames.get(),
            fuel: shared.fuel.get(),
        });
    }

    // -------------------------------------------------------------------------------------
    // the surface

    /// Copies what changed of `app`'s picture to the surface and presents it; everything, if
    /// the surface was painted over or moved since the last full copy. Does nothing while the
    /// app does not own a visible surface.
    pub(crate) async fn flush(&self, app: &AppShared) {
        let mut surface = self.surface.lock().await;
        // The world may have changed while we waited for the panel.
        let Some(s) = self.visible_surface(app) else {
            return;
        };
        let target = Some((s.rect, s.generation));
        let full = app.shown.get() != target;
        let dirty = app.canvas.borrow_mut().copy_to(
            &mut *surface,
            s.rect,
            full,
            self.cfg.policy.skip_unchanged,
        );
        if let Some(rect) = dirty {
            surface.present(rect).await;
        }
        // Only now: a present that was cancelled half-way is repeated in full.
        app.shown.set(target);
    }

    pub(crate) fn set_surface(&self, surface: Option<SurfaceState>) {
        let mut st = self.st.borrow_mut();
        if st.surface != surface {
            st.surface = surface;
            drop(st);
            self.watch.notify();
        }
    }

    pub(crate) fn deliver(&self, ev: Event) {
        let st = self.st.borrow();
        let (Some(s), Some(app)) = (st.surface, Self::owner(&st)) else {
            return;
        };
        let translate = |x: i16, y: i16| {
            let (w, h) = (app.size.0 as i32, app.size.1 as i32);
            let x = (x as i32 - s.rect.x).clamp(0, (w.min(s.rect.w) - 1).max(0));
            let y = (y as i32 - s.rect.y).clamp(0, (h.min(s.rect.h) - 1).max(0));
            (x as i16, y as i16)
        };
        let inside = |x: i16, y: i16| s.rect.contains(x as i32, y as i32);
        let caps = self.board.caps;
        let mut input = app.input.borrow_mut();
        let ev = match ev {
            Event::TouchDown { x, y } => {
                if !inside(x, y) {
                    return;
                }
                let (x, y) = translate(x, y);
                Event::TouchDown { x, y }
            }
            // Moves and the release follow a touch that began inside, wherever they are.
            Event::TouchMove { x, y } => {
                if input.touch.is_none() {
                    return;
                }
                let (x, y) = translate(x, y);
                Event::TouchMove { x, y }
            }
            Event::TouchUp { x, y } => {
                if input.touch.is_none() {
                    return;
                }
                let (x, y) = translate(x, y);
                Event::TouchUp { x, y }
            }
            Event::KeyDown(k) => {
                if caps.keys & (1 << k as u8) == 0 {
                    return;
                }
                Event::KeyDown(k)
            }
            Event::KeyUp(k) => {
                if input.keys & (1 << k as u8) == 0 {
                    return;
                }
                Event::KeyUp(k)
            }
        };
        input.push(ev);
        drop(input);
        app.input_watch.notify();
    }

    pub(crate) fn set_audio(&self, enabled: bool) {
        self.st.borrow_mut().audio_enabled = enabled;
        if !enabled {
            self.audio.stop();
        }
    }

    pub(crate) fn set_busy(&self, busy: bool) {
        self.st.borrow_mut().system_busy = busy;
    }

    /// Unloads the home app if it is loaded but not on screen (memory pressure).
    pub(crate) fn trim_now(&self) {
        let st = self.st.borrow();
        if let Some(home) = &st.home {
            if !home.on_screen.get() {
                home.kill(KillReason::Unloaded);
            }
        }
    }

    // -------------------------------------------------------------------------------------
    // loading

    async fn read_module(&self, path: &str) -> Result<Vec<u8>, String> {
        let limit = self.cfg.limits.max_module_bytes;
        let meta = self.vfs.stat(path).await.map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err(String::from("not a regular file"));
        }
        if meta.size > limit as u64 {
            return Err(format!(
                "module size {} exceeds the limit {limit}",
                meta.size
            ));
        }
        let mut wasm = Vec::new();
        if wasm.try_reserve_exact(meta.size as usize).is_err() {
            return Err(String::from("out of memory reading the module"));
        }
        wasm.resize(meta.size as usize, 0);
        let file = self
            .vfs
            .open(path, OpenFlags::READ)
            .await
            .map_err(|e| e.to_string())?;
        let n = file.read_full(&mut wasm).await.map_err(|e| e.to_string())?;
        wasm.truncate(n);
        Ok(wasm)
    }

    /// What a module will hold once loaded (estimate) and its identity.
    fn appraise(&self, wasm: &[u8], path: &str) -> Result<(String, bool, MemUse), String> {
        let info = apprt::inspect(wasm).map_err(|e| apprt::LoadError::Parse(e).to_string())?;
        apprt::check_limits(&info, &self.cfg.limits).map_err(|e| e.to_string())?;
        if !info.has_entry {
            return Err(apprt::LoadError::NoEntry.to_string());
        }
        let name = fsmap::safe_name(info.manifest.name(), path);
        let fullscreen = info.manifest.fullscreen();
        let rect = self.board.app_rect(fullscreen);
        let linear = info.memory.map_or(0, |m| m.initial_bytes as usize);
        let estimate = apprt::estimate_heap_bytes(&info);
        let heap = match info.memory {
            Some(m) if !m.imported => estimate.saturating_sub(linear),
            _ => estimate,
        };
        Ok((
            name,
            fullscreen,
            MemUse {
                heap,
                linear,
                screen: Canvas::bytes_for(rect.w.max(1) as u16, rect.h.max(1) as u16),
                measured: false,
            },
        ))
    }

    fn admit(&self, slot: Slot, name: &str, need: &MemUse, transient: usize) -> Admit {
        let st = self.st.borrow();
        let budget = &self.cfg.budget;
        let loaded: Vec<&Rc<AppShared>> = st.fore.iter().chain(st.home.iter()).collect();
        let used_ext: usize = loaded.iter().map(|a| a.mem.get().external()).sum();
        let used_int: usize = loaded.iter().map(|a| a.mem.get().internal()).sum();
        let (need_ext, need_int) = (need.external() + transient, need.internal());
        let free = self.sys.mem_free();
        let fits = |freed_ext: usize, freed_int: usize| {
            used_ext - freed_ext + need_ext <= budget.external_bytes
                && used_int - freed_int + need_int <= budget.internal_bytes
                && free.is_none_or(|f| {
                    f.external + freed_ext >= need_ext + budget.external_reserve
                        && f.internal + freed_int >= need_int + budget.internal_reserve
                })
        };
        if fits(0, 0) {
            return Admit::Ok;
        }
        if slot == Slot::Foreground {
            if let Some(home) = &st.home {
                let m = home.mem.get();
                if fits(m.external(), m.internal()) {
                    return Admit::EvictHome(home.clone());
                }
            }
        }
        let mut msg = format!(
            "not enough memory for `{name}`: it needs about {} KB of external RAM ({} KB code \
             and engine, {} KB app memory, {} KB screen buffer) and {} KB of internal RAM; apps \
             may use {} KB / {} KB together",
            kb(need_ext),
            kb(need.heap + transient),
            kb(need.linear),
            kb(need.screen),
            kb(need_int),
            kb(budget.external_bytes),
            kb(budget.internal_bytes),
        );
        for a in &loaded {
            let m = a.mem.get();
            let _ = write!(
                msg,
                ", `{}` ({}) holds {} KB / {} KB",
                a.name,
                a.slot.tag(),
                kb(m.external()),
                kb(m.internal())
            );
        }
        if let Some(f) = free {
            let _ = write!(
                msg,
                "; free now: {} KB external, {} KB internal (reserves {} KB / {} KB)",
                kb(f.external),
                kb(f.internal),
                kb(budget.external_reserve),
                kb(budget.internal_reserve)
            );
        }
        msg.push_str(". Use a smaller `//@ mem=` or stop the other app.");
        Admit::Refuse(msg)
    }

    /// Checks that `path` is a module this device could run; returns its name and whether it
    /// wants the whole screen.
    pub(crate) async fn validate(&self, path: &str) -> Result<(String, bool), String> {
        let wasm = self.read_module(path).await?;
        let (name, fullscreen, need) = self.appraise(&wasm, path)?;
        let budget = &self.cfg.budget;
        if need.external() + wasm.len() > budget.external_bytes
            || need.internal() > budget.internal_bytes
        {
            return Err(format!(
                "`{name}` needs about {} KB of external RAM, more than the {} KB apps may use",
                kb(need.external() + wasm.len()),
                kb(budget.external_bytes)
            ));
        }
        Ok((name, fullscreen))
    }

    /// Reads, checks, admits, loads and registers an app in `slot`.
    async fn load(&self, slot: Slot, path: &str, arg: &str) -> Result<Loaded, String> {
        let _loading = self.load_lock.lock().await;
        let wasm = self.read_module(path).await?;
        let (name, fullscreen, need) = self.appraise(&wasm, path)?;
        // Translation needs a little more for a moment, and the file is in RAM meanwhile.
        let transient = wasm.len() + (wasm.len() / 2).max(8 * 1024);
        loop {
            let seen = self.watch.gen();
            match self.admit(slot, &name, &need, transient) {
                Admit::Ok => break,
                Admit::Refuse(msg) => return Err(msg),
                Admit::EvictHome(home) => {
                    home.kill(KillReason::Evicted);
                    self.watch.changed(seen).await;
                }
            }
        }
        let rect = match slot {
            Slot::Home => self.board.home_rect(fullscreen),
            _ => self.board.app_rect(fullscreen),
        };
        let size = (rect.w.max(1) as u16, rect.h.max(1) as u16);
        let canvas = Canvas::new(size.0, size.1)
            .ok_or_else(|| format!("out of memory for the {}x{} screen buffer", size.0, size.1))?;
        // Growth of the linear memory stays inside the budget as well.
        let mut limits = self.cfg.limits.clone();
        let held: usize = {
            let st = self.st.borrow();
            st.fore
                .iter()
                .chain(st.home.iter())
                .map(|a| a.mem.get().external())
                .sum()
        };
        let headroom = self
            .cfg
            .budget
            .external_bytes
            .saturating_sub(held + need.external());
        limits.max_memory_bytes = limits.max_memory_bytes.min(need.linear + headroom);
        let log_bytes = self.cfg.policy.log_bytes;
        let mut app = App::load(
            &wasm,
            LoadOptions {
                limits,
                memory: None,
                heap_used: self.cfg.heap_used,
            },
        )
        .map_err(|e| e.to_string())?;
        drop(wasm);
        app.set_arg(arg);
        let stats = app.stats();
        let total = stats.heap_bytes.unwrap_or(stats.heap_estimate_bytes);
        let mem = MemUse {
            heap: total.saturating_sub(if stats.memory_external {
                0
            } else {
                stats.memory_bytes
            }),
            linear: stats.memory_bytes,
            screen: canvas.bytes(),
            measured: stats.heap_bytes.is_some(),
        };
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1).max(1));
        let now = Instant::now();
        let shared = Rc::new(AppShared {
            id,
            slot,
            name,
            path: String::from(path),
            fullscreen,
            size,
            control: Control::new(),
            canvas: RefCell::new(canvas),
            input: RefCell::new(InputState {
                queue: VecDeque::new(),
                cap: self.cfg.policy.input_queue.max(4),
                touch: None,
                keys: 0,
            }),
            input_watch: Watch::new(),
            log: RefCell::new(LogRing::new(log_bytes)),
            log_watch: Watch::new(),
            shown: Cell::new(None),
            on_screen: Cell::new(false),
            paused: Cell::new(false),
            kill_reason: Cell::new(None),
            started: now,
            mem: Cell::new(mem),
            frames: Cell::new(0),
            fuel: Cell::new(0),
            busy_us: Cell::new(0),
            window: Cell::new((now, 0, 0)),
            rate: Cell::new((0, 0)),
            backlight_changed: Cell::new(false),
            presented: Cell::new(false),
            ended: Cell::new(false),
            rested: Cell::new(false),
        });
        {
            let mut st = self.st.borrow_mut();
            match slot {
                Slot::Foreground => st.fore = Some(shared.clone()),
                Slot::Home => st.home = Some(shared.clone()),
            }
        }
        self.watch.notify();
        Ok(Loaded { app, shared })
    }

    fn unregister(&self, shared: &AppShared) {
        let mut st = self.st.borrow_mut();
        if st.fore.as_ref().is_some_and(|a| a.id == shared.id) {
            st.fore = None;
        }
        if st.home.as_ref().is_some_and(|a| a.id == shared.id) {
            st.home = None;
        }
        drop(st);
        shared.retire();
        self.watch.notify();
    }

    // -------------------------------------------------------------------------------------
    // running

    /// The extra throttle applies: the app is not what the user looks at, or the station has
    /// more important things to do.
    fn reduced(&self, shared: &AppShared) -> bool {
        !shared.on_screen.get() || self.st.borrow().system_busy
    }

    /// Runs a loaded app to its end, measuring the time spent in its polls and governing its
    /// CPU share: after a burst of fuel without a real wait (sleep, frame pacing, input,
    /// network, audio) the app rests. The burst and the rest are `Limits::burst_fuel` /
    /// `rest_ms` for the app the user looks at and the smaller background share otherwise.
    /// The runtime's own throttle does the same for pure computation; this one also covers
    /// what the runtime counts as waiting but costs no time here (file and settings calls on
    /// a RAM file system return at once), and applies the background share.
    async fn run_app(
        &self,
        mut app: App<'static>,
        shared: &Rc<AppShared>,
    ) -> (ExitReason, AppStats) {
        let policy = &self.cfg.policy;
        let limits = &self.cfg.limits;
        let mut host = AppHost::new(self, shared.clone());
        let reason = {
            let mut run = pin!(app.run(&mut host, &shared.control));
            let mut rest: Option<Timer> = None;
            let mut burst = 0u64;
            poll_fn(|cx| {
                if let Some(timer) = rest.as_mut() {
                    if Pin::new(timer).poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    rest = None;
                }
                let t0 = Instant::now();
                let fuel0 = shared.fuel.get();
                let r = run.as_mut().poll(cx);
                let t1 = Instant::now();
                shared
                    .busy_us
                    .set(shared.busy_us.get() + t1.saturating_duration_since(t0).as_micros());
                shared.roll_window(t1);
                burst += shared.fuel.get() - fuel0;
                if shared.rested.replace(false) {
                    burst = 0;
                }
                let (limit, rest_ms) = if self.reduced(shared) {
                    (policy.background_burst_fuel, policy.background_rest_ms)
                } else {
                    (limits.burst_fuel, limits.rest_ms)
                };
                if r.is_pending() && limit != 0 && burst >= limit {
                    burst = 0;
                    let mut timer = Timer::after(Duration::from_millis(rest_ms as u64));
                    // Register for the wake-up; the result is looked at on the next poll.
                    let _ = Pin::new(&mut timer).poll(cx);
                    rest = Some(timer);
                }
                r
            })
            .await
        };
        drop(host);
        let stats = app.stats();
        (reason, stats)
    }

    /// Bookkeeping common to every ended run. Returns what the starter is told.
    fn ended(&self, shared: &Rc<AppShared>, reason: &ExitReason) -> Ended {
        let ended = describe(shared, reason);
        let by_service = *reason == ExitReason::Killed && shared.kill_reason.get().is_some();
        let ok = ended.code == 0 || by_service;
        if let Some(msg) = &ended.message {
            // The followers of the log (`run` in the shell) print it as the last line.
            shared.note(&format!("{}: {msg}", shared.name));
        }
        let message = match &ended.message {
            Some(m) => format!("{}: {m}", shared.name),
            None => format!("{}: exited", shared.name),
        };
        if !ok {
            log::warn!("apps: {message}");
        }
        self.remember(shared, ok, &message);
        self.push_event(AppEvent::Exited {
            name: shared.name.clone(),
            slot: shared.slot,
            ok,
            message,
        });
        ended
    }

    /// Where `sys::launch(app, arg)` leads: an absolute path as given, a path with a slash
    /// relative to `/apps`, a bare name as `/apps/<name>.wasm`.
    fn launch_path(app: &str) -> String {
        let mut p = if app.starts_with('/') {
            String::from(app)
        } else {
            format!("/apps/{app}")
        };
        if !p.ends_with(".wasm") {
            p.push_str(".wasm");
        }
        vfs::path::normalize(&p)
    }

    async fn fore_task(&self) -> Infallible {
        loop {
            let seen = self.watch.gen();
            let next = {
                let mut st = self.st.borrow_mut();
                let next = st.pending.take();
                if let Some(launch) = &next {
                    st.fore_loading = true;
                    st.running = Some(launch.ticket.clone());
                }
                next
            };
            let Some(mut launch) = next else {
                self.watch.changed(seen).await;
                continue;
            };
            // One run, possibly a chain of apps that launch each other.
            let result = loop {
                if launch.ticket.cancelled.get() {
                    break Err(String::from("cancelled"));
                }
                let loaded = self.load(Slot::Foreground, &launch.path, &launch.arg).await;
                self.st.borrow_mut().fore_loading = false;
                let Loaded { app, shared } = match loaded {
                    Ok(l) => l,
                    Err(msg) => break Err(msg),
                };
                if launch.ticket.cancelled.get() {
                    shared.kill(KillReason::Cancelled);
                } else if self.st.borrow().pending.is_some() {
                    shared.kill(KillReason::Replaced);
                }
                launch.ticket.apps.borrow_mut().push(shared.clone());
                self.watch.notify();
                let (reason, _stats) = self.run_app(app, &shared).await;
                let ended = self.ended(&shared, &reason);
                let chained = match &reason {
                    ExitReason::Launch { app, arg }
                        if self.st.borrow().pending.is_none() && !launch.ticket.cancelled.get() =>
                    {
                        Some((Self::launch_path(app), arg.clone()))
                    }
                    _ => None,
                };
                if chained.is_some() {
                    self.st.borrow_mut().fore_loading = true;
                }
                self.unregister(&shared);
                match chained {
                    Some((path, arg)) => {
                        launch.path = path;
                        launch.arg = arg;
                    }
                    None => break Ok(ended),
                }
            };
            {
                let mut st = self.st.borrow_mut();
                st.fore_loading = false;
                st.running = None;
            }
            if let (Err(msg), true) = (&result, launch.detached) {
                self.push_event(AppEvent::LaunchFailed {
                    path: launch.path.clone(),
                    message: msg.clone(),
                });
            }
            *launch.ticket.done.borrow_mut() = Some(result);
            self.watch.notify();
        }
    }

    async fn file_id(&self, path: &str) -> Option<(u64, u64)> {
        self.vfs.stat(path).await.ok().map(|m| (m.size, m.mtime))
    }

    /// Waits until the home app should be started; returns its path.
    ///
    /// In two steps, because the UI only makes room for a home app it knows about: first the
    /// file is looked at and the app is offered ([`AppEvent::Screen`]); then, once the station
    /// reports the surface, the app is loaded.
    async fn home_wait(&self) -> String {
        enum Next {
            Go(String),
            Wait(Option<Instant>),
            CheckFile(String),
            Appraise(String),
        }
        loop {
            let seen = self.watch.gen();
            let now = Instant::now();
            let next = {
                let st = self.st.borrow();
                let c = &st.home_cfg;
                if !st.booted || c.path.is_empty() || c.stopped {
                    Next::Wait(None)
                } else if c.disabled {
                    // A new build of the file gives it another chance. Looked at when
                    // something happens (a build finished, the surface changed), at most
                    // every five seconds; never polled.
                    match c.checked_at {
                        Some(t) if now < t + Duration::from_secs(5) => Next::Wait(None),
                        _ => Next::CheckFile(c.path.clone()),
                    }
                } else if let Some(t) = c.retry_at.filter(|t| *t > now) {
                    Next::Wait(Some(t))
                } else if c.offer.is_none() {
                    Next::Appraise(c.path.clone())
                } else if st.surface.is_some()
                    && st.fore.is_none()
                    && st.pending.is_none()
                    && !st.fore_loading
                {
                    Next::Go(c.path.clone())
                } else {
                    Next::Wait(None)
                }
            };
            match next {
                Next::Go(path) => return path,
                Next::Wait(None) => {
                    self.watch.changed(seen).await;
                }
                Next::Wait(Some(t)) => {
                    select(self.watch.changed(seen), Timer::at(t)).await;
                }
                Next::CheckFile(path) => {
                    let id = self.file_id(&path).await;
                    let enabled_again = {
                        let mut st = self.st.borrow_mut();
                        let c = &mut st.home_cfg;
                        c.checked_at = Some(Instant::now());
                        let changed =
                            c.path == path && c.disabled && id.is_some() && id != c.failed_file;
                        if changed {
                            c.disabled = false;
                            c.crashes = 0;
                            c.retry_at = None;
                        }
                        changed
                    };
                    if !enabled_again {
                        self.watch.changed(seen).await;
                    }
                }
                Next::Appraise(path) => match self.validate(&path).await {
                    Ok((name, fullscreen)) => {
                        let mut st = self.st.borrow_mut();
                        if st.home_cfg.path == path {
                            st.home_cfg.offer = Some(ScreenApp {
                                name,
                                fullscreen,
                                slot: Slot::Home,
                            });
                        }
                        drop(st);
                        self.watch.notify();
                    }
                    Err(msg) => {
                        let name = fsmap::safe_name("", &path);
                        self.home_load_failed(&path, &name, msg).await;
                    }
                },
            }
        }
    }

    /// The home app could not even be started.
    async fn home_load_failed(&self, path: &str, name: &str, msg: String) {
        let message = format!("{name}: cannot start: {msg}");
        {
            let mut st = self.st.borrow_mut();
            if st.history.len() >= MAX_HISTORY {
                st.history.pop_front();
            }
            st.history.push_back(LastRun {
                slot: Slot::Home,
                ok: false,
                message,
                at: Instant::now(),
                frames: 0,
                fuel: 0,
            });
        }
        self.home_failed(path, name, format!("cannot start: {msg}"), 0)
            .await;
    }

    async fn home_failed(&self, path: &str, name: &str, reason: String, ran_ms: u64) {
        let file = self.file_id(path).await;
        let policy = &self.cfg.policy;
        let disabled = {
            let mut st = self.st.borrow_mut();
            let c = &mut st.home_cfg;
            if c.path != path {
                // The choice changed meanwhile: not this app's failure to answer for.
                return;
            }
            if ran_ms >= policy.home_healthy_ms as u64 {
                c.crashes = 0;
            }
            c.crashes = c.crashes.saturating_add(1);
            c.disabled = c.crashes >= policy.home_max_crashes.max(1);
            c.retry_at =
                Some(Instant::now() + Duration::from_millis(policy.home_restart_delay_ms as u64));
            // The built-in clock stands in until the next attempt.
            c.offer = None;
            if c.disabled {
                c.failed_file = file;
                c.checked_at = Some(Instant::now());
            }
            c.disabled
        };
        log::warn!("apps: home app {name} failed: {reason}");
        self.push_event(AppEvent::HomeFallback {
            name: String::from(name),
            reason,
            disabled,
        });
        self.watch.notify();
    }

    async fn home_task(&self) -> Infallible {
        loop {
            let path = self.home_wait().await;
            let started = Instant::now();
            match self.load(Slot::Home, &path, "").await {
                Err(msg) => {
                    let name = fsmap::safe_name("", &path);
                    self.home_load_failed(&path, &name, msg).await;
                }
                Ok(Loaded { app, shared }) => {
                    let (reason, _stats) = self.run_app(app, &shared).await;
                    let ended = self.ended(&shared, &reason);
                    self.unregister(&shared);
                    let by_service =
                        reason == ExitReason::Killed && shared.kill_reason.get().is_some();
                    if !by_service {
                        let why = match (&reason, ended.message) {
                            (ExitReason::Exited(0), _) | (_, None) => String::from(
                                "it returned from main (a home app must keep running: loop \
                                 with frame(), sleep_ms() or wait_event())",
                            ),
                            (_, Some(m)) => m,
                        };
                        let ran = Instant::now()
                            .saturating_duration_since(started)
                            .as_millis();
                        self.home_failed(&path, &shared.name, why, ran).await;
                    }
                }
            }
        }
    }

    /// Applies the state to the apps: who is on screen, who is paused, what must be repainted.
    async fn apply(&self) {
        let now = Instant::now();
        let policy = &self.cfg.policy;
        let mut repaint = None;
        let mut restore_backlight = false;
        let mut announce = None;
        {
            let mut st = self.st.borrow_mut();
            let screen = Self::screen_of(&st);
            if screen != st.announced {
                st.announced = screen.clone();
                // The surface the station reported was for the previous owner: nothing is
                // drawn until it reports again.
                st.surface = None;
                announce = Some(screen);
            }
            let surface = st.surface;
            let owner = Self::owner(&st).cloned();
            let owner_id = owner.as_ref().map(|a| a.id);
            for app in st.fore.iter().chain(st.home.iter()) {
                let on = surface.is_some() && owner_id == Some(app.id);
                if app.on_screen.replace(on) && !on {
                    // Lost the screen: end held input, give back the backlight.
                    app.input.borrow_mut().release_all();
                    app.input_watch.notify();
                    restore_backlight |= app.backlight_changed.replace(false);
                    if app.slot == Slot::Home {
                        self.audio.stop_for(app.id);
                    }
                }
                if !on {
                    app.shown.set(None);
                }
                // The home app only runs while it is seen.
                let pause = app.slot == Slot::Home && !on;
                if app.paused.replace(pause) != pause {
                    if pause {
                        app.control.pause();
                    } else {
                        app.control.resume();
                    }
                }
            }
            let hidden_home = st.home.as_ref().filter(|h| !h.on_screen.get()).cloned();
            match hidden_home {
                Some(home) => {
                    let since = *st.home_hidden_since.get_or_insert(now);
                    if let Some(ms) = policy.home_unload_after_ms {
                        if now >= since + Duration::from_millis(ms as u64) {
                            home.kill(KillReason::Unloaded);
                        }
                    }
                }
                None => st.home_hidden_since = None,
            }
            if let (Some(s), Some(app)) = (surface, owner) {
                // An app that has not shown anything yet is not worth a panel update: its
                // first `frame()` brings the whole picture.
                if app.presented.get() && app.shown.get() != Some((s.rect, s.generation)) {
                    repaint = Some(app);
                }
            }
        }
        if restore_backlight {
            self.sys.set_backlight(None);
        }
        if let Some(screen) = announce {
            self.push_event(AppEvent::Screen(screen));
        }
        if let Some(app) = repaint {
            self.flush(&app).await;
        }
    }

    async fn supervise(&self) -> Infallible {
        loop {
            let seen = self.watch.gen();
            self.apply().await;
            if self.watch.gen() != seen {
                continue;
            }
            let deadline = {
                let st = self.st.borrow();
                match (st.home_hidden_since, self.cfg.policy.home_unload_after_ms) {
                    (Some(since), Some(ms)) if st.home.is_some() => {
                        Some(since + Duration::from_millis(ms as u64))
                    }
                    _ => None,
                }
            };
            match deadline {
                Some(t) if t > Instant::now() => {
                    select(self.watch.changed(seen), Timer::at(t)).await;
                }
                Some(_) => {
                    // Due: the kill was issued by `apply`; wait for the slot to empty.
                    self.watch.changed(seen).await;
                }
                None => {
                    self.watch.changed(seen).await;
                }
            }
        }
    }

    /// Forgets everything that was running: called when the service's task goes away, so
    /// that a later `run()` starts from a clean state and nobody waits for apps that no
    /// longer exist.
    fn reset(&self) {
        let (apps, tickets) = {
            let mut st = self.st.borrow_mut();
            let apps: Vec<Rc<AppShared>> =
                st.fore.take().into_iter().chain(st.home.take()).collect();
            let tickets: Vec<Rc<Ticket>> = st
                .pending
                .take()
                .map(|l| l.ticket)
                .into_iter()
                .chain(st.running.take())
                .collect();
            st.fore_loading = false;
            st.home_hidden_since = None;
            st.surface = None;
            st.announced = None;
            (apps, tickets)
        };
        for app in apps {
            if app.backlight_changed.replace(false) {
                self.sys.set_backlight(None);
            }
            app.retire();
        }
        for ticket in tickets {
            let mut done = ticket.done.borrow_mut();
            if done.is_none() {
                *done = Some(Err(String::from("the app service stopped")));
            }
        }
        self.audio.stop();
        self.watch.notify();
    }

    /// The service's task: restores the home app choice, then runs the apps, the supervisor
    /// and the audio player until it is dropped.
    pub(crate) async fn run_forever(&self) -> Infallible {
        struct Reset<'a, P: Platform>(&'a Service<P>);
        impl<P: Platform> Drop for Reset<'_, P> {
            fn drop(&mut self) {
                self.0.reset();
            }
        }
        if !self.st.borrow().booted {
            let mut buf = [0u8; 160];
            let saved = self.settings.lock().await.get(KEY_HOME, &mut buf).await;
            let path = saved
                .and_then(|n| core::str::from_utf8(buf.get(..n)?).ok())
                .unwrap_or("");
            let mut st = self.st.borrow_mut();
            if st.home_cfg.path.is_empty() {
                st.home_cfg.path = String::from(path);
            }
            st.booted = true;
            drop(st);
            self.watch.notify();
        }
        let _reset = Reset(self);
        join4(
            self.fore_task(),
            self.home_task(),
            self.supervise(),
            self.audio_task(),
        )
        .await
        .0
    }

    // -------------------------------------------------------------------------------------
    // operations behind the facade

    /// Queues a foreground run; whatever runs there now is replaced.
    pub(crate) fn start(&self, path: &str, arg: &str, detached: bool) -> Rc<Ticket> {
        let ticket = Rc::new(Ticket {
            apps: RefCell::new(Vec::new()),
            done: RefCell::new(None),
            cancelled: Cell::new(false),
        });
        let mut st = self.st.borrow_mut();
        let old = st.pending.replace(Launch {
            path: vfs::path::normalize(path),
            arg: String::from(arg),
            ticket: ticket.clone(),
            detached,
        });
        if let Some(old) = old {
            *old.ticket.done.borrow_mut() =
                Some(Err(String::from("another app was started instead")));
        }
        if let Some(app) = &st.fore {
            app.kill(KillReason::Replaced);
        }
        drop(st);
        self.watch.notify();
        ticket
    }

    /// Gives up a run (the shell command was cancelled).
    pub(crate) fn cancel(&self, ticket: &Rc<Ticket>) {
        ticket.cancelled.set(true);
        let mut st = self.st.borrow_mut();
        if st
            .pending
            .as_ref()
            .is_some_and(|l| Rc::ptr_eq(&l.ticket, ticket))
        {
            st.pending = None;
        }
        drop(st);
        if let Some(app) = ticket.apps.borrow().last() {
            if !app.ended.get() {
                app.kill(KillReason::Cancelled);
            }
        }
        self.watch.notify();
    }

    pub(crate) async fn stop(&self, what: &str) -> Result<(), String> {
        let target = {
            let mut st = self.st.borrow_mut();
            // A run that has not started yet.
            let queued = st.pending.as_ref().is_some_and(|l| {
                l.path == vfs::path::normalize(what)
                    || vfs::path::basename(&l.path) == what
                    || fsmap::safe_name("", &l.path) == what
            });
            if queued {
                if let Some(l) = st.pending.take() {
                    *l.ticket.done.borrow_mut() = Some(Err(String::from("stopped")));
                }
                drop(st);
                self.watch.notify();
                return Ok(());
            }
            let found = st
                .fore
                .iter()
                .chain(st.home.iter())
                .find(|a| names_app(a, what))
                .cloned();
            if let Some(app) = &found {
                if app.slot == Slot::Home {
                    st.home_cfg.stopped = true;
                }
            }
            found
        };
        let Some(app) = target else {
            let st = self.st.borrow();
            let running: Vec<&str> = st
                .fore
                .iter()
                .chain(st.home.iter())
                .map(|a| a.name.as_str())
                .collect();
            return Err(if running.is_empty() {
                format!("no app is running (`{what}` not found)")
            } else {
                format!("no running app `{what}` (running: {})", running.join(", "))
            });
        };
        app.kill(KillReason::Stopped);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = self.watch.gen();
            let gone = {
                let st = self.st.borrow();
                !st.fore.iter().chain(st.home.iter()).any(|a| a.id == app.id)
            };
            if gone {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!("`{}` did not stop in time", app.name));
            }
            select(self.watch.changed(seen), Timer::at(deadline)).await;
        }
    }

    pub(crate) async fn set_home(&self, path: &str) -> Result<(), String> {
        let builtin = matches!(path, "" | "default" | "clock" | "none" | "builtin");
        let (path, offer) = if builtin {
            (String::new(), None)
        } else {
            let p = vfs::path::normalize(path);
            let (name, fullscreen) = self.validate(&p).await?;
            let offer = ScreenApp {
                name,
                fullscreen,
                slot: Slot::Home,
            };
            (p, Some(offer))
        };
        if !self
            .settings
            .lock()
            .await
            .set(KEY_HOME, path.as_bytes())
            .await
        {
            return Err(String::from("cannot save the setting"));
        }
        let mut st = self.st.borrow_mut();
        st.home_cfg = HomeCfg {
            path,
            offer,
            ..HomeCfg::default()
        };
        if let Some(home) = &st.home {
            home.kill(KillReason::Changed);
        }
        drop(st);
        self.watch.notify();
        Ok(())
    }

    pub(crate) fn home_path(&self) -> String {
        self.st.borrow().home_cfg.path.clone()
    }

    // -------------------------------------------------------------------------------------
    // /proc/apps

    pub(crate) fn proc_text(&self, out: &mut String) {
        let st = self.st.borrow();
        let now = Instant::now();
        let policy = &self.cfg.policy;
        let budget = &self.cfg.budget;
        let loaded: Vec<&Rc<AppShared>> = st.fore.iter().chain(st.home.iter()).collect();
        let ext: usize = loaded.iter().map(|a| a.mem.get().external()).sum();
        let int: usize = loaded.iter().map(|a| a.mem.get().internal()).sum();
        let _ = writeln!(
            out,
            "apps: {} loaded, memory {} KB of {} KB external, about {} KB of {} KB internal",
            loaded.len(),
            kb(ext),
            kb(budget.external_bytes),
            kb(int),
            kb(budget.internal_bytes)
        );
        for a in &loaded {
            let state = if a.control.kill_requested() {
                "stopping"
            } else if a.paused.get() {
                "paused"
            } else {
                "running"
            };
            let screen = if a.on_screen.get() {
                "visible"
            } else {
                "hidden"
            };
            let m = a.mem.get();
            let (fuel_s, cpu) = a.rates(now, policy.fuel_per_ms);
            let frames = a.frames.get();
            let fuel = a.fuel.get();
            let up = now.saturating_duration_since(a.started).as_secs();
            let _ = writeln!(
                out,
                "{} {} {} {} mem {}K code{} + {}K memory + {}K screen  cpu {}.{}%  \
                 fuel {} ({}/s{})  frames {}  up {}s  {}",
                a.name,
                a.slot.tag(),
                state,
                screen,
                kb(m.heap),
                if m.measured { "" } else { " (est.)" },
                kb(m.linear),
                kb(m.screen),
                cpu / 10,
                cpu % 10,
                fuel,
                fuel_s,
                fuel.checked_div(frames)
                    .map_or(String::new(), |per| format!(", {per}/frame")),
                frames,
                up,
                a.path,
            );
        }
        if let Some(l) = &st.pending {
            let _ = writeln!(out, "starting: {}", l.path);
        }
        let c = &st.home_cfg;
        if c.path.is_empty() {
            let _ = writeln!(out, "home: default (built-in clock)");
        } else {
            let note = if c.disabled {
                format!(
                    " (disabled after {} failures; `home set` it again or rebuild it)",
                    c.crashes
                )
            } else if c.stopped {
                String::from(" (stopped; `home set` starts it again)")
            } else if c.crashes > 0 {
                format!(" ({} failures, restarting)", c.crashes)
            } else if st.home.is_none() {
                String::from(" (not loaded: starts when the home screen shows)")
            } else {
                String::new()
            };
            let _ = writeln!(out, "home: {}{note}", c.path);
        }
        for h in st.history.iter().rev() {
            let ago = now.saturating_duration_since(h.at).as_secs();
            let _ = writeln!(
                out,
                "{} {} ({}, {}s ago, {} frames, {} fuel)",
                if h.ok { "ended:" } else { "last error:" },
                h.message,
                h.slot.tag(),
                ago,
                h.frames,
                h.fuel
            );
        }
        for a in &loaded {
            let tail = a.log.borrow().tail(8, 1024);
            if !tail.is_empty() {
                let _ = writeln!(out, "--- log of {} (last lines) ---", a.name);
                out.push_str(&tail);
            }
        }
    }

    /// Translates a key as the UI names it.
    pub(crate) fn key_event(key: uimodel::Key, down: bool) -> Event {
        let k = match key {
            uimodel::Key::A => Key::A,
            uimodel::Key::B => Key::B,
            uimodel::Key::C => Key::C,
        };
        if down {
            Event::KeyDown(k)
        } else {
            Event::KeyUp(k)
        }
    }
}
