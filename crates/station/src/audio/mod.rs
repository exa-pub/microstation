//! The audio task: the microphone and the speaker.
//!
//! Recording and playback ([`AudioCmd::RecStart`] / [`AudioCmd::PlayStart`]) are two streams
//! the task serves side by side ([`streams`]). A half-duplex board has one of them at a time:
//! starting one direction ends the other first, as the board's `DuplexLock` demands. A
//! full-duplex board has both at once (a call's microphone stays open while the bot speaks).
//! The acoustic password receiver, the wake word and tones use the microphone or the speaker
//! alone, while no stream runs.
//!
//! The acoustic password receiver:
//!
//! On [`AudioCmd::SonicStart`] it creates the `sonic::DeviceSession` (both receivers, the
//! chime's and the classic one, on the same samples: ~60 KB of working memory, in PSRAM, that
//! live only while listening), reports the session URL, opens the microphone at 16 kHz
//! and feeds every chunk into the session. The level meter goes straight to the UI through
//! [`Shared::mic_level`] (lossy, about 16 Hz); phase changes go to the app task. When a password
//! decrypts, the microphone is released and the session is dropped (which wipes its key) before
//! the password is reported: a session never accepts a second frame. A short two-tone chime on
//! the speaker then confirms the reception to someone who is looking at a phone, not at the
//! station — and on half-duplex boards it can only play because the microphone lease is gone.

use core::cell::Cell;

use core::future::Future as _;
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::Duration;

use crate::platform::{AudioError, AudioIn, AudioOut, BoardCaps, MicStream, SpeakerStream};

use callaudio::echo::Echo;
use crate::wake::WakeState;
use crate::{AudioCmd, AudioState, PcmBlock, Shared, SONIC_RATE};

/// Samples per microphone read: 20 ms.
const CHUNK: usize = 320;

mod sonic;
mod wake;

use sonic::{listen, play_chime};
use wake::idle;

/// Hardware bring-up: a copy of what the sound receiver is fed, for the firmware's debug
/// console (`rec`), and the receiver's own numbers once a second while it is recorded.
#[cfg(feature = "bringup")]
pub mod tap {
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use embassy_sync::blocking_mutex::Mutex;

    static ARMED: AtomicBool = AtomicBool::new(false);
    static BUF: Mutex<crate::Cs, RefCell<Vec<i16>>> = Mutex::new(RefCell::new(Vec::new()));

    /// Record the next `samples` samples the receiver gets. False: no memory.
    pub fn arm(samples: usize) -> bool {
        let mut v = Vec::new();
        if v.try_reserve_exact(samples).is_err() {
            return false;
        }
        BUF.lock(|b| *b.borrow_mut() = v);
        ARMED.store(true, Relaxed);
        true
    }

    /// Still recording.
    pub fn armed() -> bool {
        ARMED.load(Relaxed)
    }

    /// Samples recorded so far.
    pub fn len() -> usize {
        BUF.lock(|b| b.borrow().len())
    }

    /// End the recording and take it.
    pub fn take() -> Vec<i16> {
        ARMED.store(false, Relaxed);
        BUF.lock(|b| core::mem::take(&mut *b.borrow_mut()))
    }

    pub(super) fn feed(pcm: &[i16]) {
        if !armed() {
            return;
        }
        BUF.lock(|b| {
            let mut b = b.borrow_mut();
            let room = b.capacity() - b.len();
            b.extend_from_slice(&pcm[..pcm.len().min(room)]);
            if b.len() == b.capacity() {
                ARMED.store(false, Relaxed);
            }
        });
    }
}

/// How long a block waits for room in `pcm_in` before it is dropped. The reader is on the
/// other core, and that core is kept for up to 150 ms in one piece by a TLS handshake (measured
/// on the board); the queue holds 64 ms. While a block waits, the microphone's own ring holds
/// what comes (320 ms on the Core2): this must stay below that.
const RECORD_HOLD: Duration = Duration::from_millis(250);

/// A command for one of the two streams (see [`streams`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Open (or open anew) at this rate.
    Start(u32),
    /// Close.
    Stop,
    /// Speaker: play out what is queued, report, close.
    End,
    /// Speaker: play out what is queued, report, stay open.
    Drain,
}

type SideCmds = Channel<NoopRawMutex, Side, 4>;

