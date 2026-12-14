//! What crosses between the station's tasks: the channels of [`Shared`] and the messages on
//! them.

use alloc::string::String;
use alloc::vec::Vec;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;

use callaudio::wire;

use crate::{platform, side, strip, wake};

#[cfg(feature = "trace")]
pub mod trace;

/// The mutex flavour of everything shared between tasks: tasks may run on different cores
/// (firmware: UI and audio on the APP core, the rest on the PRO core).
pub type Cs = CriticalSectionRawMutex;

/// A message for the UI task (the only owner of the frontend and the display).
#[derive(Debug, Clone, PartialEq)]
pub enum UiMsg {
    /// Navigate: `uimodel::Event::Go`.
    Go(uimodel::Route),
    /// View-model update: `uimodel::Event::Model`.
    Model(uimodel::Model),
}

impl UiMsg {
    /// The texts of the chat rows in the message, and of a reply being written: the large
    /// part of a chat update (a reply may be tens of kilobytes). They cross the cores as they
    /// are (see [`Shared::set_ui_handover`]).
    fn chat_texts(&mut self) -> Vec<&mut String> {
        use uimodel::ChatUpdate as U;
        match self {
            UiMsg::Model(uimodel::Model::Chat(u)) => match u {
                U::Open { rows, .. } | U::Older { rows, .. } | U::Newer { rows, .. } => {
                    rows.iter_mut().map(|r| &mut r.text).collect()
                }
                U::Upsert(r) => alloc::vec![&mut r.text],
                U::Preview(Some(t)) => alloc::vec![t],
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }
}

/// A message on its way to the UI task, possibly on the other core.
///
/// It is plain data (`Send`): the sender gives it away completely. On the firmware the
/// allocations inside it are re-made in internal RAM first (see [`Shared::set_ui_handover`]),
/// except the texts of chat rows, which are moved: no object is shared by the two cores.
/// [`UiPort`] is the way to send.
pub struct Handover<T>(T);

impl<T> Handover<T> {
    pub(crate) fn new(v: T) -> Self {
        Self(v)
    }
}

impl Handover<UiMsg> {
    /// The message, on the UI's core. The texts of chat rows that the other core made are
    /// copied into this core's memory (on the firmware: a text of 256 bytes or more into the
    /// half of PSRAM behind this core's cache), so that drawing them does not go through the
    /// network core's cache; the originals are freed.
    pub(crate) fn receive(self) -> UiMsg {
        let mut msg = self.0;
        for t in msg.chat_texts() {
            if !t.is_empty() {
                *t = String::from(t.as_str());
            }
        }
        msg
    }
}

/// The receiver's sample rate.
pub const SONIC_RATE: u32 = sonic::modem::SAMPLE_RATE;

/// A command for the audio task.
pub enum AudioCmd {
    /// Start listening for a WiFi password: create the sonic session from `secret`, announce
    /// its URL, run the microphone into it.
    SonicStart {
        /// Session number, echoed in every [`SonicEvent`].
        id: u32,
        /// 32 bytes from the hardware RNG: the session's X25519 secret.
        secret: [u8; 32],
        /// The network the password is for (bound into the encryption).
        ssid: String,
    },
    /// Stop whatever is running and release the microphone / the speaker.
    Stop,
    /// Record: microphone samples flow into [`Shared::pcm_in`] until `RecStop` or `Stop`. On
    /// a half-duplex board a playback ends first; on a full-duplex one it goes on.
    RecStart {
        /// Sample rate in Hz.
        rate: u32,
    },
    /// End the recording (a playback goes on).
    RecStop,
    /// Play what arrives in [`Shared::pcm_out`] at this sample rate until `PlayEnd`,
    /// `PlayStop` or `Stop`. On a half-duplex board a recording ends first.
    PlayStart {
        /// Sample rate in Hz.
        rate: u32,
    },
    /// End the playback at once, dropping what is queued (a recording goes on).
    PlayStop,
    /// Everything has been queued: play it out, then report through [`Shared::audio_done`].
    PlayEnd,
    /// Play out what is queued and report through [`Shared::audio_done`], but keep the speaker
    /// for more (a pause in a call).
    PlayDrain,
    /// Play a sine tone, then report through [`Shared::audio_done`].
    Tone {
        /// Frequency in Hz.
        hz: u32,
        /// Duration in milliseconds.
        ms: u32,
    },
}

/// A block of PCM samples on its way between the cores (inline: internal RAM, no heap).
#[derive(Clone, Copy)]
pub struct PcmBlock {
    /// Valid samples in `data`.
    pub len: u8,
    /// Mono samples.
    pub data: [i16; PcmBlock::CAP],
}

impl PcmBlock {
    /// Samples per block.
    pub const CAP: usize = 128;
}

/// What the audio task is doing (in [`Shared::audio_state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioState {
    /// Nothing: microphone and speaker are free.
    Idle = 0,
    /// Listening for a WiFi password.
    Sonic = 1,
    /// Recording (the shell, the conversations).
    Recording = 2,
    /// Playing (the shell, the conversations, a tone).
    Playing = 3,
    /// Listening for the wake word: the microphone is on, but anyone may have it.
    Wake = 4,
    /// The wake word was heard: the microphone records what is said next (see `preroll`).
    PreRoll = 5,
    /// Recording and playing at once (full-duplex boards).
    Both = 6,
}

/// What the audio task reports about a sonic session.
pub enum SonicEvent {
    /// The session exists and the microphone runs; show this URL as a QR code.
    Ready {
        /// Session number.
        id: u32,
        /// The URL of the password page.
        url: String,
    },
    /// The receiver changed phase.
    Phase {
        /// Session number.
        id: u32,
        /// The phase to show.
        phase: uimodel::SonicPhase,
    },
    /// A password was received and decrypted. The session is gone, the microphone is off.
    Password {
        /// Session number.
        id: u32,
        /// The password (wiped on drop).
        password: sonic::Password,
    },
    /// The session could not start or the microphone failed; nothing is running.
    Failed {
        /// Session number.
        id: u32,
        /// Why.
        error: platform::AudioError,
    },
}

/// Where the station is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Splash: loading settings, looking for a saved network.
    Boot,
    /// The WiFi setup screens own the display.
    WifiSetup,
    /// The cloud side (or, without a cloud configuration, the offline home screen) owns the
    /// display (the link may come and go underneath).
    Online,
}

