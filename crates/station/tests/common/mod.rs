//! What the cloud-side test files share: the `Lab` (the station's tasks on the mock platform,
//! talking over real TCP to an in-process `fakegrok`), sign-in, and a few ways around the UI.
//!
//! For a look at what happens: `CLOUD_SHOTS=<dir>` saves the glass at the interesting moments
//! as PNG files (one folder per test), `CLOUD_ECHO=1` prints the shell commands and their
//! output, `STATION_LOG=1` the station's log.

// (each test file uses its own part of this)
#![allow(dead_code)]

mod audio;
#[allow(unused_imports)]
pub use audio::*;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use embassy_futures::join::join;
use fakegrok::computer::{EnqueueSpec, RequestRecord};
use fakegrok::{Fake, Options};
use grokclient::computer::BrokerConfig;
use serde_json::{json, Value};
use station::platform::{BoardCaps, Key};
use station::settings::{Permission, Settings};
use stationsim::{
    offload, run, run_station_with, Ap, Ctl, FrameBuf, Outcome, SimRng, TcpNet, TimeMode, World,
};
use station::{CloudConfig, Config};
use uikit::strings::EN as T;
use uimodel::{Model, SignInModel};

pub struct Lab {
    pub rt: tokio::runtime::Runtime,
    pub fake: Arc<Fake>,
    pub world: World,
    pub cfg: Config,
    /// "The network is down" for the station's connector.
    pub offline: Rc<Cell<bool>>,
    /// Every connection the station opened.
    pub connects: Rc<RefCell<Vec<Connect>>>,
    boots: Cell<u64>,
}

/// The moment a connection was opened: how many lines the station's log had, and what the
/// radio had been told last (`true`: it may sleep).
#[derive(Debug, Clone, Copy)]
pub struct Connect {
    pub log_lines: usize,
    pub radio: Option<bool>,
}

pub fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Test timing of the computer channel: quick redials.
pub fn tune(cfg: &mut BrokerConfig) {
    let ms = embassy_time::Duration::from_millis;
    cfg.timing.watch_backoff = (ms(100), ms(500));
    cfg.timing.silent_backoff = (ms(100), ms(500));
    cfg.timing.channel_retry = ms(200);
    cfg.timing.poll_backoff = (ms(100), ms(500));
    cfg.timing.issue_backoff = (ms(200), ms(1000));
}

impl Lab {
    /// Production-like: a server-authoritative credential, "Bot access: always".
    pub fn new(caps: BoardCaps) -> Lab {
        Lab::with(caps, json!({}), Permission::Always)
    }

    /// `fake_config`: overrides of the fake's configuration; `permission`: the stored "Bot
    /// access" setting.
    pub fn with(caps: BoardCaps, fake_config: Value, permission: Permission) -> Lab {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut opts = Options::for_tests();
        opts.config = opts
            .config
            .patched(&json!({"strict_headers": true, "checksum": "strict"}))
            .unwrap()
            .patched(&fake_config)
            .unwrap();
        let fake = Arc::new(rt.block_on(Fake::start(opts)).expect("fakegrok starts"));
        let urls = fake.urls();
        // an open network that is already saved: the station goes online by itself
        let world = World::new(caps);
        world.add_ap(Ap::open("Lab", -50));
        {
            let mut w = world.wifi.borrow_mut();
            w.scan_time = embassy_time::Duration::from_millis(60);
            w.connect_time = embassy_time::Duration::from_millis(60);
        }
        run(TimeMode::Virtual, async {
            let mut kv = world.kv_dev();
            let mut s = Settings::load(&mut kv).await;
            s.remember("Lab", b"");
            s.save_networks(&mut kv).await.unwrap();
            // with a server-authoritative credential the server decides with this setting
            s.permission = permission;
            s.save_cfg(&mut kv).await.unwrap();
        });
        let plain = urls.api_plain.trim_start_matches("http://").to_string();
        let (host, port) = plain.rsplit_once(':').unwrap();
        let mut cfg = Config {
            time_host: leak(host.to_string()),
            time_port: port.parse().unwrap(),
            time_path: "/",
            cloud: Some(CloudConfig {
                api_base: leak(urls.api_plain.clone()),
                website_base: leak(urls.website_plain.clone()),
                tune: Some(tune),
                ..CloudConfig::default()
            }),
            ..stationsim::config()
        };
        cfg.tuning.connected_hold = embassy_time::Duration::from_millis(100);
        cfg.tuning.save_delay = embassy_time::Duration::from_millis(300);
        Lab {
            rt,
            fake,
            world,
            cfg,
            offline: Rc::new(Cell::new(false)),
            connects: Rc::new(RefCell::new(Vec::new())),
            boots: Cell::new(0),
        }
    }

    pub fn cloud(&mut self) -> &mut CloudConfig {
        self.cfg.cloud.as_mut().unwrap()
    }

