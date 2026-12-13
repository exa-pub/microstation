//! "Hey Grok" through the whole station: Settings toggle → the audio task listens → a clip of
//! the phrase → the microphone stays on and records what is said next → "Calling …" with the
//! call's set-up and the confirmation by the fake's speech-to-text side by side → the buffered
//! speech and the live microphone on the voice socket; or, as a message, one recognition of
//! phrase and utterance and a chat message. And the shell's `call`.
//! Clips come from the wake-word evaluation set (`$WAKEWORD_DATA/evalset`, default
//! `.target/wakeword-data/evalset`, made by `tools/wakeword-train/evaluate.py slice`); without it
//! the tests skip themselves.

mod common;

use std::path::PathBuf;

use common::*;
use fakegrok::speech::SttScript;
use fakegrok::voice::VoiceScript;
use serde_json::json;
use station::platform::BoardCaps;
use stationsim::Ctl;
use uikit::strings::EN as T;
use uimodel::{CallModel, CallPhase, Model, WakeAction};

fn evalset() -> Option<PathBuf> {
    let dir = std::env::var_os("WAKEWORD_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.target/wakeword-data")
        })
        .join("evalset");
    dir.join("positive").is_dir().then_some(dir)
}

/// 16-bit mono PCM of a WAV file (the set is 16 kHz).
fn wav(path: &std::path::Path) -> Vec<i16> {
    let bytes = std::fs::read(path).unwrap();
    let data = bytes
        .windows(4)
        .position(|w| w == b"data")
        .expect("a data chunk");
    bytes[data + 8..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

/// Clips of `kind` on which the detector does (or does not) fire at the relaxed preset, which
/// is what the station listens with when the confirmation is on.
fn clips(kind: &str, fires: bool, want: usize) -> Vec<Vec<i16>> {
    let dir = evalset().unwrap().join(kind);
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for path in names {
        let pcm = wav(&path);
        let mut det = wakeword::Detector::new(wakeword::Config {
            sensitivity: wakeword::Sensitivity::Relaxed,
            ..wakeword::Config::default()
        });
        // as the station hears it: after a moment of room silence, in 20 ms pieces
        let mut heard = vec![0i16; 8000];
        heard.extend_from_slice(&pcm);
        heard.extend(std::iter::repeat_n(0, 8000));
        let hit = heard.chunks(320).any(|c| det.push(c).is_some());
        if hit == fires {
            out.push(pcm);
            if out.len() == want {
                break;
            }
        }
    }
    assert_eq!(out.len(), want, "{kind} clips with fires = {fires}");
    out
}

fn wake_calls(c: &Ctl<'_>) -> Vec<Option<String>> {
    c.models()
        .into_iter()
        .filter_map(|m| match m {
            Model::WakeCall(w) => Some(w.map(|w| w.name)),
            _ => None,
        })
        .collect()
}

/// Settings → "Hey Grok" → on (and, if asked, its action → Message); back home.
async fn switch_on_as(c: &Ctl<'_>, message: bool) {
    open_settings(c).await;
    assert!(c.scroll_to_text(T.set_wake).await, "the Hey Grok row");
    assert!(c.tap_text(T.set_wake).await);
    // the station says what switching it on means, and waits for a yes
    assert!(c.wait_text(T.set_wake_yes, 3000).await, "the question");
    assert!(!c.actions().contains(&uimodel::Action::SetWakeWord(true)));
    shot(c, "wake_question");
    assert!(c.tap_text(T.set_wake_yes).await);
    assert!(
        c.wait_until(3000, || c
            .actions()
            .contains(&uimodel::Action::SetWakeWord(true)))
            .await,
        "{:?}",
        c.actions()
    );
    // the audio task starts listening at once (signed in, online)
    assert!(c.wait_log("wake: listening", 5000).await.is_some());
    if message {
        // "Hey Grok action" → Message
        assert!(c.scroll_to_text(T.set_wake_act).await, "the action row");
        assert!(c.tap_text(T.set_wake_act).await);
        assert!(
            c.wait_until(3000, || c
                .actions()
                .contains(&uimodel::Action::SetWakeAction(WakeAction::Message)))
                .await,
            "{:?}",
            c.actions()
        );
        assert!(c.wait_text(T.set_wake_msg, 3000).await);
        shot(c, "wake_action");
    }
    c.key(station::platform::Key::A, 80).await;
    assert!(c.wait_log("ui: route Home", 3000).await.is_some());
}

/// Settings → "Hey Grok" → on; back home.
async fn switch_on(c: &Ctl<'_>) {
    switch_on_as(c, false).await
}

/// A Core2 whose "Hey Grok" is off and set to call (out of the box it is on, as Message):
/// these tests switch it on as the user does.
fn lab_switched_off() -> Lab {
    let lab = Lab::new(BoardCaps::CORE2_V13);
    stationsim::run(stationsim::TimeMode::Virtual, async {
        let mut kv = lab.world.kv_dev();
        let mut s = station::settings::Settings::load(&mut kv).await;
        s.wake.enabled = false;
        s.wake.message = false;
        s.save_cfg(&mut kv).await.unwrap();
    });
    lab
}

fn stt(lab: &Lab, text: &str, delay_ms: u64, error: Option<&str>) {
    lab.fake.script_stt(SttScript {
        text: text.into(),
        delay_ms,
        error: error.map(String::from),
        ..Default::default()
    });
}

fn proc_wake(text: &str, key: &str) -> u32 {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(": ")?.trim().parse().ok())
        .unwrap_or_else(|| panic!("{key} in {text}"))
}

/// Say the phrase and wait for the card.
async fn say_it(c: &Ctl<'_>, phrase: &[i16]) {
    let before = wake_calls(c).len();
    // (a card that the service withdraws at once was still shown)
    let shown = || wake_calls(c)[before..].iter().any(|w| w.is_some());
    // (said again if it was not heard, as a person would: these tests run in real time, and on
    // a busy machine the simulated microphone's stream can get a gap that breaks the phrase)
    let mut heard = false;
    for _ in 0..3 {
        c.sleep(600).await;
        c.world.mic.borrow_mut().queue.clear();
        c.world.mic_play(phrase);
        if c.wait_until(8000, shown).await {
            heard = true;
            break;
        }
    }
    assert!(heard, "the card");
}

/// The card is on the glass (a tap before that would go to the screen underneath).
async fn card(c: &Ctl<'_>) {
    assert!(c.wait_text("Calling", 5000).await, "the card");
}

fn voice(lab: &Lab, user: &str, reply: &str, reply_ms: u32) {
    lab.fake.script_voice(VoiceScript {
        user_transcript: Some(user.into()),
        reply_transcript: Some(reply.into()),
        reply_ms: Some(reply_ms),
        ..Default::default()
    });
}

fn cards(c: &Ctl<'_>) -> Vec<Option<(WakeAction, u8)>> {
    c.models()
        .into_iter()
        .filter_map(|m| match m {
            Model::WakeCall(w) => Some(w.map(|w| (w.kind, w.seconds))),
            _ => None,
        })
        .collect()
}

fn proceeds(c: &Ctl<'_>) -> usize {
    c.models()
        .iter()
        .filter(|m| matches!(m, Model::WakeProceed))
        .count()
}

fn toasts(c: &Ctl<'_>) -> Vec<String> {
    c.models()
        .into_iter()
        .filter_map(|m| match m {
            Model::Toast(_, text) => Some(text),
            _ => None,
        })
        .collect()
}

fn phase_seen(c: &Ctl<'_>, want: CallPhase) -> bool {
    c.models()
        .iter()
        .any(|m| matches!(m, Model::Call(CallModel { phase, .. }) if *phase == want))
}

/// What the voice socket must have received for a microphone stream that begins at sample
/// `start` of what the microphone delivered: the call's high-pass (the 16 kHz microphone
/// goes to the wire as it is: `grokvoice::call::uplink_rate`).
fn on_the_wire(heard: &[i16], start: usize, samples: usize) -> Vec<i16> {
    high_passed(&heard[start..(start + samples).min(heard.len())])
}

/// Where in `heard` (what the microphone delivered, 16 kHz) the audio on the voice socket
/// (`uplink`, 16 kHz too) begins: the start at which the first 60 ms come out sample for
/// sample.
fn stream_start(heard: &[i16], uplink: &[i16], around: usize, slack: usize) -> Option<usize> {
    let want = &uplink[..960.min(uplink.len())];
    (around.saturating_sub(slack)..around + slack)
        .filter(|s| s + 960 <= heard.len())
        .find(|&s| on_the_wire(heard, s, 960)[..want.len()] == *want)
}

/// The uplink of the first call the emulator recorded.
fn uplink(lab: &Lab) -> Vec<i16> {
    let rec = lab
        .fake
        .recordings()
        .into_iter()
        .find(|r| r.source == "voice_call")
        .expect("the call's audio");
    assert_eq!(rec.sample_rate, 16_000);
    bytes_to_samples(&rec.pcm)
}

async fn hang_up_by_shell(lab: &Lab, c: &Ctl<'_>) {
    let out = lab.ok("call end").await;
    assert!(out.contains("hanging up"), "{out:?}");
    assert!(c.wait_log("chat: call ended", 10_000).await.is_some());
}

/// "Hey Grok" and a sentence right behind it, no pause: the call is set up while the user
/// talks, and the voice socket gets the sentence from its beginning — what was buffered and
/// what the microphone heard afterwards as one unbroken stream, sample for sample. No sound
/// is played while the microphone is open; the hand feels the acknowledgement and "you are
/// live".
#[test]
fn hey_grok_and_a_sentence_without_a_pause_reach_the_call_whole() {
    if evalset().is_none() {
        eprintln!("no wake-word evaluation set: skipped");
        return;
    }
    let phrase = clips("positive", true, 1).remove(0);
    let mut lab = lab_switched_off();
    // (samples are compared below: the uplink's level control would change every one)
    lab.cloud().uplink_level = false;
    let (heard, sentence_at, sentence_len) = lab
        .go(async |c| {
            lab.sign_in(c, false).await;
            lab.machine().await;
            // off out of the box: the microphone stays closed
            c.sleep(1500).await;
            assert!(c.wait_log("wake: listening", 10).await.is_none());
            switch_on(c).await;
            assert!(
                c.wait_until(3000, || c.models().contains(&Model::WakeListening(true)))
                    .await
            );
            stt(&lab, "Hey, Grok. What", 0, None);
            voice(&lab, "What is the weather like today?", "Sunny.", 1200);
            // (the line takes a moment, as a real one does: the user is in mid-sentence when
            // it is up)
            lab.fake
                .add_fault_json(json!({"target": "MintSandVoiceCallSecret", "times": 1,
                    "delay_ms": 1500, "action": "pass"}))
                .expect("a fault rule");
            let streams = c.world.speaker.borrow().played.len();
            c.sleep(800).await;
            // the phrase and 3.2 s of speech right behind it
            let sentence = speech_like(16_000, 3200, 21);
            let mut said = phrase.clone();
            said.extend_from_slice(&sentence);
            c.world.mic.borrow_mut().heard = Some(Vec::new());
            c.world.mic_play(&said);
            assert!(
                c.wait_log("wake: heard the phrase", 15_000).await.is_some(),
                "the detector fires"
            );
            // the card: no countdown, the call is being set up
            assert!(
                c.wait_until(3000, || cards(c).last()
                    == Some(&Some((WakeAction::Call, 0))))
                    .await,
                "{:?}",
                cards(c)
            );
            assert!(c.wait_text(T.wake_calling, 3000).await);
            assert!(c.sees(T.wake_keep), "the user is told to go on");
            shot(c, "calling");
            assert!(c.wait_log("wake: confirmed", 10_000).await.is_some());
            assert!(c.wait_log("wake: the line is up", 10_000).await.is_some());
            assert!(c.wait_log("wake: the call is live", 10_000).await.is_some());
            assert!(c.wait_until(2000, || proceeds(c) == 1).await);
            assert!(c.wait_log("ui: route Call", 3000).await.is_some());
            // the acknowledgement and "you are live": two buzzes, and never a sound
            assert!(
                c.wait_until(1000, || c.world.power.borrow().buzzes == 2)
                    .await
            );
            assert_eq!(c.world.speaker.borrow().played.len(), streams, "no chime");
            assert!(!c.actions().contains(&uimodel::Action::WakeCallGo));
            // the bot answers the sentence; nobody was greeted
            assert!(
                c.wait_until(15_000, || phase_seen(c, CallPhase::Speaking))
                    .await,
                "the bot answers"
            );
            shot(c, "call");
            let call = lab.fake.calls().pop().expect("a call");
            assert!(
                !call
                    .client_events
                    .iter()
                    .any(|e| e["type"] == "response.create"),
                "no greeting was asked for: the caller was speaking"
            );
            assert_eq!(call.turns, 1);
            let heard = c.world.mic.borrow_mut().heard.take().unwrap();
            let proc = lab.ok("cat /proc/wake").await;
            assert_eq!(proc_wake(&proc, "heard"), 1, "{proc}");
            assert_eq!(proc_wake(&proc, "clips_sent"), 1, "{proc}");
            assert_eq!(proc_wake(&proc, "calls"), 1, "{proc}");
            assert!(proc_wake(&proc, "last_buffered_ms") >= 1000, "{proc}");
            hang_up_by_shell(&lab, c).await;
            let at = heard
                .windows(phrase.len().min(4000))
                .position(|w| w == &phrase[..phrase.len().min(4000)])
                .expect("the phrase in what the microphone delivered");
            (heard, at + phrase.len(), sentence.len())
        })
        .unwrap();
    lab.no_violations();

    // The voice socket's audio begins around the sentence's start (its lead-in is the end of
    // the phrase) and is, from there to the sentence's end and 100 ms beyond, exactly what the
    // microphone delivered: nothing lost, nothing twice, also across the seam between what
    // was buffered and what was live.
    let uplink = uplink(&lab);
    let start = stream_start(&heard, &uplink, sentence_at.saturating_sub(16_000), 20_000)
        .expect("the uplink is the microphone's stream from somewhere near the sentence");
    // (it begins with the end of the phrase: nothing between the phrase and the sentence is
    // cut off, whatever the voice detector made of it)
    assert!(
        start <= sentence_at && start + 32_000 >= sentence_at,
        "the stream begins {} samples before the sentence",
        sentence_at as i64 - start as i64
    );
    let n = sentence_at + sentence_len + 1600 - start;
    let want = on_the_wire(&heard, start, n);
    assert!(
        uplink.len() >= want.len(),
        "{} of {}",
        uplink.len(),
        want.len()
    );
    let wrong = (0..want.len()).filter(|&i| uplink[i] != want[i]).count();
    assert_eq!(wrong, 0, "samples that differ (of {})", want.len());
}

/// The phrase and then nothing: no speech is handed over, the line goes live at once, and
/// after the grace period the bot is asked to greet, as in a call started by hand.
#[test]
fn silence_after_the_phrase_and_the_bot_greets() {
    if evalset().is_none() {
        eprintln!("no wake-word evaluation set: skipped");
        return;
    }
    let phrase = clips("positive", true, 1).remove(0);
    let lab = lab_switched_off();
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        switch_on(c).await;
        stt(&lab, "Hey Grok", 0, None);
        voice(&lab, "", "Hello! What can I do for you?", 1500);
        c.sleep(800).await;
        c.world.mic_play(&phrase);
        assert!(c.wait_log("wake: heard the phrase", 15_000).await.is_some());
        assert!(c.wait_log("wake: the call is live", 10_000).await.is_some());
        assert!(c.wait_until(2000, || proceeds(c) == 1).await);
        // nothing was buffered; the bot greets after the harness's grace period (1.5 s here)
        assert!(
            c.wait_until(10_000, || phase_seen(c, CallPhase::Speaking))
                .await,
            "the bot greets"
        );
        let call = lab.fake.calls().pop().expect("a call");
        let greetings = call
            .client_events
            .iter()
            .filter(|e| e["type"] == "response.create")
            .count();
        assert_eq!(greetings, 1, "{:?}", call.client_events);
        assert_eq!(call.turns, 0, "the caller said nothing");
        let proc = lab.ok("cat /proc/wake").await;
        assert_eq!(proc_wake(&proc, "last_buffered_ms"), 0, "{proc}");
        hang_up_by_shell(&lab, c).await;
    })
    .unwrap();
    lab.no_violations();
}