/// A text from outside the station (feature `hooks`: the simulator's scripts and the
/// firmware's bring-up console).
#[cfg(feature = "hooks")]
pub enum Hook {
    /// Speak `text` as a bot's reply to a spoken message is spoken, outside any chain (the
    /// console's `tts`).
    Speak(String),
    /// The user "spoke" `text` to the bot with the UI handle `bot`: what the wake word does
    /// with a message (`convo::Conversations::send_voice`); the bot's replies are spoken.
    SendVoice { bot: u32, text: String },
}

/// The channels between the station's tasks. Create one (it is `const`-constructible, so it can
/// be a `static`) and hand a reference to each task.
pub struct Shared {
    /// A second task of the network core's executor for the conversations (see [`side`]).
    pub side: side::Side,
    /// A call's uplink as ready frames, from the audio task to the call (see [`wire`]).
    pub mic_wire: wire::MicWire,
    /// To the UI task: navigation and view-model updates.
    pub to_ui: Channel<Cs, Handover<UiMsg>, 16>,
    /// From the UI task: what the user asked for.
    pub actions: Channel<Cs, uimodel::Action, 8>,
    /// Latest (microphone, speaker) levels 0..=100 for the on-screen meters (lossy: newest
    /// wins).
    pub mic_level: Signal<Cs, (u8, u8)>,
    /// Speaker volume 0..=100 (the app task keeps it in step with the settings).
    pub volume: core::sync::atomic::AtomicU8,
    /// To the audio task.
    pub audio_cmd: Channel<Cs, AudioCmd, 4>,
    /// From the audio task.
    pub sonic_events: Channel<Cs, SonicEvent, 8>,
    /// What the audio task is doing ([`AudioState`] as a number).
    pub audio_state: core::sync::atomic::AtomicU8,
    /// Recorded samples, audio task → shell (`/dev/mic.wav`). Lossy when nobody reads.
    pub pcm_in: Channel<Cs, PcmBlock, 8>,
    /// Samples to play, shell → audio task (`/dev/speaker`); a full queue is the flow control.
    /// 24 blocks are 128 ms of a call's 24 kHz: together with the driver's ring this is what
    /// the speaker lives on while the network core is busy with something else (a TLS
    /// handshake keeps it for up to 150 ms in one piece; measured on the board).
    pub pcm_out: Channel<Cs, PcmBlock, 24>,
    /// A playback or tone has finished (true) or failed (false).
    pub audio_done: Signal<Cs, bool>,
    /// The wake-word mode the audio task should be in when it has nothing else to do: 0 = do
    /// not listen, else see [`wake::wake_mode`].
    pub wake_mode: core::sync::atomic::AtomicU8,
    /// "Look at `wake_mode` again."
    pub wake_poke: Signal<Cs, ()>,
    /// The detector, built by the side that switches listening on, for the audio task.
    pub wake_state: Signal<Cs, alloc::boxed::Box<wake::WakeState>>,
    /// Detections, audio task → cloud side.
    pub wake_events: Channel<Cs, wake::WakeEvent, 1>,
    /// "There is new audio in the pre-roll buffer" (audio task → its reader).
    pub preroll_fed: Signal<Cs, ()>,
    /// Where an app may draw, as the UI last reported it (`uimodel::Frontend::app_surface`;
    /// newest wins).
    pub app_surface: Signal<Cs, Option<uimodel::AppSurface>>,
    /// An app's picture on its way to the framebuffer (see [`strip`]).
    pub strips: strip::StripSlot,
    /// Applied to every message on its way to the UI task (see [`Shared::set_ui_handover`]).
    ui_handover: core::sync::atomic::AtomicPtr<()>,
    /// "Fetch the wall-clock time now" for the time job.
    pub(crate) time_request: Signal<Cs, ()>,
    /// Unix time obtained by the time job.
    pub(crate) time_result: Signal<Cs, u64>,
    /// The UI task has drawn its first screen and serves input.
    pub ui_ready: core::sync::atomic::AtomicBool,
    /// When the last touch or key arrived: seconds since start + 1 (0 = none yet).
    pub last_input: core::sync::atomic::AtomicU32,
    /// Touches and key presses so far (counted at the press): one during a spoken reply stops
    /// it (`voice::speech`).
    pub presses: core::sync::atomic::AtomicU32,
    /// The radio has been allowed to sleep between beacons (`wifi::POWER_SAVE_AFTER`). Whoever
    /// notices that something happens then tells the app task at once: the UI task with
    /// `input_wake` at a touch or a key, the PRO-core side with [`hub::Hub::net_wanted`].
    pub radio_dozes: core::sync::atomic::AtomicBool,
    pub input_wake: Signal<Cs, ()>,
    /// How far the UI task wants the backlight turned down ([`dim::Level`]), and that it
    /// changed; `dim_enabled` false: never.
    pub screen_level: core::sync::atomic::AtomicU8,
    pub screen_level_changed: Signal<Cs, ()>,
    pub dim_enabled: core::sync::atomic::AtomicBool,
    /// Lines the owner typed on the console for the station (`fwupdate status`, …); the
    /// answers go to the log.
    pub console: Channel<Cs, String, 2>,
    /// "Join this network" from the firmware's debug console (hardware bring-up builds only).
    #[cfg(feature = "bringup")]
    pub bringup_join: Signal<Cs, platform::Credentials>,
    /// Everything that crossed the channels, for assertions (simulation only).
    /// Texts from outside the station (see [`Hook`]).
    #[cfg(feature = "hooks")]
    pub hooks: Channel<Cs, Hook, 2>,
    #[cfg(feature = "trace")]
    pub trace: trace::Trace,
}

