//! The acoustic password receiver: one sonic session on the microphone, and the chime that
//! confirms a password (see the task's documentation in `super`).

use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant};
use ::sonic::{DeviceSession, RxPhase};
use uimodel::SonicPhase;

#[cfg(feature = "bringup")]
use super::tap;
use super::CHUNK;
use crate::platform::{AudioError, AudioIn, AudioOut, MicStream, SpeakerStream};
use crate::{AudioCmd, Shared, SonicEvent, SONIC_RATE};

/// Level-meter period in chunks (3 × 20 ms ≈ 16 Hz).
const LEVEL_EVERY: u32 = 3;
/// "Receive error" stays on screen this long unless a new frame starts.
const FAIL_HOLD: Duration = Duration::from_millis(3000);
/// Period of the load report in the log.
const REPORT_EVERY: Duration = Duration::from_secs(5);

/// Map the receiver's input level (dB re full scale) to the UI's 0..=100 meter.
fn meter(level_dbfs: f32) -> u8 {
    ((level_dbfs + 60.0) * (100.0 / 60.0)).clamp(0.0, 100.0) as u8
}

/// The "password received" chime: two rising tones, 16 kHz.
fn chime() -> alloc::vec::Vec<i16> {
    const RATE: f32 = SONIC_RATE as f32;
    let mut pcm = alloc::vec::Vec::with_capacity(4480);
    for (hz, ms) in [(880.0f32, 90u32), (0.0, 30), (1318.5, 160)] {
        let n = (ms * SONIC_RATE / 1000) as usize;
        for i in 0..n {
            // 8 ms raised-cosine edges: no clicks
            let edge = (i.min(n - 1 - i) as f32 / (0.008 * RATE)).min(1.0);
            let env = 0.5 - 0.5 * libm::cosf(core::f32::consts::PI * edge);
            let s = libm::sinf(2.0 * core::f32::consts::PI * hz * i as f32 / RATE);
            pcm.push((s * env * 0.4 * 32767.0) as i16);
        }
    }
    pcm
}

pub(super) async fn play_chime<O: AudioOut>(shared: &Shared, speaker: &mut O) -> Result<(), AudioError> {
    speaker.set_volume(shared.volume.load(core::sync::atomic::Ordering::Relaxed));
    let mut out = speaker.open(SONIC_RATE).await?;
    out.write(&chime()).await?;
    out.drain().await
}