/// The line takes eight seconds to come up while the user talks on: the recording stops at
/// its cap (five seconds), what is there is handed over at once when the line is up, and
/// the call is live from then on.
#[test]
fn the_cap_is_reached_before_the_line_is_up() {
    if evalset().is_none() {
        eprintln!("no wake-word evaluation set: skipped");
        return;
    }
    let phrase = clips("positive", true, 1).remove(0);
    let mut lab = lab_switched_off();
    // (samples are compared below: the uplink's level control would change every one)
    lab.cloud().uplink_level = false;
    let (heard, sentence_at, buffered) = lab
        .go(async |c| {
            lab.sign_in(c, false).await;
            lab.machine().await;
            switch_on(c).await;
            stt(&lab, "Hey Grok", 0, None);
            voice(&lab, "A long story", "I see.", 1000);
            lab.fake
                .add_fault_json(json!({"target": "MintSandVoiceCallSecret", "times": 1,
                    "delay_ms": 8000, "action": "pass"}))
                .expect("a fault rule");
            c.sleep(800).await;
            let sentence = speech_like(16_000, 12_000, 33);
            let mut said = phrase.clone();
            said.extend_from_slice(&sentence);
            c.world.mic.borrow_mut().heard = Some(Vec::new());
            c.world.mic_play(&said);
            assert!(c.wait_log("wake: heard the phrase", 15_000).await.is_some());
            assert!(c.wait_text(T.wake_calling, 3000).await);
            let line = c
                .wait_log("wake: the line is up", 20_000)
                .await
                .expect("the line");
            assert!(line.contains("stopped at its cap"), "{line}");
            assert!(c.wait_log("wake: the call is live", 5000).await.is_some());
            assert!(c.wait_until(2000, || proceeds(c) == 1).await);
            assert!(
                c.wait_until(1000, || c.world.power.borrow().buzzes == 2)
                    .await
            );
            let proc = lab.ok("cat /proc/wake").await;
            // (five seconds and the lead-in, less the pause between the phrase and the story)
            let buffered = proc_wake(&proc, "last_buffered_ms");
            assert!((4200..=5250).contains(&buffered), "{proc}");
            // the rest of the story is heard live; then the bot answers
            assert!(
                c.wait_until(20_000, || phase_seen(c, CallPhase::Speaking))
                    .await,
                "the bot answers"
            );
            let heard = c.world.mic.borrow_mut().heard.take().unwrap();
            hang_up_by_shell(&lab, c).await;
            let at = heard
                .windows(4000)
                .position(|w| w == &phrase[..4000])
                .expect("the phrase in what the microphone delivered");
            (heard, at + phrase.len(), buffered as usize)
        })
        .unwrap();
    lab.no_violations();
    // what was buffered, sample for sample
    let uplink = uplink(&lab);
    let start = stream_start(&heard, &uplink, sentence_at.saturating_sub(16_000), 20_000)
        .expect("the stream's start");
    let want = on_the_wire(&heard, start, buffered * 16 - 1600);
    let wrong = (0..want.len()).filter(|&i| uplink[i] != want[i]).count();
    assert_eq!(wrong, 0, "samples that differ (of {})", want.len());
}

