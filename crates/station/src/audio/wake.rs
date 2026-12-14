//! The wake word: what the audio task does when nobody wants the microphone or the speaker.

use audiokit::vad::{Vad, VadConfig};
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_time::{Duration, Instant};

use super::CHUNK;
use crate::platform::{AudioIn, MicStream};
use crate::wake::{WakeEvent, WakeState};
use crate::{AudioCmd, AudioState, Shared, UiMsg, SONIC_RATE};

/// Activity in a row that counts as speech behind the wake phrase: 60 ms.
const ONSET_SAMPLES: usize = 960;
/// What the voice detector is shown of the audio before the detection: 160 ms.
const VAD_PRIME: usize = 2560;
/// The pre-roll ends by itself when nobody has read any of it after this long.
const PRE_ROLL_LIMIT: Duration = Duration::from_secs(30);


fn wake_shown(shared: &Shared, on: bool) {
    // (lossy on purpose: the indicator must never hold up the microphone)
    shared.try_send_ui(UiMsg::Model(uimodel::Model::WakeListening(on)));
}

/// Wait for the next command; listen for the wake word meanwhile if that is wanted.
pub(super) async fn idle<A: AudioIn>(
    shared: &Shared,
    mic: &mut A,
    wake: &mut Option<alloc::boxed::Box<WakeState>>,
) -> AudioCmd {
    loop {
        let mode = shared.wake_mode.load(core::sync::atomic::Ordering::Acquire);
        if mode == 0 {
            match select(shared.audio_cmd.receive(), shared.wake_poke.wait()).await {
                Either::First(cmd) => return cmd,
                Either::Second(()) => continue,
            }
        }
        // the detector is built by the side that asks for it (it is 12 kB, and building it
        // takes that much stack for a moment: this task's is small) and handed over
        if wake.is_none() {
            *wake = shared.wake_state.try_take();
        }
        let Some(st) = wake.as_mut() else {
            match select3(
                shared.audio_cmd.receive(),
                shared.wake_poke.wait(),
                shared.wake_state.wait(),
            )
            .await
            {
                Either3::First(cmd) => return cmd,
                Either3::Second(()) => {}
                Either3::Third(st) => *wake = Some(st),
            }
            continue;
        };
        if let Some(cmd) = wake_listen(shared, mic, st, mode).await {
            return cmd;
        }
    }
}

/// Listen until the phrase is heard, a command wants the devices, or the mode changes.
/// Returns the command, if one ended it.
async fn wake_listen<A: AudioIn>(
    shared: &Shared,
    mic: &mut A,
    st: &mut WakeState,
    mode: u8,
) -> Option<AudioCmd> {
    let state = |s: AudioState| {
        shared
            .audio_state
            .store(s as u8, core::sync::atomic::Ordering::Release)
    };
    let mut stream = match mic.open(SONIC_RATE).await {
        Ok(s) => s,
        Err(e) => {
            log::debug!("wake: microphone: {e}");
            // busy or broken: look again in a second, or when something changes
            let again = embassy_time::Timer::after(Duration::from_secs(1));
            return match select3(shared.audio_cmd.receive(), again, shared.wake_poke.wait()).await {
                Either3::First(cmd) => Some(cmd),
                _ => None,
            };
        }
    };
    st.restart(mode);
    state(AudioState::Wake);
    wake_shown(shared, true);
    log::info!("wake: listening ({:?})", crate::wake::sensitivity(mode));
    let mut buf = [0i16; CHUNK];
    let (mut busy, mut busy_max, mut samples) =
        (Duration::from_ticks(0), Duration::from_ticks(0), 0u32);
    let mut window = Instant::now();
    let ended = loop {
        match select3(
            stream.read(&mut buf),
            shared.audio_cmd.receive(),
            shared.wake_poke.wait(),
        )
        .await
        {
            Either3::First(Ok(n)) => {
                st.hear(&buf[..n]);
                let t0 = Instant::now();
                let hit = st.det.push(&buf[..n]);
                let dt = t0.elapsed();
                busy += dt;
                busy_max = busy_max.max(dt);
                samples += n as u32;
                if let Some(hit) = hit {
                    break Ok(Some(hit));
                }
                if window.elapsed() >= Duration::from_secs(10) {
                    let wall = window.elapsed().as_micros().max(1);
                    log::info!(
                        "wake: load {}.{}% of one core ({} samples, worst chunk {} us)",
                        busy.as_micros() * 100 / wall,
                        busy.as_micros() * 1000 / wall % 10,
                        samples,
                        busy_max.as_micros()
                    );
                    (busy, busy_max, samples) =
                        (Duration::from_ticks(0), Duration::from_ticks(0), 0);
                    window = Instant::now();
                }
            }
            Either3::First(Err(e)) => {
                log::warn!("wake: microphone: {e}");
                break Ok(None);
            }
            // (the tail of somebody's lease: nothing to stop here)
            Either3::Second(AudioCmd::Stop | AudioCmd::RecStop | AudioCmd::PlayStop) => {}
            Either3::Second(AudioCmd::PlayEnd | AudioCmd::PlayDrain) => {
                shared.audio_done.signal(false)
            }
            Either3::Second(cmd) => break Err(cmd),
            Either3::Third(()) => {
                let now = shared.wake_mode.load(core::sync::atomic::Ordering::Acquire);
                if now != mode {
                    break Ok(None);
                }
            }
        }
    };
    wake_shown(shared, false);
    let ended = match ended {
        Ok(Some(hit)) => Ok(Some((hit, stream))),
        Ok(None) => {
            drop(stream);
            Ok(None)
        }
        Err(cmd) => {
            drop(stream);
            Err(cmd)
        }
    };
    match ended {
        Err(cmd) => {
            state(AudioState::Idle);
            Some(cmd)
        }
        Ok(None) => {
            state(AudioState::Idle);
            None
        }
        Ok(Some((hit, stream))) => {
            log::info!(
                "wake: heard the phrase (score {} of 255, threshold {})",
                hit.score,
                hit.threshold
            );
            // The microphone stays on: the user may talk on without a pause. No chime — it
            // would cut the recording (the acknowledgement is on the screen and in the hand).
            state(AudioState::PreRoll);
            let next = pre_roll(shared, stream, st, hit.score).await;
            state(AudioState::Idle);
            next
        }
    }
}