/// Record for the shell and the conversations: microphone blocks into `pcm_in` until told to
/// stop. A reader that is busy for a moment loses nothing (see [`RECORD_HOLD`]); one that stays
/// away longer loses blocks (the recording then has a gap): it never stalls the microphone.
/// Returns the `Start` that ended it (open anew), if that was what did.
///
/// `echo`: the echo control of a full-duplex board. The microphone is then read with the
/// speaker's signal, and every block goes through it before anything else sees it.
async fn record<A: AudioIn>(
    shared: &Shared,
    mic: &mut A,
    rate: u32,
    cmds: &SideCmds,
    wire: &mut Option<alloc::boxed::Box<callaudio::wire::WirePath>>,
    echo: Option<&mut Option<alloc::boxed::Box<Echo>>>,
) -> Option<Side> {
    let mut stream = match mic.open(rate).await {
        Ok(s) => s,
        Err(e) => {
            log::warn!("audio: record: {e}");
            // an empty block tells the reader that the capture has ended
            let _ = shared.pcm_in.try_send(PcmBlock {
                len: 0,
                data: [0; PcmBlock::CAP],
            });
            return None;
        }
    };
    log::info!("audio: recording at {rate} Hz");
    // (it learns the room: kept from recording to recording at the same rate)
    let mut echo = echo.map(|e| {
        if e.as_ref().is_none_or(|e| e.rate() != rate) {
            *e = Some(alloc::boxed::Box::new(Echo::new(rate)));
        }
        let e = e.as_deref_mut().unwrap();
        e.purge();
        e
    });
    // (blocks the reader did not take in time, in this recording)
    let mut lost = 0u32;
    let mut reference = [0i16; PcmBlock::CAP];
    // (what ends the recording: a new start, or anything else = stop)
    let ended = |cmd: Side| match cmd {
        Side::Start(_) => Some(cmd),
        _ => None,
    };
    loop {
        let mut block = PcmBlock {
            len: 0,
            data: [0; PcmBlock::CAP],
        };
        // A block is sent when it is full (8 ms at 16 kHz). The microphone hands out what it
        // has — on the Core2 5 ms at a time — and every block wakes its reader on the other
        // core, which there is the whole station's task: 200 blocks a second cost that core
        // more than the samples in them (seen while a call read the rest of a cut-off
        // answer).
        let with_ref = echo.is_some();
        let filled = async {
            loop {
                let at = block.len as usize;
                let read = if with_ref {
                    stream
                        .read_with_ref(&mut block.data[at..], &mut reference[at..])
                        .await
                } else {
                    stream.read(&mut block.data[at..]).await
                };
                match read {
                    Ok(n) => {
                        block.len += n as u8;
                        if block.len as usize == PcmBlock::CAP || n == 0 {
                            break Ok(());
                        }
                    }
                    Err(e) => break Err(e),
                }
            }
        };
        let got = select(filled, cmds.receive()).await;
        match got {
            Either::First(Ok(())) => {
                let Some(echo) = echo.as_deref_mut() else {
                    if let Some(cmd) = send_block(shared, rate, wire, cmds, block, &mut lost).await
                    {
                        return ended(cmd);
                    }
                    continue;
                };
                // Through the echo control: what it has decided goes on, oldest first (it may
                // hold a block back for a moment, and then hand on several at once: see
                // `Echo::push`).
                let n = block.len as usize;
                echo.push(&block.data[..n], &reference[..n]);
                for e in echo.take_events() {
                    use grokvoice::turnlog::{note, What};
                    match e {
                        callaudio::echo::GateEvent::Open { held_ms } => {
                            note(What::GateOpen, held_ms, 0)
                        }
                        callaudio::echo::GateEvent::Reject { over_ms } => {
                            note(What::GateReject, over_ms, 0)
                        }
                        callaudio::echo::GateEvent::Shut => note(What::GateShut, 0, 0),
                    }
                }
                let mut out = PcmBlock {
                    len: 0,
                    data: [0; PcmBlock::CAP],
                };
                while let Some((n, _)) = echo.pop(&mut out.data) {
                    out.len = n as u8;
                    if let Some(cmd) = send_block(shared, rate, wire, cmds, out, &mut lost).await {
                        echo.purge();
                        return ended(cmd);
                    }
                }
            }
            Either::First(Err(e)) => {
                log::warn!("audio: record: {e}");
                let _ = shared.pcm_in.try_send(PcmBlock {
                    len: 0,
                    data: [0; PcmBlock::CAP],
                });
                wire.get_or_insert_with(Default::default)
                    .ended(&shared.mic_wire);
                return None;
            }
            Either::Second(cmd) => {
                if let Some(echo) = echo.as_deref_mut() {
                    echo.purge();
                }
                return ended(cmd);
            }
        }
    }
}