#[test]
fn the_service_can_overrule_the_detector_and_the_user_can_cancel() {
    if evalset().is_none() {
        eprintln!("no wake-word evaluation set: skipped");
        return;
    }
    let phrase = clips("positive", true, 1).remove(0);
    let lab = lab_switched_off();
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        switch_on(c).await;
        // what the user says behind the phrase each time
        let mut said = phrase.clone();
        said.extend_from_slice(&speech_like(16_000, 2000, 5));

        // ---- the service hears something else: everything is withdrawn without a word, and
        // nothing of what was said has left the station
        stt(&lab, "They grow up so fast.", 0, None);
        say_it(c, &said).await;
        assert!(
            c.wait_until(8000, || cards(c).last() == Some(&None)).await,
            "withdrawn: {:?}",
            cards(c)
        );
        assert!(c.wait_log("wake: not the phrase", 100).await.is_some());
        c.sleep(3000).await;
        assert_eq!(proceeds(c), 0);
        assert!(toasts(c).is_empty(), "{:?}", toasts(c));
        assert!(c.wait_log("ui: route Call", 10).await.is_none());
        for call in lab.fake.calls() {
            assert_eq!(call.audio_appends, 0, "audio reached the voice socket");
        }
        assert!(lab.fake.voice_records().is_empty(), "a call was recorded");
        // (what the service was sent: the clip — two seconds at most — as one unary request)
        let clips_sent: Vec<_> = lab
            .fake
            .recordings()
            .into_iter()
            .filter(|r| r.source == "transcribe_audio")
            .collect();
        assert_eq!(clips_sent.len(), 1);
        assert_eq!(clips_sent[0].sample_rate, 16_000);
        assert!(
            clips_sent[0].pcm.len() <= 2 * 32_000 && clips_sent[0].pcm.len() >= 16_000,
            "{}",
            clips_sent[0].pcm.len()
        );
        // listening again
        assert!(c.wait_log("wake: listening", 5000).await.is_some());

        // ---- the user cancels with a tap, although the service agrees
        c.sleep(2500).await;
        stt(&lab, "Hey Grok", 0, None);
        lab.fake
            .add_fault_json(json!({"target": "MintSandVoiceCallSecret", "times": 1,
                "delay_ms": 5000, "action": "pass"}))
            .expect("a fault rule");
        say_it(c, &said).await;
        card(c).await;
        assert!(c.wait_log("wake: confirmed", 5000).await.is_some());
        c.tap(160, 200).await;
        assert!(
            c.wait_until(3000, || c
                .actions()
                .contains(&uimodel::Action::WakeCallCancel))
                .await
        );
        assert!(c.wait_log("wake: cancelled", 3000).await.is_some());
        c.sleep(6000).await;
        assert_eq!(proceeds(c), 0);
        for call in lab.fake.calls() {
            assert_eq!(call.audio_appends, 0, "audio reached the voice socket");
        }
        assert!(lab.fake.voice_records().is_empty(), "a call was recorded");

        // ---- the service does not answer in time: the call goes ahead (the user can cancel)
        c.sleep(2500).await;
        stt(&lab, "Hey Grok", 0, None);
        lab.fake
            .add_fault_json(json!({"target": "TranscribeAudio", "times": 1,
                "delay_ms": 20_000, "action": "pass"}))
            .expect("a fault rule");
        voice(&lab, "something", "Yes?", 800);
        say_it(c, &said).await;
        assert!(c
            .wait_log("wake: no answer from the speech service", 15_000)
            .await
            .is_some());
        assert!(c.wait_log("wake: the call is live", 10_000).await.is_some());

        // ---- in a call the phrase is just speech: no second card
        let shown = cards(c).len();
        c.sleep(3000).await;
        c.world.mic_play(&phrase);
        c.sleep(6000).await;
        assert_eq!(cards(c).len(), shown, "no card during a call");

        let proc = lab.ok("cat /proc/wake").await;
        assert_eq!(proc_wake(&proc, "heard"), 3, "{proc}");
        assert_eq!(proc_wake(&proc, "rejected"), 1, "{proc}");
        assert_eq!(proc_wake(&proc, "cancelled"), 1, "{proc}");
        assert_eq!(proc_wake(&proc, "unanswered"), 1, "{proc}");
        assert_eq!(proc_wake(&proc, "clips_sent"), 3, "{proc}");
        assert_eq!(proc_wake(&proc, "calls"), 1, "{proc}");
    })
    .unwrap();
    lab.no_violations();
}