    /// Boot the station and run a script beside it. `Outcome::Exit` = the station rebooted;
    /// the settings store and the flash of the `World` survive into the next call.
    pub fn go<T>(&self, script: impl AsyncFnOnce(&Ctl<'_>) -> T) -> Outcome<T> {
        // a device has a real random source: a boot must not repeat the previous one's numbers
        self.boots.set(self.boots.get() + 1);
        let rng = SimRng(0x1234_5678_9abc_def1 ^ (self.boots.get() << 32));
        let (connects, wifi) = (self.connects.clone(), self.world.wifi.clone());
        let net = TcpNet {
            offline: self.offline.clone(),
            on_connect: Some(Rc::new(move || {
                connects.borrow_mut().push(Connect {
                    log_lines: stationsim::log_lines().len(),
                    radio: wifi.borrow().power_save.last().copied(),
                });
            })),
        };
        run_station_with(
            &self.world,
            &self.cfg,
            TimeMode::Real,
            self.world.parts_with(net, rng),
            script,
        )
    }

    /// Run a blocking call on the fake without stopping the station.
    pub async fn on_fake<T: Send + 'static>(
        &self,
        f: impl FnOnce(&tokio::runtime::Handle, &Fake) -> T + Send + 'static,
    ) -> T {
        let (h, fake) = (self.rt.handle().clone(), self.fake.clone());
        offload(move || f(&h, &fake)).await
    }

    /// The machine id, once the station is online as a computer.
    pub async fn machine(&self) -> String {
        self.on_fake(|h, f| h.block_on(f.wait_online("first", Duration::from_secs(20))))
            .await
            .expect("the station comes online")
    }

    /// Wait until a request is closed.
    pub async fn done(&self, id: &str) -> RequestRecord {
        let id = id.to_string();
        // (unwrapped here, not in the helper thread, where a panic would leave the script waiting)
        let record = self
            .on_fake(move |h, f| h.block_on(f.wait_request(&id, Duration::from_secs(30))))
            .await;
        record.expect("the request completes")
    }

    /// Queue a request and wait for its record.
    pub async fn request(&self, spec: EnqueueSpec) -> RequestRecord {
        let machine = self.machine().await;
        let id = self.fake.enqueue(&machine, spec).expect("enqueue");
        self.done(&id).await
    }

    pub async fn sh(&self, command: &str) -> RequestRecord {
        self.request(EnqueueSpec::shell(command)).await
    }

    /// A command that must succeed; its output.
    pub async fn ok(&self, command: &str) -> String {
        let r = self.sh(command).await;
        assert_eq!(r.exit_code, Some(0), "{command}: {r:?}");
        if std::env::var_os("CLOUD_ECHO").is_some() {
            eprintln!("$ {command}\n{}{}", r.stdout, r.stderr);
        }
        r.stdout
    }

    /// The sign-in screen with a code: the login URL, which is also what the QR code says.
    pub async fn login_url(&self, c: &Ctl<'_>) -> String {
        let line = c
            .wait_log("signin: code ready: ", 20_000)
            .await
            .expect("a sign-in code");
        let url = line.split("code ready: ").nth(1).unwrap().to_string();
        assert!(
            c.wait_until(8000, || c.read_qr().is_some()).await,
            "the sign-in QR is on the screen"
        );
        assert_eq!(
            c.read_qr().unwrap(),
            url,
            "the QR code carries the login URL"
        );
        // the code beside it is the one the login page shows for this login
        let shown = c.models().into_iter().rev().find_map(|m| {
            if let Model::SignIn(SignInModel::Code { code, .. }) = m {
                Some(code)
            } else {
                None
            }
        });
        let pending: Vec<_> = self
            .fake
            .logins()
            .into_iter()
            .filter(|l| l.state == fakegrok::auth::LoginState::Pending)
            .collect();
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(shown.as_deref(), Some(pending[0].short_code.as_str()));
        assert_eq!(
            pending[0].device_name, c.world.caps.name,
            "the login page names the device"
        );
        if c.world.caps.screen.width >= 320 {
            // (the small screen shows the code on a second page)
            for part in pending[0].short_code.split('-') {
                assert!(
                    c.sees(part),
                    "the code {:?} is on the screen",
                    pending[0].short_code
                );
            }
        }
        url
    }

    /// From boot to the home screen: sign in (approved by the fake's user) and answer the
    /// skill question, by touch or with the two keys of a board without touch.
    pub async fn sign_in(&self, c: &Ctl<'_>, skill: bool) {
        self.login_url(c).await;
        shot(c, "signin");
        assert_eq!(self.fake.approve_all(), 1);
        assert!(c.wait_log("cloud: signed in", 20_000).await.is_some());
        assert!(c.wait_log("ui: route Skill", 10_000).await.is_some());
        c.settle(3000).await;
        shot(c, "skill");
        let touch = c.world.caps.input.touch;
        match (skill, touch) {
            (true, true) => assert!(c.tap_text(T.yes).await, "a Yes button"),
            (false, true) => assert!(c.tap_text(T.skill_later).await, "a Not now button"),
            // two buttons (the e-paper board's screens): "Yes" has the focus, PWR twice chooses;
            // "Not now" is the next option
            (true, false) => c.double(Key::B).await,
            (false, false) => {
                c.single(Key::B).await;
                c.double(Key::B).await;
            }
        }
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
    }