/// One block of a recording to its reader (see [`record`]): `Some` if a command came while it
/// waited for room.
async fn send_block(
    shared: &Shared,
    rate: u32,
    wire: &mut Option<alloc::boxed::Box<callaudio::wire::WirePath>>,
    cmds: &SideCmds,
    block: PcmBlock,
    lost: &mut u32,
) -> Option<Side> {
    // (a call that wants its uplink ready-made: `callaudio::wire`)
    let mode = shared.mic_wire.mode();
    if mode & callaudio::wire::ON != 0 {
        wire.get_or_insert_with(Default::default).feed(
            &shared.mic_wire,
            mode,
            rate,
            &block.data[..block.len as usize],
        );
        return None;
    }
    if let Err(embassy_sync::channel::TrySendError::Full(block)) = shared.pcm_in.try_send(block) {
        let room = embassy_time::with_timeout(RECORD_HOLD, shared.pcm_in.send(block));
        match select(room, cmds.receive()).await {
            Either::First(Ok(())) => {}
            Either::First(Err(_)) => {
                // dropped after the wait: the recording has a gap (the call's record notes
                // it, see `grokvoice::turnlog`)
                *lost += 1;
                grokvoice::turnlog::note(grokvoice::turnlog::What::MicDropped, *lost as u16, 0);
            }
            Either::Second(cmd) => return Some(cmd),
        }
    }
    None
}

/// Play for the shell and the conversations: blocks from `pcm_out` to the speaker until `End`
/// (then drain and report) or `Stop` (abort). Returns the `Start` that ended it, if that was
/// what did.
async fn play<O: AudioOut>(
    shared: &Shared,
    speaker: &mut O,
    rate: u32,
    cmds: &SideCmds,
) -> Option<Side> {
    speaker.set_volume(shared.volume.load(core::sync::atomic::Ordering::Relaxed));
    let mut out = match speaker.open(rate).await {
        Ok(o) => o,
        Err(e) => {
            log::warn!("audio: play at {rate} Hz: {e}");
            shared.audio_done.signal(false);
            return None;
        }
    };
    log::info!("audio: playing at {rate} Hz");
    loop {
        match select(shared.pcm_out.receive(), cmds.receive()).await {
            Either::First(block) => {
                if out.write(&block.data[..block.len as usize]).await.is_err() {
                    shared.audio_done.signal(false);
                    return None;
                }
            }
            Either::Second(cmd @ (Side::End | Side::Drain)) => {
                // what is still queued belongs to this playback
                while let Ok(block) = shared.pcm_out.try_receive() {
                    let _ = out.write(&block.data[..block.len as usize]).await;
                }
                let ok = out.drain().await.is_ok();
                shared.audio_done.signal(ok);
                if cmd == Side::End || !ok {
                    return None;
                }
            }
            Either::Second(Side::Stop) => {
                while shared.pcm_out.try_receive().is_ok() {}
                return None;
            }
            Either::Second(start) => return Some(start),
        }
    }
}

/// One direction's side of [`streams`]: takes its commands, runs a stream while asked to.
/// `on`: a stream runs or is about to (set by the control as it sends a start, cleared here
/// when the stream has ended and nothing more is queued); `changed` tells the control.
async fn side<F: AsyncFnMut(u32) -> Option<Side>>(
    cmds: &SideCmds,
    on: &Cell<bool>,
    changed: &Signal<NoopRawMutex, ()>,
    mut run: F,
) -> ! {
    let mut next: Option<Side> = None;
    loop {
        if next.is_none() && cmds.is_empty() && on.replace(false) {
            changed.signal(());
        }
        let cmd = match next.take() {
            Some(c) => c,
            None => cmds.receive().await,
        };
        if let Side::Start(rate) = cmd {
            on.set(true);
            next = run(rate).await;
        }
    }
}