/// "Hey Grok" as a message: phrase and utterance are recognised as one recording, what
/// follows the phrase goes to the main bot, the chat comes up, and the reply is handed to
/// the speech output.
#[test]
fn hey_grok_as_a_message() {
    if evalset().is_none() {
        eprintln!("no wake-word evaluation set: skipped");
        return;
    }
    let phrase = clips("positive", true, 1).remove(0);
    let lab = lab_switched_off();
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        switch_on_as(c, true).await;
        assert!(lab.ok("cat /proc/wake").await.contains("action: message"));

        // ---- the phrase and a sentence
        stt(&lab, "Hey Grok, water the plants on Friday.", 0, None);
        let mut said = phrase.clone();
        said.extend_from_slice(&speech_like(16_000, 1800, 9));
        say_it(c, &said).await;
        assert_eq!(cards(c).last(), Some(&Some((WakeAction::Message, 0))));
        assert!(c.wait_text(T.wake_listening, 3000).await);
        shot(c, "listening");
        let streams = c.world.speaker.borrow().played.len();
        assert!(c.wait_log("wake: a message of", 15_000).await.is_some());
        assert_eq!(c.world.speaker.borrow().played.len(), streams, "no chime");
        // one recognition: the clip and the utterance together (2 s + 1.8 s + what frames it)
        let sent: Vec<_> = lab
            .fake
            .recordings()
            .into_iter()
            .filter(|r| r.source == "transcribe_audio")
            .collect();
        assert_eq!(sent.len(), 1);
        assert!(
            (3300..=5200).contains(&sent[0].duration_ms),
            "{} ms",
            sent[0].duration_ms
        );
        // the message, without the phrase, in the main bot's chat — which is on the glass
        assert!(c.wait_until(2000, || proceeds(c) == 1).await);
        assert!(c.wait_log("ui: route Chat", 3000).await.is_some());
        assert!(
            c.wait_until(5000, || lab.fake.sent_messages().len() == 1)
                .await,
            "{:?}",
            lab.fake.sent_messages()
        );
        let message = lab.fake.sent_messages().remove(0);
        assert!(
            message.to_string().contains("water the plants on Friday."),
            "{message}"
        );
        assert!(
            !message.to_string().to_lowercase().contains("hey grok"),
            "{message}"
        );
        assert!(c.wait_text("water the plants on Friday.", 5000).await);
        shot(c, "message");
        // the bot's reply is spoken: the speaker plays it
        assert!(
            c.wait_log("is to be spoken", 20_000).await.is_some(),
            "the reply goes to the speech output"
        );
        assert!(
            c.wait_log("speech: Reply:", 20_000).await.is_some(),
            "the reply was spoken"
        );
        assert!(
            c.world.speaker.borrow().played.len() > streams,
            "the speaker played the reply"
        );
        assert!(lab.fake.calls().is_empty(), "no call");
        // (listening again)
        assert!(c.wait_until(5000, || c.world.mic.borrow().active).await);
        c.key(station::platform::Key::A, 80).await;
        c.sleep(500).await;

        // ---- the phrase and nothing: the voice detector heard no speech behind it, the
        // speech service is asked all the same (the user may be far away), finds the phrase
        // and nothing else: a short notice, nothing is sent to the bot
        c.sleep(2500).await;
        stt(&lab, "Hey Grok.", 0, None);
        say_it(c, &phrase).await;
        assert!(
            c.wait_until(8000, || toasts(c).iter().any(|t| t == "Didn't catch that"))
                .await,
            "{:?}",
            toasts(c)
        );
        assert_eq!(cards(c).last(), Some(&None));
        assert_eq!(
            lab.fake.log_of("TranscribeAudio").len(),
            2,
            "the service was asked"
        );

        // ---- the recogniser hears something else: withdrawn without a word
        c.sleep(2500).await;
        let notices = toasts(c).len();
        stt(&lab, "And then they all went home.", 0, None);
        say_it(c, &said).await;
        assert!(c.wait_log("wake: not the phrase", 15_000).await.is_some());
        assert!(c.wait_until(2000, || cards(c).last() == Some(&None)).await);
        c.sleep(1500).await;
        assert_eq!(toasts(c).len(), notices, "{:?}", toasts(c));
        assert_eq!(lab.fake.sent_messages().len(), 1, "nothing more was sent");
        assert_eq!(proceeds(c), 1);

        let proc = lab.ok("cat /proc/wake").await;
        assert_eq!(proc_wake(&proc, "messages"), 1, "{proc}");
        assert_eq!(proc_wake(&proc, "nothing_said"), 1, "{proc}");
        assert_eq!(proc_wake(&proc, "rejected"), 1, "{proc}");
    })
    .unwrap();
    lab.no_violations();
}