impl Shared {
    /// Empty channels.
    pub const fn new() -> Self {
        Self {
            side: side::Side::new(),
            mic_wire: wire::MicWire::new(),
            to_ui: Channel::new(),
            actions: Channel::new(),
            mic_level: Signal::new(),
            volume: core::sync::atomic::AtomicU8::new(60),
            audio_cmd: Channel::new(),
            sonic_events: Channel::new(),
            audio_state: core::sync::atomic::AtomicU8::new(0),
            pcm_in: Channel::new(),
            pcm_out: Channel::new(),
            audio_done: Signal::new(),
            wake_mode: core::sync::atomic::AtomicU8::new(0),
            wake_poke: Signal::new(),
            wake_state: Signal::new(),
            wake_events: Channel::new(),
            preroll_fed: Signal::new(),
            app_surface: Signal::new(),
            strips: strip::StripSlot::new(),
            ui_handover: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
            time_request: Signal::new(),
            time_result: Signal::new(),
            ui_ready: core::sync::atomic::AtomicBool::new(false),
            last_input: core::sync::atomic::AtomicU32::new(0),
            presses: core::sync::atomic::AtomicU32::new(0),
            radio_dozes: core::sync::atomic::AtomicBool::new(false),
            input_wake: Signal::new(),
            screen_level: core::sync::atomic::AtomicU8::new(0),
            screen_level_changed: Signal::new(),
            dim_enabled: core::sync::atomic::AtomicBool::new(true),
            console: Channel::new(),
            #[cfg(feature = "bringup")]
            bringup_join: Signal::new(),
            #[cfg(feature = "hooks")]
            hooks: Channel::new(),
            #[cfg(feature = "trace")]
            trace: trace::Trace::new(),
        }
    }
}