/// One sonic session. Returns the command that interrupted it (if it was not `Stop`) and
/// whether a password was received.
pub(super) async fn listen<A: AudioIn>(
    shared: &Shared,
    mic: &mut A,
    base_url: &str,
    id: u32,
    secret: [u8; 32],
    ssid: &str,
) -> (Option<AudioCmd>, bool) {
    let mut session = match DeviceSession::from_secret_bytes(secret, ssid.as_bytes()) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("sonic: cannot start a session: {e:?}");
            let error = AudioError::Driver;
            shared
                .sonic_events
                .send(SonicEvent::Failed { id, error })
                .await;
            return (None, false);
        }
    };
    let mut stream = match mic.open_loud(SONIC_RATE).await {
        Ok(s) => s,
        Err(error) => {
            log::warn!("sonic: microphone: {error}");
            shared
                .sonic_events
                .send(SonicEvent::Failed { id, error })
                .await;
            return (None, false);
        }
    };
    let url = session.url(base_url);
    // (bring-up builds: the QR code's contents, for a transmitter that cannot see the screen)
    #[cfg(feature = "bringup")]
    log::info!("sonic: session {id} url {url}");
    log::info!(
        "sonic: session {id} listening for {ssid:?}, url {} chars",
        url.len()
    );
    shared
        .sonic_events
        .send(SonicEvent::Ready { id, url })
        .await;

    let mut buf = [0i16; CHUNK];
    let mut shown = SonicPhase::Waiting;
    let mut fail_until: Option<Instant> = None;
    let (mut failed_frames, mut failed_auth) = (0u32, 0u32);
    let mut chunks = 0u32;
    // load accounting: time spent inside `push` against wall time
    let mut busy = Duration::from_ticks(0);
    let mut busy_max = Duration::from_ticks(0);
    let mut window = Instant::now();
    let mut samples = 0u32;
    #[cfg(feature = "bringup")]
    let mut diag_samples = 0u32;
    loop {
        // a microphone that is always ready (an overloaded core) must not hide a Stop
        if let Ok(cmd) = shared.audio_cmd.try_receive() {
            log::info!("sonic: session {id} stopped");
            return match cmd {
                AudioCmd::Stop => (None, false),
                other => (Some(other), false),
            };
        }
        let n = match select(stream.read(&mut buf), shared.audio_cmd.receive()).await {
            Either::First(Ok(n)) => n,
            Either::First(Err(error)) => {
                // (an overrun is the receiver falling behind the microphone: say how busy it was)
                log::warn!(
                    "sonic: microphone failed: {error} after {chunks} chunks; receiver busy {} of {} ms, worst chunk {} us",
                    busy.as_millis(),
                    window.elapsed().as_millis(),
                    busy_max.as_micros()
                );
                drop(stream);
                shared
                    .sonic_events
                    .send(SonicEvent::Failed { id, error })
                    .await;
                return (None, false);
            }
            Either::Second(cmd) => {
                log::info!("sonic: session {id} stopped");
                return match cmd {
                    AudioCmd::Stop => (None, false),
                    other => (Some(other), false),
                };
            }
        };
        #[cfg(feature = "bringup")]
        tap::feed(&buf[..n]);
        let t0 = Instant::now();
        let got = session.push(&buf[..n]);
        let dt = t0.elapsed();
        busy += dt;
        busy_max = busy_max.max(dt);
        samples += n as u32;
        #[cfg(feature = "bringup")]
        if tap::armed() || got.is_some() {
            diag_samples += n as u32;
            if diag_samples >= SONIC_RATE || got.is_some() {
                diag_samples = 0;
                let st = session.status();
                log::info!(
                    "sonic: diag tap {} phase {:?} {}% level {} dBFS clip {} snr {} q {} det {} sync {} ok {} failed {} auth-failed {} frame {:?}",
                    tap::len(),
                    st.phase,
                    (st.progress * 100.0) as u32,
                    st.level_dbfs as i32,
                    st.clipping,
                    st.snr_db as i32,
                    st.quality,
                    st.detections,
                    st.syncs,
                    st.frames_ok,
                    st.frames_failed,
                    session.auth_failures(),
                    session.receiver().last_frame_info(),
                );
            }
        }
        if let Some(password) = got {
            let sound = match session.receiver().last_frame_info().map(|i| i.modem) {
                Some(sonic::Modem::Classic) => "classic",
                _ => "chime",
            };
            // release the microphone and wipe the session key before anything else happens
            drop(stream);
            drop(session);
            log::info!(
                "sonic: password received ({} bytes), the {sound} sound",
                password.len()
            );
            shared.mic_level.signal((0, 0));
            shared
                .sonic_events
                .send(SonicEvent::Password { id, password })
                .await;
            return (None, true);
        }
        let st = session.status();
        chunks += 1;
        if chunks.is_multiple_of(LEVEL_EVERY) {
            shared.mic_level.signal((meter(st.level_dbfs), 0));
        }
        // phase for the screen
        let now = Instant::now();
        let failures = (st.frames_failed, session.auth_failures());
        let mut phase = match st.phase {
            RxPhase::Searching => SonicPhase::Waiting,
            RxPhase::Header => SonicPhase::Hearing,
            RxPhase::Receiving => {
                // 5 % steps: enough for a progress bar, few enough for a bounded channel
                SonicPhase::Receiving(((st.progress * 20.0) as u8).min(20) * 5)
            }
        };
        if failures != (failed_frames, failed_auth) {
            log::info!(
                "sonic: frame not accepted (undecodable {}, not authentic {}), snr {} dB, quality {}",
                st.frames_failed,
                session.auth_failures(),
                st.snr_db as i32,
                st.quality
            );
            (failed_frames, failed_auth) = failures;
            fail_until = Some(now + FAIL_HOLD);
        }
        if phase == SonicPhase::Waiting {
            match fail_until {
                Some(t) if now < t => phase = SonicPhase::Failed,
                _ => fail_until = None,
            }
        } else {
            fail_until = None;
        }
        if phase != shown {
            let ev = SonicEvent::Phase { id, phase };
            match phase {
                // progress is lossy: never wait for the app task while samples arrive
                SonicPhase::Receiving(_) => {
                    if shared.sonic_events.try_send(ev).is_ok() {
                        shown = phase;
                    }
                }
                _ => {
                    log::info!("sonic: {phase:?}");
                    shared.sonic_events.send(ev).await;
                    shown = phase;
                }
            }
        }
        if window.elapsed() >= REPORT_EVERY {
            let wall = window.elapsed().as_micros().max(1);
            log::info!(
                "sonic: load {}.{}% of one core ({} samples, worst chunk {} us), level {} dBFS",
                busy.as_micros() * 100 / wall,
                busy.as_micros() * 1000 / wall % 10,
                samples,
                busy_max.as_micros(),
                st.level_dbfs as i32
            );
            busy = Duration::from_ticks(0);
            busy_max = Duration::from_ticks(0);
            samples = 0;
            window = Instant::now();
        }
    }
}