/// The user says the phrase and goes on from across the room: the sentence arrives at the
/// microphone at -56 dBFS (a quiet room: -77 dBFS). It is found by the voice detector (which
/// is relative to the room's noise), recorded to its end and sent as a message. (With the
/// detector's old absolute floor of -44 dBFS: "nothing was said".)
/// The radio's power saving (`wifi::POWER_SAVE_AFTER`): the phrase wakes it, and it is awake
/// before the first connection for what was said is opened (the one for the recognition is
/// opened while the user still speaks).
#[test]
fn hey_grok_wakes_the_radio_before_anything_is_connected() {
    if evalset().is_none() {
        eprintln!("no wake-word evaluation set: skipped");
        return;
    }
    let phrase = clips("positive", true, 1).remove(0);
    let lab = lab_switched_off();
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        switch_on_as(c, true).await;
        let radio = || c.world.wifi.borrow().power_save.last().copied();
        assert!(
            c.wait_until(25_000, || radio() == Some(true)).await,
            "quiet for ten seconds: the radio may sleep"
        );
        stt(&lab, "Hey Grok, water the plants on Friday.", 0, None);
        let mut said = phrase.clone();
        said.extend_from_slice(&speech_like(16_000, 1800, 9));
        say_it(c, &said).await;
        assert!(c.wait_log("wake: a message of", 15_000).await.is_some());
        let log = stationsim::log_lines();
        let heard = log
            .iter()
            .rposition(|l| l.contains("wake: heard the phrase"))
            .expect("the detection in the log");
        let after: Vec<_> = lab
            .connects
            .borrow()
            .iter()
            .filter(|c| c.log_lines > heard)
            .map(|c| c.radio)
            .collect();
        assert!(!after.is_empty(), "a connection for the recognition");
        assert!(
            after.iter().all(|radio| *radio == Some(false)),
            "the radio was awake at every connection since the phrase: {after:?}"
        );
    });
    lab.no_violations();
}