impl Shared {
    /// Install a function every UI message passes through before it is queued for the UI
    /// task. The firmware uses it to re-allocate the message in internal RAM: the sender (PRO
    /// core) may have built it in PSRAM, the UI task runs on the other core, and ARCHITECTURE
    /// §5 wants what crosses the cores handed over through internal RAM. Call once at start.
    ///
    /// The texts of chat rows do not pass through it: they are moved out first and put back
    /// into its result, so they cross the cores where they are (PSRAM for any of 256 bytes or
    /// more), handed over whole like the detector's state — plain bytes that one side owns at
    /// a time (`crosscore`). A chat page of long replies would otherwise take as much internal
    /// RAM as it has text, and the UI kept that copy for as long as the rows were on screen.
    pub fn set_ui_handover(&self, f: fn(UiMsg) -> UiMsg) {
        self.ui_handover.store(
            f as *const () as *mut (),
            core::sync::atomic::Ordering::Release,
        );
    }

    /// Queue `msg` for the UI task; the future waits while the queue is full. (Not an `async
    /// fn`: the message goes straight into the channel's future, without a state machine of
    /// its own around it in every caller's.)
    pub(crate) fn send_ui(&self, msg: UiMsg) -> impl core::future::Future<Output = ()> + '_ {
        #[cfg(feature = "trace")]
        self.trace.push(trace::TraceItem::Ui(msg.clone()));
        let msg = self.hand_over(msg);
        self.to_ui.send(Handover::new(msg))
    }

    /// [`Shared::send_ui`] for code that cannot wait. False: the queue was full and the
    /// message is lost.
    pub(crate) fn try_send_ui(&self, msg: UiMsg) -> bool {
        #[cfg(feature = "trace")]
        self.trace.push(trace::TraceItem::Ui(msg.clone()));
        let msg = self.hand_over(msg);
        self.to_ui.try_send(Handover::new(msg)).is_ok()
    }

    pub(crate) fn hand_over(&self, msg: UiMsg) -> UiMsg {
        let p = self.ui_handover.load(core::sync::atomic::Ordering::Acquire);
        if p.is_null() {
            msg
        } else {
            // SAFETY: only `set_ui_handover` stores here, and it stores a `fn(UiMsg) -> UiMsg`
            let f: fn(UiMsg) -> UiMsg = unsafe { core::mem::transmute(p) };
            let mut msg = msg;
            let texts: Vec<String> = msg.chat_texts().into_iter().map(core::mem::take).collect();
            let mut msg = f(msg);
            for (t, text) in msg.chat_texts().into_iter().zip(texts) {
                *t = text;
            }
            msg
        }
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    /// The firmware's hand-over re-makes a message in internal RAM; here it checks that the
    /// texts of chat rows did not come through it.
    fn copy_without_texts(mut msg: UiMsg) -> UiMsg {
        assert!(msg.chat_texts().iter().all(|t| t.is_empty()));
        msg.clone()
    }

    #[test]
    fn chat_texts_cross_the_cores_without_a_copy_in_internal_ram() {
        let shared = Shared::new();
        shared.set_ui_handover(copy_without_texts);
        let long = "длинный ответ ".repeat(2000);
        let row = |id, text: &str| uimodel::ChatRow {
            id,
            kind: uimodel::RowKind::Bot,
            text: text.to_string(),
            pending: false,
        };
        for u in [
            uimodel::ChatUpdate::Open {
                bot: 1,
                session: 2,
                title: "Grok".into(),
                rows: vec![row(2, "short"), row(4, &long)],
                more_older: true,
            },
            uimodel::ChatUpdate::Older {
                rows: vec![row(1, &long)],
                more_older: false,
            },
            uimodel::ChatUpdate::Upsert(row(6, &long)),
            uimodel::ChatUpdate::Preview(Some(long.clone())),
        ] {
            let msg = UiMsg::Model(uimodel::Model::Chat(u));
            let sent = shared.hand_over(msg.clone());
            assert_eq!(Handover::new(sent).receive(), msg);
        }
    }
}
