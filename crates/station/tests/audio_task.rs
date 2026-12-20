//! The audio task on the simulated board: recording with a busy reader, the two streams of
//! half- and full-duplex boards, the echo control, stopping.

use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Timer};

use station::platform::BoardCaps;
use stationsim::{run, AudioEvent, SimSpeaker, TimeMode, World};
use station::{audio_task, AudioCmd, AudioState, PcmBlock, Shared};

/// Record a ramp; the reader takes blocks for 100 ms, is away for `away_ms`, and then
/// takes two seconds more. Returns what it got.
fn record_with_a_pause(away_ms: u64) -> Vec<i16> {
    let shared: &'static Shared = Box::leak(Box::new(Shared::new()));
    let world = World::new(stationsim::boards::CORE2_V13);
    world.mic.borrow_mut().noise = 0;
    let ramp: Vec<i16> = (0..48_000).map(|i| (i % 30_000) as i16).collect();
    world.mic_play(&ramp);
    let mic = world.mic_dev();
    run(TimeMode::Virtual, async {
        let task = audio_task(shared, &stationsim::boards::CORE2_V13, mic, None::<SimSpeaker>, "");
        let reader = async {
            shared
                .audio_cmd
                .send(AudioCmd::RecStart { rate: 16_000 })
                .await;
            let mut got = Vec::new();
            let take = async |ms: u64, got: &mut Vec<i16>| {
                let until = embassy_time::Instant::now() + Duration::from_millis(ms);
                while let Either::First(block) =
                    select(shared.pcm_in.receive(), Timer::at(until)).await
                {
                    got.extend_from_slice(&block.data[..block.len as usize]);
                }
            };
            take(100, &mut got).await;
            Timer::after(Duration::from_millis(away_ms)).await;
            take(2000, &mut got).await;
            got
        };
        match select(task, reader).await {
            Either::Second(got) => got,
        }
    })
}

fn gaps(got: &[i16]) -> usize {
    got.windows(2)
        .filter(|w| (w[0] as i32 + 1) % 30_000 != w[1] as i32)
        .count()
}

#[test]
fn a_reader_that_is_busy_for_a_moment_loses_no_sample() {
    // (a TLS handshake on the reader's core: up to 150 ms in one piece on the board)
    let got = record_with_a_pause(200);
    assert!(got.len() > 30_000, "{} samples", got.len());
    assert_eq!(gaps(&got), 0, "the recording has gaps");
}

#[test]
fn a_reader_that_stays_away_loses_blocks_and_the_recording_goes_on() {
    let got = record_with_a_pause(1500);
    assert!(got.len() > 30_000, "{} samples", got.len());
    assert!(
        gaps(&got) >= 1,
        "nothing was lost in 1.5 s without a reader"
    );
}