#[test]
fn a_quiet_sentence_behind_the_phrase_is_a_message_too() {
    if evalset().is_none() {
        eprintln!("no wake-word evaluation set: skipped");
        return;
    }
    let phrase = clips("positive", true, 1).remove(0);
    let lab = lab_switched_off();
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        switch_on_as(c, true).await;
        c.world.mic.borrow_mut().noise = 8;
        stt(&lab, "Hey Grok, close the window.", 0, None);
        let sentence = speech_like(16_000, 1800, 11);
        let rms = (sentence.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>()
            / sentence.len() as f64)
            .sqrt();
        let mut said = phrase.clone();
        said.extend(sentence.iter().map(|&s| (f64::from(s) * 52.0 / rms) as i16));
        say_it(c, &said).await;
        let asked = c
            .wait_log("wake: asking the speech service", 15_000)
            .await
            .expect("the speech service is asked");
        assert!(!asked.contains("no speech was detected"), "{asked}");
        assert!(c.wait_log("wake: a message of", 15_000).await.is_some());
        // the phrase's clip (2 s), what the detector's clip leaves of the phrase, and the
        // sentence (1.8 s) with its tail
        let sent: Vec<_> = lab
            .fake
            .recordings()
            .into_iter()
            .filter(|r| r.source == "transcribe_audio")
            .collect();
        assert_eq!(sent.len(), 1);
        assert!(
            (3300..=5200).contains(&sent[0].duration_ms),
            "{} ms",
            sent[0].duration_ms
        );
        assert!(
            c.wait_until(5000, || lab.fake.sent_messages().len() == 1)
                .await,
            "{:?}",
            lab.fake.sent_messages()
        );
        assert!(lab.fake.sent_messages()[0]
            .to_string()
            .contains("close the window."));
    })
    .unwrap();
    lab.no_violations();
}