    /// Run `f` inside the fake's runtime (for calls that spawn its tasks: a bot that writes,
    /// a scripted reply).
    pub fn on<R>(&self, f: impl FnOnce(&Fake) -> R) -> R {
        let _guard = self.rt.enter();
        f(&self.fake)
    }

    pub fn no_violations(&self) {
        let v = self.fake.violations();
        assert!(v.is_empty(), "protocol violations: {v:#?}");
    }
}

/// Two buttons (the e-paper board's screens): step the focus down (PWR) until the row or option
/// that says `text` has it, then choose it (PWR twice).
pub async fn paper_choose(c: &Ctl<'_>, text: &str) {
    for _ in 0..40 {
        c.settle(1000).await;
        if stationsim::paper_focused(&c.glass(), text) {
            c.double(Key::B).await;
            return;
        }
        c.single(Key::B).await;
    }
    shot(c, "no-focus");
    panic!("the focus never reached {text:?}");
}

/// Two buttons: from Home to Settings (up wraps to it, PWR twice opens it).
pub async fn paper_settings(c: &Ctl<'_>) {
    c.single(Key::A).await;
    c.double(Key::B).await;
    assert!(c.wait_log("ui: route Settings", 5000).await.is_some());
}

/// Save the glass for a look (only with `CLOUD_SHOTS=<dir>`).
pub fn shot(c: &Ctl<'_>, name: &str) {
    if let Some(dir) = std::env::var_os("CLOUD_SHOTS") {
        let test = std::thread::current().name().unwrap_or("test").to_string();
        let _ = c.glass().save_png(
            &std::path::Path::new(&dir)
                .join(test)
                .join(format!("{name}.png")),
        );
    }
}

/// Home → Settings, as on the Core2: key C.
pub async fn open_settings(c: &Ctl<'_>) {
    c.key(Key::C, 80).await;
    assert!(
        c.wait_text(T.set_brightness, 3000).await,
        "the settings list"
    );
}

/// Tap the button of a dialog whose label also appears elsewhere (title, the row behind it).
pub async fn tap_last(c: &Ctl<'_>, text: &str) {
    let hits = c.find_text(text);
    let b = hits
        .last()
        .unwrap_or_else(|| panic!("{text:?} is not on the screen"));
    c.tap(b.cx() as i16, b.cy() as i16).await;
}

/// Settings → Reboot → confirm. The station restarts, which ends the run.
pub async fn reboot(c: &Ctl<'_>) {
    if !c.sees(T.set_account) && !c.sees(T.set_about) {
        open_settings(c).await;
    }
    assert!(c.scroll_to_text(T.set_reboot).await);
    assert!(c.tap_text(T.set_reboot).await);
    assert!(c.wait_text(T.set_reboot_q, 3000).await);
    c.settle(2000).await;
    tap_last(c, T.set_reboot_yes).await;
    c.sleep(20_000).await;
    panic!("the station should have rebooted");
}

/// Run `during` and collect every distinct picture the glass shows meanwhile (sampled every
/// 5 ms), the one at the start included.
pub async fn frames_during<T>(
    c: &Ctl<'_>,
    during: impl core::future::Future<Output = T>,
) -> (T, Vec<FrameBuf>) {
    let frames = core::cell::RefCell::new(vec![c.glass()]);
    let stop = Cell::new(false);
    let sample = async {
        let mut flushes = c.world.display.borrow().flushes;
        while !stop.get() {
            let n = c.world.display.borrow().flushes;
            if n != flushes {
                flushes = n;
                let g = c.glass();
                if frames.borrow().last() != Some(&g) {
                    frames.borrow_mut().push(g);
                }
            }
            c.sleep(5).await;
        }
    };
    let work = async {
        let t = during.await;
        stop.set(true);
        t
    };
    let (t, ()) = join(work, sample).await;
    (t, frames.into_inner())
}

/// What the audio task does now ([`station::AudioState`]).
pub fn audio_state(c: &Ctl<'_>) -> u8 {
    c.shared
        .audio_state
        .load(std::sync::atomic::Ordering::Acquire)
}

/// The audio task records for somebody (the shell, an app, dictation, a call). Not
/// `mic.active`: the microphone is also on while "Hey Grok" is listened for (the default),
/// which whoever asks for the microphone interrupts at once.
pub fn recording(c: &Ctl<'_>) -> bool {
    audio_state(c) == station::AudioState::Recording as u8
}

/// Nobody has the microphone or the speaker: both are closed, or only the "Hey Grok" listener
/// has the microphone open.
pub fn devices_free(c: &Ctl<'_>) -> bool {
    let (mic, state) = (c.world.mic.borrow().active, audio_state(c));
    !c.world.speaker.borrow().active
        && ((!mic && state == station::AudioState::Idle as u8)
            || (mic && state == station::AudioState::Wake as u8))
}