/// Recording and playback, side by side, from `first` (a `RecStart` or a `PlayStart`) until
/// neither runs. Returns the command that is not for the two streams (a tone, a sonic
/// session) if one ended them.
async fn streams<A: AudioIn, O: AudioOut>(
    shared: &Shared,
    full_duplex: bool,
    mic: &mut A,
    speaker: Option<&mut O>,
    first: AudioCmd,
    wire: &mut Option<alloc::boxed::Box<callaudio::wire::WirePath>>,
    mut echo: Option<&mut Option<alloc::boxed::Box<Echo>>>,
) -> Option<AudioCmd> {
    let (mic_cmds, spk_cmds) = (SideCmds::new(), SideCmds::new());
    let (mic_on, spk_on) = (Cell::new(false), Cell::new(false));
    let changed = Signal::<NoopRawMutex, ()>::new();
    let recording = side(&mic_cmds, &mic_on, &changed, async |rate| {
        let next = record(shared, mic, rate, &mic_cmds, wire, echo.as_deref_mut()).await;
        if let Some(Some(echo)) = echo.as_deref() {
            log::info!(
                "echo: {} blocks shut so far (comfort noise at RMS {}); the gate follows the canceller's estimate: {}; its learnt residue of the speaker {} dB",
                echo.gate().shut_blocks(),
                echo.gate().room() as i32,
                echo.gate().follows_canceller(),
                echo.gate().coupling_db() as i32
            );
            if let Some(c) = echo.canceller() {
                let (blocks, avg, max) = echo.cost();
                log::info!(
                    "echo: canceller ERLE {:.1} dB, leak {:.1} dB, {}adapted, {} resets; {} blocks, {} us per block (most {} us)",
                    c.erle_db,
                    c.leak_db,
                    if c.adapted { "" } else { "not " },
                    c.resets,
                    blocks,
                    avg,
                    max
                );
            }
        }
        next
    });
    let mut speaker = speaker;
    let playing = side(&spk_cmds, &spk_on, &changed, async |rate| {
        match speaker.as_mut() {
            Some(speaker) => play(shared, *speaker, rate, &spk_cmds).await,
            None => {
                shared.audio_done.signal(false);
                None
            }
        }
    });
    let control = async {
        // until the side has let go of its stream
        let closed = async |on: &Cell<bool>| {
            while on.get() {
                changed.wait().await;
            }
        };
        let mut cmd = Some(first);
        loop {
            match cmd.take() {
                Some(AudioCmd::RecStart { rate }) => {
                    if !full_duplex && spk_on.get() {
                        spk_cmds.send(Side::Stop).await;
                        closed(&spk_on).await;
                    }
                    mic_on.set(true);
                    mic_cmds.send(Side::Start(rate)).await;
                }
                Some(AudioCmd::PlayStart { rate }) => {
                    if !full_duplex && mic_on.get() {
                        mic_cmds.send(Side::Stop).await;
                        closed(&mic_on).await;
                    }
                    spk_on.set(true);
                    spk_cmds.send(Side::Start(rate)).await;
                }
                Some(AudioCmd::RecStop) if mic_on.get() => mic_cmds.send(Side::Stop).await,
                Some(AudioCmd::PlayStop) if spk_on.get() => spk_cmds.send(Side::Stop).await,
                Some(AudioCmd::PlayEnd) if spk_on.get() => spk_cmds.send(Side::End).await,
                Some(AudioCmd::PlayDrain) if spk_on.get() => spk_cmds.send(Side::Drain).await,
                // nothing is playing (the playback ended or failed before this arrived):
                // whoever waits for "played out" must not wait for nothing
                Some(AudioCmd::PlayEnd | AudioCmd::PlayDrain) => shared.audio_done.signal(false),
                Some(AudioCmd::RecStop | AudioCmd::PlayStop) | None => {}
                // everything stops; a command for the devices alone runs after that
                Some(other) => {
                    if mic_on.get() {
                        mic_cmds.send(Side::Stop).await;
                    }
                    if spk_on.get() {
                        spk_cmds.send(Side::Stop).await;
                    }
                    closed(&mic_on).await;
                    closed(&spk_on).await;
                    return match other {
                        AudioCmd::Stop => None,
                        other => Some(other),
                    };
                }
            }
            let state = match (mic_on.get(), spk_on.get()) {
                (false, false) => return None,
                (true, false) => AudioState::Recording,
                (false, true) => AudioState::Playing,
                (true, true) => AudioState::Both,
            };
            shared
                .audio_state
                .store(state as u8, core::sync::atomic::Ordering::Release);
            if let Either::First(c) = select(shared.audio_cmd.receive(), changed.wait()).await {
                cmd = Some(c);
            }
        }
    };
    // A command's effect lands within one poll of the task, as when the task was one loop
    // (whoever sends `Stop` may look for an idle task right after): the control hands it to
    // a side, the side acts, the control sees the outcome. Three rounds cover the longest
    // chain (a start on a half-duplex board: stop the other side, see it closed, start).
    let (mut control, mut recording, mut playing) = (
        core::pin::pin!(control),
        core::pin::pin!(recording),
        core::pin::pin!(playing),
    );
    core::future::poll_fn(|cx| {
        for _ in 0..3 {
            if let core::task::Poll::Ready(next) = control.as_mut().poll(cx) {
                return core::task::Poll::Ready(next);
            }
            let core::task::Poll::Pending = recording.as_mut().poll(cx);
            let core::task::Poll::Pending = playing.as_mut().poll(cx);
        }
        core::task::Poll::Pending
    })
    .await
}