/// The bot calls its user: `call` shows the same card, answers at once, and the call takes
/// its course; `call end` hangs up; a second call, an unknown bot and a hang-up without a
/// call are refused with a reason.
#[test]
fn the_bot_starts_a_call_with_the_shell() {
    let lab = lab_switched_off();
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        assert!(lab.ok("help").await.contains("call"));
        let none = lab.sh("call end").await;
        assert_eq!(none.exit_code, Some(1), "{none:?}");
        assert!(none.stderr.contains("no call is on"), "{none:?}");
        let nobody = lab.sh("call Nobody At All").await;
        assert_eq!(nobody.exit_code, Some(1), "{nobody:?}");
        assert!(nobody.stderr.contains("no bot named"), "{nobody:?}");

        voice(&lab, "Hello?", "Hello, it is me.", 1000);
        let t0 = std::time::Instant::now();
        let out = lab.ok("call").await;
        assert!(out.contains("calling"), "{out:?}");
        assert!(
            t0.elapsed().as_secs() < 3,
            "it answers at once: {:?}",
            t0.elapsed()
        );
        assert!(
            c.wait_until(3000, || cards(c).last()
                == Some(&Some((WakeAction::Call, 0))))
                .await,
            "{:?}",
            cards(c)
        );
        assert!(c.wait_log("wake: the call is live", 10_000).await.is_some());
        assert!(c.wait_until(2000, || proceeds(c) == 1).await);
        assert!(c.wait_log("ui: route Call", 3000).await.is_some());
        assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
        // one call at a time
        let again = lab.sh("call").await;
        assert_eq!(again.exit_code, Some(1), "{again:?}");
        assert!(again.stderr.contains("in a call"), "{again:?}");
        hang_up_by_shell(&lab, c).await;
        let call = lab.fake.calls().pop().expect("a call");
        assert_eq!(
            (call.close_code, call.closed_by.as_deref()),
            (Some(1000), Some("client"))
        );

        // the user cancels the next one on the card
        c.sleep(1000).await;
        lab.fake
            .add_fault_json(json!({"target": "MintSandVoiceCallSecret", "times": 1,
                "delay_ms": 4000, "action": "pass"}))
            .expect("a fault rule");
        assert!(lab.ok("call").await.contains("calling"));
        card(c).await;
        c.tap(160, 200).await;
        assert!(c.wait_log("wake: cancelled", 3000).await.is_some());
        c.sleep(5000).await;
        assert_eq!(lab.fake.calls().len(), 1, "no second call came about");
        assert_eq!(lab.ok("echo ok").await, "ok\n");
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn other_sounds_do_not_wake_it_and_the_setting_survives_a_reboot() {
    if evalset().is_none() {
        eprintln!("no wake-word evaluation set: skipped");
        return;
    }
    let quiet = clips("negative", false, 3);
    let phrase = clips("positive", true, 1).remove(0);
    let lab = lab_switched_off();
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        // switched off: the phrase does nothing, the microphone is not even open
        c.world.mic_play(&phrase);
        c.sleep(5000).await;
        assert!(wake_calls(c).is_empty());
        assert!(!c.world.mic.borrow().active, "the microphone is closed");
        c.world.mic.borrow_mut().queue.clear();
        switch_on(c).await;
        assert!(c.world.mic.borrow().active, "listening");
        // speech, noise, music: nothing
        for clip in &quiet {
            // (ten seconds of each are enough here; the crate's own evaluation hears them whole)
            let clip = &clip[..clip.len().min(160_000)];
            c.world.mic_play(clip);
            c.sleep(clip.len() as u64 / 16 + 1500).await;
        }
        assert!(wake_calls(c).is_empty(), "{:?}", wake_calls(c));
        // the shell's `rec` takes the microphone and gets it; listening resumes afterwards
        let rec = lab.sh("rec /tmp/r.wav 1 && ls -l /tmp/r.wav").await;
        assert_eq!(rec.exit_code, Some(0), "{rec:?}");
        assert!(c.wait_log("wake: listening", 5000).await.is_some());
        // (the settings list, patiently: these tests run in real time on a busy machine)
        c.settle(3000).await;
        // Settings again (the list is where it was left: at the "Hey Grok" row, which says On
        // now, and the status bar shows the listening ear)
        c.key(station::platform::Key::C, 80).await;
        assert!(c.wait_log("ui: route Settings", 10_000).await.is_some());
        assert!(c.wait_text(T.set_wake, 10_000).await && c.sees(T.set_on));
        shot(c, "settings_on");
        assert!(c.scroll_to_text(T.set_about).await);
        reboot(c).await;
    });
    assert!(matches!(out, stationsim::Outcome::Exit(_)));
    lab.go(async |c| {
        // signed in, online → listening again without anybody touching Settings
        assert!(c.wait_log("wake: listening", 30_000).await.is_some());
        stt(&lab, "hey grok", 0, None);
        say_it(c, &phrase).await;
        assert!(c.wait_log("chat: call began", 15_000).await.is_some());
    })
    .unwrap();
    lab.no_violations();
}
