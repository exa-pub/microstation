//! The composition root: what the PRO-core side of the station is made of and how its parts
//! are joined. Everything else is a service that knows the hub and the leaves below it; only
//! this file knows them all.
//!
//! ```text
//! app_task ─┬─ WiFi, boot, settings (`wifi`)
//!           ├─ the wall clock, the backlight, the updater (`update`)
//!           └─ the cloud side ─┬─ files and the shell (`files`), the apps (`apps`)
//!                              ├─ the session: sign-in, skill, computer (`cloud`)
//!                              ├─ bots, chats, dictation, calls (`convo` on `voice::chat`)
//!                              ├─ what the station says (`voice::speech`)
//!                              └─ "Hey Grok", push-to-talk, the shell's `call` (`voice`)
//! ```

use alloc::rc::Rc;
use core::cell::RefCell;

use embassy_futures::select::{select, select3, select4, Either, Either3, Either4};
use embassy_time::{Duration, Timer};
use grokclient::computer::load_or_create_machine;
use grokclient::session::Session;
use shell::{Limits, SessionConfig};
use vfs::romfs::RomFile;
use vfs::setup::{standard_tree, TreeConfig};
use vfs::DevConfig;

use crate::cloud::{self, FsStation, HubClock, HubRng, NetConnector, Store};
use crate::hub::Hub;
use crate::platform::Platform;
use crate::voice::{self, Voice};
use crate::wifi::{self, Exit};
use crate::{files, CloudConfig, Config, Shared};

/// The platform pieces the PRO-core side of the station owns.
pub struct AppParts<P: Platform> {
    /// WiFi station.
    pub wifi: P::Wifi,
    /// Persistent settings store.
    pub kv: P::Kv,
    /// Wall clock.
    pub clock: P::Clock,
    /// Random numbers.
    pub rng: P::Rng,
    /// Backlight, battery, reboot.
    pub power: P::Power,
    /// Outgoing connections.
    pub net: P::Net,
    /// Heap numbers and version.
    pub sys: P::Sys,
    /// The data partition (flash filesystem).
    pub flash: P::Flash,
    /// The picture, for screenshots.
    pub screen: P::Screen,
    /// Synthetic input.
    pub inject: P::Inject,
    /// Firmware self-update: flash, slot and boot report; `None` = this station cannot
    /// update itself.
    pub update: Option<crate::update::UpdateParts<P>>,
}

/// Run the PRO-core side of the station: boot, WiFi, settings, and (with a cloud
/// configuration) sign-in, the skill, the remote computer and the apps. Returns only when a
/// reboot was requested on a platform whose [`crate::platform::Power::reboot`] returns.
pub async fn app_task<P: Platform>(
    shared: &'static Shared,
    caps: &'static crate::platform::BoardCaps,
    cfg: &'static Config,
    parts: AppParts<P>,
) -> Exit {
    let AppParts {
        wifi,
        kv,
        clock,
        rng,
        power,
        net,
        sys,
        flash,
        screen,
        inject,
        update,
    } = parts;
    let hub = Hub::<P>::new(
        shared, caps, cfg, kv, clock, rng, power, net, sys, screen, inject,
    );
    let mut app = wifi::App::new(shared, caps, cfg, hub.clone(), wifi);
    // the firmware updater: its record is read before anything else may touch the slots
    let update = crate::update::Ctl::open(&hub, update).await;
    let cloud = cloud_side(hub.clone(), flash, update.clone());
    // (the backlight is turned down when nobody uses the station: `crate::dim`)
    shared
        .dim_enabled
        .store(cfg.tuning.dim, core::sync::atomic::Ordering::Relaxed);
    let jobs = select(
        select(wifi::time_job(shared, &hub.net, cfg), wifi::dim_job(&hub)),
        crate::update::run(hub.clone(), update),
    );
    match select3(app.run(), jobs, cloud).await {
        Either3::First(exit) => exit,
        Either3::Second(Either::First(first)) => match first {
            Either::First(never) => never,
            Either::Second(never) => never,
        },
        Either3::Second(Either::Second(never)) => never,
        Either3::Third(never) => never,
    }
}

/// The read-only files every station has at its root.
static ROM: [RomFile; 2] = [
    shell::README_ROM_FILE,
    RomFile {
        path: "/API.md",
        data: include_bytes!("../../../sdk/API.md"),
    },
];