/// After the phrase: record what the user says next into a [`PreRoll`] until the cloud side
/// ends it (`Stop`), reads it dry as the first microphone stream of a call, or needs the
/// devices for something else. Returns the command that ended it, if it was not `Stop`.
async fn pre_roll<S: MicStream>(
    shared: &Shared,
    mut stream: S,
    st: &WakeState,
    score: u8,
) -> Option<AudioCmd> {
    use callaudio::preroll::{PreRoll, LEAD_IN_MS, RATE};
    let began = Instant::now();
    let clip = st.clip();
    let speech = alloc::sync::Arc::new(PreRoll::new());
    // (the network core reads it: its counts and positions must be in internal RAM)
    crate::crosscore::check_counts(
        "the recording behind the wake word",
        alloc::sync::Arc::as_ptr(&speech) as usize,
    );
    // the end of what the detector heard: the phrase ended up to 0.3 s before it fired
    let lead = (RATE * LEAD_IN_MS / 1000) as usize;
    speech.push(&clip[clip.len().saturating_sub(lead)..], false, None);
    // The voice detector gets a taste of the room from the last moments before (not more:
    // everything done here keeps the microphone waiting, and what it would lose is the
    // beginning of the user's sentence).
    // Relative to the room's noise, with no absolute floor to speak of: whoever said the
    // phrase from across the room goes on from there. (With the barge-in preset — 12 dB over
    // the noise and at least -44 dBFS — speech at -48 dBFS in a quiet room was found three
    // seconds late and at -52 dBFS never: "nothing was said".)
    let mut vad = Vad::new(
        RATE,
        VadConfig {
            min_speech_ms: 80,
            hangover_ms: 240,
            min_level: VadConfig::FAR_MIN_LEVEL,
            ..VadConfig::default()
        },
    );
    for chunk in clip[clip.len().saturating_sub(VAD_PRIME)..].chunks(CHUNK) {
        vad.process(chunk);
    }
    let event = WakeEvent {
        score,
        clip,
        speech: speech.clone(),
    };
    if shared.wake_events.try_send(event).is_err() {
        log::warn!("wake: the previous detection is still waiting");
        return None;
    }
    let mut buf = [0i16; CHUNK];
    // samples in a row the detector called active (speech is declared after 60 ms of them)
    let mut run = 0usize;
    log::info!(
        "wake: recording what is said next ({} ms after the detection)",
        began.elapsed().as_millis()
    );
    let next = loop {
        match select(stream.read(&mut buf), shared.audio_cmd.receive()).await {
            Either::First(Ok(n)) => {
                vad.process(&buf[..n]);
                let active = vad.frame_active();
                let before = run;
                run = if active { run + n } else { 0 };
                let onset = (before < ONSET_SAMPLES && run >= ONSET_SAMPLES).then_some(run);
                speech.push(&buf[..n], run >= ONSET_SAMPLES, onset);
                shared.preroll_fed.signal(());
                // nobody came for it (a fault on the other side): do not hold the microphone
                if began.elapsed() >= PRE_ROLL_LIMIT && speech.available() == speech.written() {
                    log::warn!("wake: nobody took what was said after the phrase");
                    break None;
                }
            }
            Either::First(Err(e)) => {
                log::warn!("wake: microphone: {e}");
                break None;
            }
            // (the call's stream that read this recording has ended)
            Either::Second(AudioCmd::Stop | AudioCmd::RecStop) => break None,
            Either::Second(AudioCmd::PlayEnd | AudioCmd::PlayDrain) => {
                shared.audio_done.signal(false)
            }
            Either::Second(AudioCmd::PlayStop) => {}
            Either::Second(cmd) => break Some(cmd),
        }
    };
    speech.close();
    shared.preroll_fed.signal(());
    next
}