async fn play_tone<O: AudioOut>(
    shared: &Shared,
    speaker: &mut O,
    hz: u32,
    ms: u32,
) -> Result<(), AudioError> {
    const RATE: f32 = SONIC_RATE as f32;
    speaker.set_volume(shared.volume.load(core::sync::atomic::Ordering::Relaxed));
    let mut out = speaker.open(SONIC_RATE).await?;
    let total = (ms.min(10_000) * SONIC_RATE / 1000) as usize;
    let step = 2.0 * core::f32::consts::PI * (hz.clamp(50, 7000) as f32) / RATE;
    let mut buf = [0i16; 160];
    let mut i = 0usize;
    while i < total {
        let n = buf.len().min(total - i);
        for (k, s) in buf[..n].iter_mut().enumerate() {
            let at = i + k;
            // 5 ms edges: no clicks
            let edge = (at.min(total - 1 - at) as f32 / (0.005 * RATE)).min(1.0);
            *s = (libm::sinf(step * at as f32) * edge * 0.4 * 32767.0) as i16;
        }
        out.write(&buf[..n]).await?;
        i += n;
    }
    out.drain().await
}

/// Run the audio task forever. `speaker`: `None` on boards without one.
pub async fn audio_task<A: AudioIn, O: AudioOut>(
    shared: &Shared,
    caps: &BoardCaps,
    mut mic: A,
    mut speaker: Option<O>,
    base_url: &str,
) -> ! {
    let mut next: Option<AudioCmd> = None;
    let mut wake: Option<alloc::boxed::Box<WakeState>> = None;
    // (a call's uplink path; it lives on from one turn of a call to the next, and its
    // level control from call to call)
    let mut wire: Option<alloc::boxed::Box<callaudio::wire::WirePath>> = None;
    // (the echo control of a board whose calls run full duplex: what it learns about the
    // room carries over from call to call)
    let mut echo: Option<alloc::boxed::Box<Echo>> = None;
    loop {
        let cmd = match next.take() {
            Some(c) => c,
            None => idle(shared, &mut mic, &mut wake).await,
        };
        let state = |s: AudioState| {
            shared
                .audio_state
                .store(s as u8, core::sync::atomic::Ordering::Release)
        };
        match cmd {
            // (the tail of somebody's lease: nothing runs)
            AudioCmd::Stop | AudioCmd::RecStop | AudioCmd::PlayStop => {}
            // nothing is playing (the playback ended or failed before this arrived): whoever
            // waits for "played out" must not wait for nothing
            AudioCmd::PlayEnd | AudioCmd::PlayDrain => shared.audio_done.signal(false),
            cmd @ (AudioCmd::RecStart { .. } | AudioCmd::PlayStart { .. }) => {
                state(match cmd {
                    AudioCmd::RecStart { .. } => AudioState::Recording,
                    _ => AudioState::Playing,
                });
                next = streams(
                    shared,
                    caps.audio.full_duplex,
                    &mut mic,
                    speaker.as_mut(),
                    cmd,
                    &mut wire,
                    caps.duplex_calls().then_some(&mut echo),
                )
                .await;
                state(AudioState::Idle);
            }
            AudioCmd::Tone { hz, ms } => {
                state(AudioState::Playing);
                let ok = match speaker.as_mut() {
                    Some(speaker) => play_tone(shared, speaker, hz, ms).await.is_ok(),
                    None => false,
                };
                state(AudioState::Idle);
                shared.audio_done.signal(ok);
            }
            AudioCmd::SonicStart { id, secret, ssid } => {
                state(AudioState::Sonic);
                let (cmd, received) = listen(shared, &mut mic, base_url, id, secret, &ssid).await;
                next = cmd;
                if received {
                    if let Some(speaker) = speaker.as_mut() {
                        if let Err(e) = play_chime(shared, speaker).await {
                            log::warn!("audio: chime: {e}");
                        }
                    }
                }
                state(AudioState::Idle);
            }
        }
    }
}