/// The cloud side, forever: the file tree and the shell, the session, the conversations, the
/// station's voice, the apps. Without a cloud configuration it only keeps the data partition
/// closed and waits.
async fn cloud_side<P: Platform>(
    hub: Rc<Hub<P>>,
    flash: P::Flash,
    update: Option<Rc<crate::update::Ctl<P>>>,
) -> ! {
    let Some(cc) = hub.cfg.cloud.as_ref() else {
        let _keep = flash;
        never().await
    };
    let voice = Voice::new(hub.clone());
    // ---- the filesystem and the shell
    let clock: Rc<dyn vfs::Clock> = Rc::new(files::FsClock(hub.clone()));
    // (the app service needs the file tree, the tree's /proc needs the apps: bound below)
    let apps = Rc::new(crate::apps::ShellApps::default());
    let root = files::mount_flash(flash, clock.clone());
    let nodes = Rc::new(files::Nodes::new(hub.clone(), apps.clone()));
    let tree = standard_tree(TreeConfig {
        root,
        rom: &ROM,
        tmp_bytes: cc.tmp_bytes,
        nodes: Some(nodes),
        dev: DevConfig::DEFAULT,
        clock,
    })
    .await;
    let vfs = match tree {
        Ok(v) => v,
        Err(e) => {
            log::error!("fs: cannot build the file tree: {e}");
            never().await
        }
    };
    let env = Rc::new(files::Env {
        hub: hub.clone(),
        apps: apps.clone(),
    });
    let shell = shell::Session::new(
        vfs,
        env,
        SessionConfig {
            limits: Limits {
                max_depth: cc.shell_depth,
                ..Limits::default()
            },
            ..SessionConfig::default()
        },
    );
    shell.register_command(Rc::new(voice::CallCommand {
        voice: voice.clone(),
    }));
    let station = FsStation::new(shell);
    // `fwupdate`: what comes through this shell comes from the bot
    if let Some(ctl) = &update {
        *ctl.vfs.borrow_mut() = Some(station.shell().vfs().clone());
    }
    station
        .shell()
        .register_command(Rc::new(crate::update::FwCommand(update)));
    let app_glue = cc.apps.then(|| {
        let glue = crate::apps::start(&hub, station.shell().vfs().clone(), cc.build_url);
        apps.bind(glue.apps());
        glue
    });
    // ---- the protocol client
    let store = Store(hub.clone());
    let connector = NetConnector(hub.clone());
    let clock = HubClock(hub.clone());
    let rng = HubRng(hub.clone());
    // (the loops and reads of this set-up stay in this function: a nested `async fn` would
    // add its own result to the frame that stays under everything the cloud side does)
    let machine = loop {
        match load_or_create_machine(&store, &rng).await {
            Ok(m) => break m,
            Err(e) => {
                log::error!("cloud: no machine identity: {e:?}");
                Timer::after(Duration::from_secs(10)).await;
            }
        }
    };
    let label = crate::skill_text::computer_label(hub.caps, &machine.machine_id);
    log::info!("cloud: computer label {label:?}");
    let session = match Session::new(
        &connector,
        &clock,
        &rng,
        &store,
        &machine.machine_id,
        cloud::client_config(&hub, cc),
    ) {
        Ok(s) => s,
        Err(e) => {
            log::error!("cloud: bad configuration: {e:?}");
            never().await
        }
    };
    let prompt = cloud::Prompt::new(hub.shared);
    let events = cloud::Events::new();
    let skill = match store.get(cloud::KEY_SKILL).await {
        Ok(Some(b)) => cloud::SkillRecord::from_bytes(&b).unwrap_or_default(),
        _ => cloud::SkillRecord::default(),
    };
    // ---- bots, chats, dictation, calls
    // (a call's uplink is 16 kHz, its downlink 24 kHz: `convo::voice::call`)
    let mic = voice::chat::Mic {
        hub: hub.clone(),
        voice: voice.clone(),
        rates: hub.caps.audio.mic_rates,
        uplink: cc.uplink_level.then(|| RefCell::new(None)),
    };
    let speaker = voice::chat::Speaker {
        hub: hub.clone(),
        rates: hub.caps.audio.speaker_rates,
    };
    let blobs = voice::chat::Blobs(station.shell());
    let chat_clock = voice::chat::ChatClock(hub.clone());
    let chat_out = voice::chat::Out {
        hub: hub.clone(),
        voice: voice.clone(),
    };
    let parts = convo::Parts {
        mic: &mic,
        speaker: &speaker,
        blobs: &blobs,
        clock: &chat_clock,
        out: &chat_out,
        // Full duplex where the audio task controls the echo (`callaudio::echo`: what the call
        // gets is already free of the bot's voice, so the session gates nothing); turns
        // elsewhere (the Core2)
        caps: if hub.caps.duplex_calls() {
            convo::BoardCaps {
                duplex: audiokit::turn::Duplex::Full,
                coupling_db: None,
            }
        } else {
            convo::BoardCaps::HALF_DUPLEX
        },
    };
    let mut chat_cfg = convo::Config::default();
    // An answer starts (and resumes after a gap) with a second of it in hand. The speaker path
    // (the queue to the audio task and the driver's ring behind it) takes about 200 ms at
    // once, and the service does not stay ahead of the playback all the time: it sends an
    // answer in pieces of 0.06 to 1.9 s, and the first ones come about as fast as they are
    // spoken (measured on the board: 2.44 s of speech in the first 2.72 s of an answer whose
    // 11.5 s were complete after 6.8 s). With 200 ms in hand the playout ran dry in the
    // middle of answers; an answer that is there at once starts at once all the same.
    chat_cfg.call.prebuffer_ms = 1000;
    // The production backend mints sockets on the production voice host: a call opens its
    // connection there while the backend's part of its set-up runs (`convo::CallConfig::
    // realtime_origin`; the TLS handshake is ~0.8 s of the Core2's time). Other backends
    // (fakegrok, tests) name their own: the connection waits for the mint.
    if cc.api_base == CloudConfig::default().api_base {
        chat_cfg.call.realtime_origin = Some("wss://api.x.ai".into());
    }
    // The transcript watch can take 3–16 s to answer at all (production, at a busy hour):
    // unread marks and previews come from the status listing, at once and then every minute.
    chat_cfg.status_poll = Some(Duration::from_secs(60));
    // Dictation: the unary call (a WAV body over HTTP/1.1; production serves it word for
    // word). The recording is as long as its buffer allows.
    chat_cfg.dictation.path = grokvoice::dictation::DictationPath::Unary;
    chat_cfg.dictation.max_duration = Duration::from_secs(cc.dictation_seconds as u64);
    if let Some(tune) = cc.tune_chat {
        tune(&mut chat_cfg);
    }
    let chat = convo::Conversations::new(&session, &parts, chat_cfg);
    // what the cloud side does not take: the voice features', the conversations', the apps'
    let others = |action| {
        let action = voice.action(&chat, action)?;
        let action = chat.action(action)?;
        match &app_glue {
            Some(glue) => glue.action(action),
            None => Some(action),
        }
    };
    // the voice features' memory: large blocks (PSRAM on the device), there only while a call
    // or a dictation runs
    let chat_run = chat.run(
        voice::chat::VoiceNet(hub.clone()),
        voice::VoiceMem::new(
            24_000 * cc.playout_seconds as usize,
            32_000 * cc.dictation_seconds as usize,
        ),
    );

    // The conversations are polled by a task of their own where the firmware has one: a
    // call wakes its task some hundred times a second, and the rest of the station need not
    // be gone through each time (`crate::side`).
    let chat_run = core::pin::pin!(chat_run);
    let chat_run = hub.shared.side.run(chat_run);

    let cloud = cloud::Cloud::new(
        hub.clone(),
        cc,
        &session,
        &store,
        &prompt,
        &events,
        &chat,
        &others,
        machine.machine_id.clone(),
        label,
        skill,
    );
    let wake = voice::Wake::new(&voice, &session, &chat, &mic);
    let apps_run = async {
        match &app_glue {
            Some(glue) => glue.run().await,
            None => never().await,
        }
    };
    // the station's voice: `say` and spoken replies (beside the app service's task)
    let speech_run =
        voice::speech::run(&voice, &session, &chat, cc.speech_spool_bytes, cc.reply_quiet);
    // tests and bring-up: texts from outside, spoken or sent as spoken messages
    #[cfg(feature = "hooks")]
    let speech_run = async {
        let hooks = async {
            loop {
                match hub.shared.hooks.receive().await {
                    crate::Hook::Speak(text) => crate::hub::speech::reply(&hub, text),
                    crate::Hook::SendVoice { bot, text } => {
                        voice::speech::start_chain(&voice, &chat, bot);
                        convo::Conversations::send_voice(&chat, bot, text);
                    }
                }
            }
        };
        match select(speech_run, hooks).await {
            Either::First(never) | Either::Second(never) => never,
        }
    };
    // Behind a pointer on purpose. Joined directly, the compiler merges the speech worker
    // into the frame of the join below: 5.9 kB more of the main stack under everything else
    // this future does — the conversations (a call's TLS handshake is the deepest point of
    // that stack) and the apps (loading one comes second).
    let speech_run: core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = _> + '_>> =
        alloc::boxed::Box::pin(speech_run);
    let apps_run = async {
        match select(apps_run, speech_run).await {
            Either::First(never) | Either::Second(never) => never,
        }
    };
    let rest = select4(
        cloud.main(&station),
        station.shell().run_background(),
        cloud.pump_events(),
        chat_run,
    );
    match select3(rest, apps_run, wake.wake_loop()).await {
        Either3::First(Either4::First(never) | Either4::Third(never)) => never,
        Either3::First(Either4::Second(never)) => match never {},
        Either3::First(Either4::Fourth(never)) => match never {},
        Either3::Second(never) | Either3::Third(never) => never,
    }
}

async fn never() -> ! {
    loop {
        core::future::pending::<()>().await
    }
}