/// A board's audio task, driven by `script` the way the conversations drive it.
fn with_task<T>(
    caps: BoardCaps,
    script: impl AsyncFnOnce(&'static Shared, &World) -> T,
) -> (T, World) {
    let shared: &'static Shared = Box::leak(Box::new(Shared::new()));
    let world = World::new(caps);
    let (mic, speaker) = (world.mic_dev(), world.speaker_dev());
    let caps: &'static BoardCaps = Box::leak(Box::new(caps));
    let out = run(TimeMode::Virtual, async {
        let task = audio_task(shared, caps, mic, speaker, "");
        match select(task, script(shared, &world)).await {
            Either::Second(out) => out,
        }
    });
    (out, world)
}

fn state(shared: &Shared) -> u8 {
    shared
        .audio_state
        .load(core::sync::atomic::Ordering::Acquire)
}

/// Samples from `pcm_in` for `ms`.
async fn take(shared: &Shared, ms: u64) -> Vec<i16> {
    let until = embassy_time::Instant::now() + Duration::from_millis(ms);
    let mut got = Vec::new();
    while let Either::First(block) = select(shared.pcm_in.receive(), Timer::at(until)).await {
        got.extend_from_slice(&block.data[..block.len as usize]);
    }
    got
}

/// What is left of the mock's echo (a tone of RMS 2800 at the microphone) in a recording
/// at 16 kHz: (RMS of all of it, RMS of its loudest 20 ms).
fn residue(pcm: &[i16]) -> (u16, u16) {
    let worst = pcm.chunks(320).map(audiokit::level::rms).max().unwrap_or(0);
    (audiokit::level::rms(pcm), worst)
}

/// The echo control left nothing a voice detector could take for the user: at least 30 dB
/// below the echo, and no 20 ms louder than 25 dB below it (the gate gives silence until
/// the canceller has adapted; the canceller's steady residue is near 37 dB below the echo).
fn assert_echo_gone(pcm: &[i16]) {
    let (all, worst) = residue(pcm);
    assert!(
        all < 2800 / 31 && worst < 2800 / 17,
        "the bot's echo in the recording: RMS {all}, {worst} in 20 ms"
    );
}

/// Queue `ms` of a tone for the speaker (at 24 kHz).
async fn feed(shared: &Shared, ms: u32) {
    let mut i = 0u32;
    for _ in 0..ms * 24 / PcmBlock::CAP as u32 {
        let mut block = PcmBlock {
            len: PcmBlock::CAP as u8,
            data: [0; PcmBlock::CAP],
        };
        for s in block.data.iter_mut() {
            *s =
                ((i as f32 * core::f32::consts::TAU * 1000.0 / 24_000.0).sin() * 8000.0) as i16;
            i += 1;
        }
        shared.pcm_out.send(block).await;
    }
}

/// The turns of a call on the Core2, as the conversations take them: the microphone, then
/// the speaker for the bot's answer (drained, then let go), then the microphone again.
/// One device at a time, in that order, never refused, and the task idle in between.
#[test]
fn half_duplex_turns_one_stream_at_a_time() {
    let (states, world) = with_task(stationsim::boards::CORE2_V13, async |shared, _| {
        let mut states = Vec::new();
        shared
            .audio_cmd
            .send(AudioCmd::RecStart { rate: 16_000 })
            .await;
        assert!(take(shared, 200).await.len() >= 3000);
        states.push(state(shared));
        // the turn changes: the microphone's lease ends, the speaker's begins
        shared.audio_cmd.send(AudioCmd::RecStop).await;
        Timer::after(Duration::from_millis(10)).await;
        states.push(state(shared));
        shared
            .audio_cmd
            .send(AudioCmd::PlayStart { rate: 24_000 })
            .await;
        feed(shared, 300).await;
        shared.audio_done.reset();
        shared.audio_cmd.send(AudioCmd::PlayDrain).await;
        assert!(shared.audio_done.wait().await, "played out");
        states.push(state(shared));
        shared.audio_cmd.send(AudioCmd::PlayStop).await;
        Timer::after(Duration::from_millis(10)).await;
        states.push(state(shared));
        shared
            .audio_cmd
            .send(AudioCmd::RecStart { rate: 16_000 })
            .await;
        assert!(!take(shared, 100).await.is_empty());
        // a start of the other direction ends this one first (as before: the board
        // could not have both)
        shared
            .audio_cmd
            .send(AudioCmd::PlayStart { rate: 24_000 })
            .await;
        feed(shared, 100).await;
        shared.audio_done.reset();
        shared.audio_cmd.send(AudioCmd::PlayEnd).await;
        assert!(shared.audio_done.wait().await);
        Timer::after(Duration::from_millis(10)).await;
        states.push(state(shared));
        states
    });
    use AudioState::*;
    assert_eq!(
        states,
        [Recording, Idle, Playing, Idle, Idle].map(|s| s as u8),
        "the task's state between the turns"
    );
    use AudioEvent::*;
    assert_eq!(
        *world.audio_log.borrow(),
        [
            MicOpen(16_000),
            MicClose,
            SpeakerOpen(24_000),
            SpeakerClose,
            MicOpen(16_000),
            MicClose,
            SpeakerOpen(24_000),
            SpeakerClose,
        ]
    );
    assert!(!world.speaker.borrow().overlapped_mic);
    let played = &world.speaker.borrow().played;
    assert_eq!(
        played[0].2.len(),
        300 * 24 / PcmBlock::CAP * PcmBlock::CAP,
        "the whole answer"
    );
}

/// A call on the e-paper board: the microphone stays open while the speaker plays, each
/// stream ends by itself, and the recording goes on undisturbed meanwhile.
#[test]
fn full_duplex_runs_both_streams_at_once() {
    let ((during, states), world) =
        with_task(stationsim::boards::EPAPER_1IN54_V2, async |shared, _| {
            let mut states = Vec::new();
            shared
                .audio_cmd
                .send(AudioCmd::RecStart { rate: 16_000 })
                .await;
            let _ = take(shared, 100).await;
            shared
                .audio_cmd
                .send(AudioCmd::PlayStart { rate: 24_000 })
                .await;
            Timer::after(Duration::from_millis(5)).await;
            states.push(state(shared));
            // a second of the bot while the microphone records
            let (_, during) =
                embassy_futures::join::join(feed(shared, 1000), take(shared, 1000)).await;
            // the microphone's lease ends; the bot goes on
            shared.audio_cmd.send(AudioCmd::RecStop).await;
            Timer::after(Duration::from_millis(5)).await;
            states.push(state(shared));
            feed(shared, 200).await;
            shared.audio_done.reset();
            shared.audio_cmd.send(AudioCmd::PlayEnd).await;
            assert!(shared.audio_done.wait().await);
            Timer::after(Duration::from_millis(5)).await;
            states.push(state(shared));
            (during, states)
        });
    use AudioState::*;
    assert_eq!(states, [Both, Playing, Idle].map(|s| s as u8));
    // the recording did not stop for the speaker: a second's worth, give or take a block
    assert!(
        during.len() >= 15_500,
        "{} samples in a second",
        during.len()
    );
    use AudioEvent::*;
    assert_eq!(
        *world.audio_log.borrow(),
        [MicOpen(16_000), SpeakerOpen(24_000), MicClose, SpeakerClose]
    );
    let played = &world.speaker.borrow().played;
    assert_eq!(played.len(), 1, "one playback");
    assert_eq!(
        played[0].2.len(),
        (1000 * 24 / PcmBlock::CAP + 200 * 24 / PcmBlock::CAP) * PcmBlock::CAP
    );
    // the board's echo control: nothing of the bot reached the recording (the gate first,
    // then the canceller)
    assert_echo_gone(&during[1000..15_000]);
}

/// The echo control on a full-duplex board (the mock's microphone hears the speaker): the
/// bot's echo does not reach the recording, a user gets through while the bot goes on, and
/// once the bot is quiet everything passes.
#[test]
fn full_duplex_echo_control_keeps_the_bot_out_and_lets_the_user_in() {
    let ((echo_only, user, after), _) =
        with_task(stationsim::boards::EPAPER_1IN54_V2, async |shared, world| {
            shared
                .audio_cmd
                .send(AudioCmd::RecStart { rate: 16_000 })
                .await;
            shared
                .audio_cmd
                .send(AudioCmd::PlayStart { rate: 24_000 })
                .await;
            // twelve seconds of the bot alone (the gate learns the room: the first call
            // after a start begins with the pessimistic guess)
            let (_, echo_only) =
                embassy_futures::join::join(feed(shared, 12_000), take(shared, 12_000)).await;
            // the user talks over it: a tone 26 dB above the echo
            let voice: Vec<i16> = (0..16_000)
                .map(|i| {
                    ((i as f32 * core::f32::consts::TAU * 300.0 / 16_000.0).sin() * 20_000.0)
                        as i16
                })
                .collect();
            world.mic_play(&voice);
            let (_, user) =
                embassy_futures::join::join(feed(shared, 1000), take(shared, 1000)).await;
            // the bot has finished: the room after it
            shared.audio_done.reset();
            shared.audio_cmd.send(AudioCmd::PlayEnd).await;
            shared.audio_done.wait().await;
            let _ = take(shared, 1000).await;
            world.mic_play(&voice[..4000]);
            let after = take(shared, 500).await;
            (echo_only, user, after)
        });
    assert_echo_gone(&echo_only[1000..]);
    // the user is heard after the gate's wait (120 ms), not later
    let heard = user
        .iter()
        .position(|&s| s.abs() > 10_000)
        .expect("the user was not heard");
    assert!(
        heard < 16_000 * 200 / 1000,
        "heard after {} ms",
        heard * 1000 / 16_000
    );
    assert!(audiokit::level::rms(&user[4000..12_000]) > 10_000);
    // nothing in the way once the bot has stopped
    let first = after
        .iter()
        .position(|&s| s.abs() > 10_000)
        .expect("not heard after the bot");
    assert!(first < 16_000 / 50, "{first} samples late");
}

/// `Stop` ends both streams; a tone after it runs alone.
#[test]
fn stop_ends_both_and_a_tone_comes_after() {
    let (ok, world) = with_task(stationsim::boards::EPAPER_1IN54_V2, async |shared, _| {
        shared
            .audio_cmd
            .send(AudioCmd::RecStart { rate: 16_000 })
            .await;
        shared
            .audio_cmd
            .send(AudioCmd::PlayStart { rate: 24_000 })
            .await;
        feed(shared, 100).await;
        shared.audio_cmd.send(AudioCmd::Stop).await;
        shared.audio_done.reset();
        shared
            .audio_cmd
            .send(AudioCmd::Tone { hz: 440, ms: 50 })
            .await;
        shared.audio_done.wait().await
    });
    assert!(ok);
    use AudioEvent::*;
    let log = world.audio_log.borrow();
    let mut both = log[..4].to_vec();
    both.sort_by_key(|e| format!("{e:?}"));
    assert_eq!(
        both,
        [MicClose, MicOpen(16_000), SpeakerClose, SpeakerOpen(24_000)]
    );
    assert_eq!(log[4..], [SpeakerOpen(16_000), SpeakerClose]);
}

/// Whoever stops the task may claim the devices right after (the shell: `rec … && play
/// …`): the stop is done by the time the task has run once.
#[test]
fn a_stop_is_done_within_one_run_of_the_task() {
    for caps in [stationsim::boards::CORE2_V13, stationsim::boards::EPAPER_1IN54_V2] {
        let (states, _) = with_task(caps, async |shared, _| {
            shared
                .audio_cmd
                .send(AudioCmd::RecStart { rate: 16_000 })
                .await;
            let _ = take(shared, 100).await;
            shared.audio_cmd.try_send(AudioCmd::Stop).ok().unwrap();
            embassy_futures::yield_now().await;
            let after_stop = state(shared);
            shared
                .audio_cmd
                .send(AudioCmd::PlayStart { rate: 24_000 })
                .await;
            feed(shared, 50).await;
            Timer::after(Duration::from_millis(10)).await;
            shared.audio_cmd.try_send(AudioCmd::PlayStop).ok().unwrap();
            embassy_futures::yield_now().await;
            (after_stop, state(shared))
        });
        assert_eq!(states, (AudioState::Idle as u8, AudioState::Idle as u8));
    }
}
