//! Bots, chats, dictation and calls end to end on the host: the station's three tasks on the
//! mock platform (`crates/convo` wired in by `src/voice/chat.rs`), driven through the UI —
//! taps on what the glass says, or the two keys of the paper board — against the in-process
//! `fakegrok` over real TCP, in real time.
//!
//! The microphone is the mock's (`World::mic_play`: a clip in the air), the speaker records
//! what it is given, `World::audio_log` lists every open and close of the two. Every test ends
//! with "no protocol violations". `CLOUD_SHOTS=<dir>` saves the glass at the interesting
//! moments, `STATION_LOG=1` prints the station's log.

mod common;

use fakegrok::chats::ReplyScript;
use fakegrok::computer::EnqueueSpec;
use fakegrok::speech::{beeps, SttScript};
use fakegrok::voice::{CallCommand, VoiceScript};
use serde_json::{json, Value};
use station::platform::{BoardCaps, ColorClass, Key};
use station::settings::Permission;
use stationsim::{find_text, log_lines, AudioEvent, Ctl, FrameBuf, Outcome, TraceItem};
use station::{Exit, UiMsg};
use uikit::strings::EN as T;
use uimodel::{
    Action, AudioState, BotActivity, BotItem, CallEnd, CallModel, CallPhase, ChatRow, ChatUpdate,
    CloudState, DictationFail, DictationModel, Listing, LoadFail, Model, RowKind, Speaker,
    TalkModel, ToastKind, WifiLevel,
};

use common::*;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

const MAIN: &str = "bot_grok_main";
const RESEARCH: &str = "bot_research";
const DEVOPS: &str = "bot_devops";

/// The four bots the station lists, in the order it lists them: the main bot, then by last
/// activity.
const NAMES: [&str; 4] = ["Grok", "Research", "Housekeeper", "DevOps"];

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn user(t: i64, text: &str) -> Value {
    json!({"body": {"kind": "message", "role": "user", "content": text, "isStreaming": false, "timestampMs": t}})
}

fn bot(t: i64, text: &str) -> Value {
    json!({"body": {"kind": "send-message", "timestampMs": t, "message": {"type": "text", "content": text}}})
}

/// The account: a main bot with a history, two bots with unread messages, one without, and a
/// bot that does not run on the server (never listed, never counted).
fn roster() -> Value {
    let now = now_ms();
    let mut main_rows = Vec::new();
    for i in 0..8 {
        let t = now - 2 * DAY + i * 3 * MIN;
        main_rows.push(user(t, &format!("Question {}", i + 1)));
        main_rows.push(bot(t + 20_000, &format!("Answer {}", i + 1)));
    }
    json!({
        "reset": true, "main_agent_id": MAIN,
        "agents": [
            {"agent_id": RESEARCH, "name": "Research", "title": "Finds things out", "avatar_shape": "hex", "avatar_color": "blue",
             "unread_count": 3, "last_message_preview": "Found 4 sources", "last_activity_at_ms": now - 12 * MIN,
             "rows": [user(now - 15 * MIN, "Find audio notes"),
                      bot(now - 14 * MIN, "Looking"),
                      bot(now - 12 * MIN, "Found 4 sources")]},
            {"agent_id": MAIN, "name": "Grok", "title": "Your main bot", "role": "main", "voice_id": "ara",
             "avatar_shape": "blob", "avatar_color": "violet",
             "last_message_preview": "Answer 8", "last_activity_at_ms": now - 2 * DAY + 22 * MIN,
             "rows": main_rows},
            {"agent_id": "bot_home", "name": "Housekeeper", "title": "Smart home", "avatar_shape": "house", "avatar_color": "orange",
             "unread_count": 1, "last_message_preview": "Hall light is off", "last_activity_at_ms": now - 3 * HOUR},
            {"agent_id": "bot_box", "name": "Box Worker", "title": "Runs in the box", "harness": "", "unread_count": 4,
             "last_message_preview": "not shown", "last_activity_at_ms": now - MIN},
            {"agent_id": DEVOPS, "name": "DevOps", "title": "CI and deploys", "avatar_shape": "cylinder", "avatar_color": "green",
             "last_message_preview": "Deploy 812 done", "last_activity_at_ms": now - DAY},
        ],
    })
}

/// A lab with the roster above. `fake`: overrides of the emulator's configuration.
fn lab_with(caps: BoardCaps, fake: Value) -> Lab {
    // (a caller of these tests may take its time before it speaks: no greeting meanwhile)
    let mut config = json!({"reply_delay_ms": 60, "reply_chunk_delay_ms": 25, "voice_pace": 2.0,
        "voice_first_grace_ms": 60_000});
    for (k, v) in fake.as_object().cloned().unwrap_or_default() {
        config[k] = v;
    }
    let mut lab = Lab::with(caps, config, Permission::Always);
    // a network that comes back is noticed quickly
    lab.cfg.tuning.rescan_period = embassy_time::Duration::from_millis(800);
    lab.cfg.tuning.rescan_period_slow = embassy_time::Duration::from_millis(800);
    lab.cfg.tuning.retry_base = embassy_time::Duration::from_millis(300);
    lab.world.wifi.borrow_mut().not_found_time = embassy_time::Duration::from_millis(200);
    seed(&lab, roster());
    lab
}

fn lab(caps: BoardCaps) -> Lab {
    lab_with(caps, json!({}))
}

fn seed(lab: &Lab, spec: Value) {
    lab.fake
        .seed_chats(serde_json::from_value(spec).expect("seed spec"))
        .expect("seeded");
}

/// A bot writes by itself.
fn say(lab: &Lab, agent: &str, text: &str) {
    lab.on(|f| {
        f.say(
            agent,
            "",
            ReplyScript {
                text: Some(text.into()),
                ..Default::default()
            },
        )
    })
    .expect("the bot exists");
}

fn script_stt(lab: &Lab, text: &str) {
    lab.fake.script_stt(SttScript {
        text: text.into(),
        ..Default::default()
    });
}

fn turn(user: &str, reply: &str, reply_ms: u32) -> VoiceScript {
    VoiceScript {
        user_transcript: Some(user.into()),
        reply_transcript: Some(reply.into()),
        reply_ms: Some(reply_ms),
        ..Default::default()
    }
}

/// Transcript watch streams open at the emulator (the roster's, or the open chat's).
fn watchers(lab: &Lab) -> u32 {
    lab.fake.inner.st().chats.watchers
}

/// Requests of the conversations (not the computer channel's) the emulator has seen.
fn chat_requests(lab: &Lab) -> Vec<String> {
    lab.fake
        .log()
        .into_iter()
        .map(|e| e.path)
        .filter(|p| {
            p.contains("GrokBot")
                && !p.contains("UserComputer")
                && !p.contains("AgentSkill")
                && !p.contains("LocalToolPermission")
        })
        .collect()
}

// ------------------------------------------------------------------------------------------
// What the station told its UI, and what the log says

/// A position in the trace: "from now on".
fn mark(c: &Ctl<'_>) -> usize {
    c.shared.trace.len()
}

/// The view models sent to the UI from trace position `from` on.
fn models_since(c: &Ctl<'_>, from: usize) -> Vec<Model> {
    c.shared
        .trace
        .since(from)
        .into_iter()
        .filter_map(|t| match t {
            TraceItem::Ui(UiMsg::Model(m)) => Some(m),
            _ => None,
        })
        .collect()
}

fn actions_since(c: &Ctl<'_>, from: usize) -> Vec<Action> {
    c.shared
        .trace
        .since(from)
        .into_iter()
        .filter_map(|t| match t {
            TraceItem::Action(a) => Some(a),
            _ => None,
        })
        .collect()
}

/// Wait (up to 30 s) for a view model sent at or after trace position `from`.
async fn wait_model<R>(
    c: &Ctl<'_>,
    from: usize,
    what: &str,
    pick: impl Fn(&Model) -> Option<R>,
) -> R {
    let mut found = None;
    let ok = c
        .wait_until(30_000, || {
            found = models_since(c, from).iter().find_map(&pick);
            found.is_some()
        })
        .await;
    if !ok {
        shot(c, "timeout");
        let all: Vec<Model> = models_since(c, from)
            .into_iter()
            .filter(|m| !matches!(m, Model::Status(_) | Model::BotAvatar { .. }))
            .collect();
        let log = log_lines();
        panic!(
            "{what}: not seen within 30 s.\nmodels since: {:#?}\nlog: {:#?}",
            &all[all.len().saturating_sub(10)..],
            &log[log.len().saturating_sub(25)..]
        );
    }
    found.unwrap()
}

/// Position (among the models since `from`) of the first model `pick` accepts.
fn position(c: &Ctl<'_>, from: usize, pick: impl Fn(&Model) -> bool) -> Option<usize> {
    models_since(c, from).iter().position(pick)
}

fn log_mark() -> usize {
    log_lines().len()
}

/// Wait for a log line printed at or after line `from`.
async fn wait_logged(c: &Ctl<'_>, from: usize, needle: &str) {
    let ok = c
        .wait_until(30_000, || {
            log_lines()[from..].iter().any(|l| l.contains(needle))
        })
        .await;
    if !ok {
        shot(c, "timeout");
        let log = log_lines();
        panic!(
            "no log line {needle:?} within 30 s; the log ends: {:#?}",
            &log[log.len().saturating_sub(25)..]
        );
    }
}

fn logged(from: usize, needle: &str) -> bool {
    log_lines()[from..].iter().any(|l| l.contains(needle))
}

/// The bots list that was sent last.
fn bots(c: &Ctl<'_>) -> Vec<BotItem> {
    c.models()
        .into_iter()
        .rev()
        .find_map(|m| match m {
            Model::Bots(Listing::Items(items)) => Some(items),
            _ => None,
        })
        .unwrap_or_default()
}

fn names(items: &[BotItem]) -> Vec<&str> {
    items.iter().map(|b| b.name.as_str()).collect()
}

/// The unread count the home screen was given last.
fn home_unread(c: &Ctl<'_>) -> Option<u16> {
    c.models().into_iter().rev().find_map(|m| match m {
        Model::Home(h) => Some(h.unread),
        _ => None,
    })
}

/// The open chat's rows as the UI holds them: the last `Open` and what came after it.
fn transcript(c: &Ctl<'_>) -> Vec<ChatRow> {
    let mut rows: Vec<ChatRow> = Vec::new();
    for m in c.models() {
        let Model::Chat(update) = m else { continue };
        match update {
            ChatUpdate::Open { rows: r, .. } => rows = r,
            ChatUpdate::Older { rows: mut r, .. } => {
                r.append(&mut rows);
                rows = r;
            }
            ChatUpdate::Newer { rows: r, .. } => rows.extend(r),
            ChatUpdate::Upsert(row) => match rows.iter_mut().find(|x| x.id == row.id) {
                Some(x) => *x = row,
                None => rows.push(row),
            },
            ChatUpdate::Remove(id) => rows.retain(|r| r.id != id),
            _ => {}
        }
    }
    rows
}

/// The texts of the open chat's rows of these kinds.
fn texts(c: &Ctl<'_>, kinds: &[RowKind]) -> Vec<String> {
    transcript(c)
        .into_iter()
        .filter(|r| kinds.contains(&r.kind))
        .map(|r| r.text)
        .collect()
}

fn dictation(m: &Model) -> Option<DictationModel> {
    match m {
        Model::Dictation(d) => Some(d.clone()),
        _ => None,
    }
}

fn dictation_result(m: &Model) -> Option<Result<String, DictationFail>> {
    match m {
        Model::Dictation(DictationModel::Result(text)) => Some(Ok(text.clone())),
        Model::Dictation(DictationModel::Failed(why)) => Some(Err(*why)),
        _ => None,
    }
}

fn call_phase(want: CallPhase) -> impl Fn(&Model) -> Option<()> {
    move |m| matches!(m, Model::Call(CallModel { phase, .. }) if *phase == want).then_some(())
}

fn caption(who: Speaker, text: &'static str) -> impl Fn(&Model) -> Option<()> {
    move |m| matches!(m, Model::Caption(c) if c.who == who && c.text == text).then_some(())
}

/// A row of the open chat arriving (or changing).
fn row(kind: RowKind, text: &'static str) -> impl Fn(&Model) -> Option<ChatRow> {
    move |m| match m {
        Model::Chat(ChatUpdate::Upsert(row)) if row.kind == kind && row.text == text => {
            Some(row.clone())
        }
        _ => None,
    }
}

fn chat_open(m: &Model) -> Option<(String, Vec<ChatRow>)> {
    match m {
        Model::Chat(ChatUpdate::Open { title, rows, .. }) => Some((title.clone(), rows.clone())),
        _ => None,
    }
}

// ------------------------------------------------------------------------------------------
// The glass and the input devices

fn touch(c: &Ctl<'_>) -> bool {
    c.world.caps.input.touch
}

fn mono(c: &Ctl<'_>) -> bool {
    c.world.caps.screen.color == ColorClass::Mono
}

/// The unread dot at the right end of the list row that says `name`: something that is not
/// the row's background, in the margin beside the name.
fn unread_dot(c: &Ctl<'_>, name: &str) -> bool {
    let g = c.glass();
    let Some(r) = find_text(&g, name).first().copied() else {
        return false;
    };
    let (x0, x1) = (g.w - 24, g.w - 9);
    let (y0, y1) = (r.y.max(0) as usize, (r.bottom() as usize + 8).min(g.h));
    let background = g.px[y0 * g.w + x0];
    let dots = (y0..y1)
        .flat_map(|y| (x0..x1).map(move |x| (x, y)))
        .filter(|&(x, y)| g.px[y * g.w + x] != background)
        .count();
    dots >= 20
}

/// Use the target that says `text`: a tap on a touch screen; with two buttons, PWR steps the
/// focus to it and PWR twice chooses it.
async fn press(c: &Ctl<'_>, text: &str) {
    if touch(c) {
        if !c.wait_text(text, 5000).await {
            shot(c, "missing");
            panic!("{text:?} is not on the glass");
        }
        assert!(c.tap_text(text).await);
    } else {
        paper_choose(c, text).await;
    }
}

/// One step back: key A on the Core2 (every screen here has "back" on it), BOOT twice with
/// two buttons.
async fn back(c: &Ctl<'_>) {
    if touch(c) {
        c.key(Key::A, 80).await;
    } else {
        c.double(Key::A).await;
    }
}

/// The buttons of the chat screen. On the paper board they are icons; their places in the row
/// are (dictate, call, up, down) and, on the sheet with a result, (cancel, redo, send).
#[derive(Clone, Copy)]
enum Button {
    Dictate,
    Call,
    Redo,
    Send,
}

async fn press_button(c: &Ctl<'_>, button: Button) {
    if touch(c) {
        let text = match button {
            Button::Dictate => T.chat_dictate,
            Button::Call => T.chat_call,
            Button::Redo => T.dict_redo,
            Button::Send => T.dict_send,
        };
        press(c, text).await;
    } else {
        // two buttons: a chat's one action (PWR twice) calls; there is no dictation (the
        // paper board's voice message is push-to-talk on Home)
        match button {
            Button::Call => c.double(Key::B).await,
            _ => panic!("no dictation with two buttons"),
        }
    }
}

/// Start a recording with `button` (Dictate or Redo) and wait for the microphone. Returns the
/// trace position before the press.
async fn start_recording(c: &Ctl<'_>, button: Button) -> usize {
    let from = mark(c);
    let opens = c.world.mic.borrow().opens;
    press_button(c, button).await;
    let open = c
        .wait_until(10_000, || {
            let mic = c.world.mic.borrow();
            mic.opens > opens && mic.active && recording(c)
        })
        .await;
    assert!(
        open,
        "the microphone opens: {:?}",
        models_since(c, from)
            .iter()
            .filter_map(dictation)
            .collect::<Vec<_>>()
    );
    let actions = actions_since(c, from);
    assert_eq!(
        actions,
        [Action::DictateStart],
        "one tap starts a recording that stays on"
    );
    from
}

/// The user says `clip` into the recording that runs: a sound in the air before it began
/// would have been heard by the "Hey Grok" listener. Returns the microphone's sample count
/// when the recording began, and how much silence it has had since.
fn speak(c: &Ctl<'_>, clip: &[i16]) -> (u64, usize) {
    let lead = {
        let mic = c.world.mic.borrow();
        (
            mic.delivered_at_open,
            (mic.delivered - mic.delivered_at_open) as usize,
        )
    };
    c.world.mic_play(clip);
    lead
}

/// What a recording got from the moment the user spoke (see [`speak`]).
fn after_lead(got: &[i16], lead: usize) -> &[i16] {
    assert!(
        got[..lead].iter().all(|&s| s == 0),
        "silence before the user spoke"
    );
    &got[lead..]
}

/// From the home screen to the bots list; the list as the UI got it.
async fn open_bots(c: &Ctl<'_>) -> Vec<BotItem> {
    let (from, log) = (mark(c), log_mark());
    assert!(
        c.wait_text(T.home_chats, 5000).await,
        "the way to the chats"
    );
    if touch(c) {
        // the Core2's left key, under the word
        c.key(Key::A, 80).await;
    } else {
        // two buttons: reading is Messages (Chats is the list to call from)
        press(c, "Messages").await;
    }
    wait_logged(c, log, "ui: route Bots").await;
    wait_model(c, from, "the bots list", |m| {
        matches!(m, Model::Bots(Listing::Items(items)) if !items.is_empty()).then_some(())
    })
    .await;
    c.settle(3000).await;
    bots(c)
}

/// From the bots list into the chat of the bot called `name`; its title and rows.
async fn open_chat(c: &Ctl<'_>, name: &str) -> (String, Vec<ChatRow>) {
    let (from, log) = (mark(c), log_mark());
    press(c, name).await;
    let opened = wait_model(c, from, "the chat opens", chat_open).await;
    wait_logged(c, log, "ui: route Chat").await;
    c.settle(3000).await;
    opened
}

/// Sign in (no skill), go to the bots list and open a bot's chat.
async fn to_chat(lab: &Lab, c: &Ctl<'_>, name: &str) {
    lab.sign_in(c, false).await;
    lab.machine().await;
    open_bots(c).await;
    let (title, _) = open_chat(c, name).await;
    assert_eq!(title, name);
}

/// Wait until neither audio device is in use (the "Hey Grok" listener aside).
async fn devices_released(c: &Ctl<'_>) {
    let free = c.wait_until(10_000, || devices_free(c)).await;
    assert!(free, "the microphone and the speaker are released");
}

/// The mock drivers' record: never two captures or playbacks at once, never the microphone
/// and the speaker together, and nobody was ever refused by the drivers' lock.
fn never_both_open(log: &[AudioEvent]) {
    let (mut mic, mut speaker) = (false, false);
    for (i, event) in log.iter().enumerate() {
        match event {
            AudioEvent::MicOpen(_) => {
                assert!(!mic && !speaker, "event {i} of {log:?}");
                mic = true;
            }
            AudioEvent::MicClose => mic = false,
            AudioEvent::SpeakerOpen(_) => {
                assert!(!mic && !speaker, "event {i} of {log:?}");
                speaker = true;
            }
            AudioEvent::SpeakerClose => speaker = false,
            AudioEvent::MicRefused | AudioEvent::SpeakerRefused => {
                panic!("a driver was asked while the other was open: event {i} of {log:?}")
            }
        }
    }
}

// ------------------------------------------------------------------------------------------
// Signals

// ------------------------------------------------------------------------------------------
// 1: home → bots → chat → a live message → back, and the unread count

fn bots_chat_and_unread(caps: BoardCaps) {
    let lab = lab(caps);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        // the home screen counts the unread messages before any list was opened (3 + 1; the
        // bot that does not run on the server is not counted)
        assert!(
            c.wait_until(15_000, || home_unread(c) == Some(4)).await,
            "the unread count reaches the home screen: {:?}",
            home_unread(c)
        );
        let count = |n: u16| {
            if touch(c) {
                format!("{} {n}", T.home_unread)
            } else {
                format!("{n} new")
            }
        };
        assert!(c.wait_text(&count(4), 5000).await, "and is shown");
        shot(c, "home");

        // the bots: the main one first, then by last activity; unread marks from the seed
        let list = open_bots(c).await;
        shot(c, "bots");
        assert_eq!(names(&list), NAMES);
        let unread: Vec<u16> = list.iter().map(|b| b.unread).collect();
        assert_eq!(unread, [0, 3, 1, 0]);
        // (paper: three two-line rows a page; the fourth bot is on the second)
        let page = if touch(c) { list.len() } else { 3 };
        for b in &list[..page] {
            assert!(c.sees(&b.name), "{:?} is on the glass", b.name);
            assert!(c.sees(&b.preview), "{:?} is on the glass", b.preview);
            assert_eq!(
                unread_dot(c, &b.name),
                b.unread > 0,
                "the unread dot of {:?}",
                b.name
            );
        }
        let rows: Vec<i32> = NAMES[..page].iter().map(|n| c.find_text(n)[0].y).collect();
        assert!(rows.is_sorted(), "top to bottom in that order: {rows:?}");

        // a bot writes while the list is on the screen: its row follows, the home count too
        let from = mark(c);
        say(&lab, DEVOPS, "Deploy 813 rolls");
        wait_model(c, from, "the row of the bot that wrote", |m| match m {
            Model::Bots(Listing::Items(items)) => items
                .iter()
                .any(|b| b.name == "DevOps" && b.unread == 1 && b.preview == "Deploy 813 rolls")
                .then_some(()),
            _ => None,
        })
        .await;
        assert!(c.wait_until(10_000, || home_unread(c) == Some(5)).await);
        if !touch(c) {
            // (paper: down to the second page, where DevOps is)
            for _ in 0..3 {
                c.single(Key::B).await;
            }
        }
        assert!(c.wait_text("Deploy 813 rolls", 5000).await);
        c.settle(3000).await;
        assert!(unread_dot(c, "DevOps"));
        assert_eq!(names(&bots(c)), NAMES, "rows do not jump under the finger");

        // open the bot with three unread messages: its newest rows, and it counts as read
        let (title, _) = open_chat(c, "Research").await;
        shot(c, "chat");
        assert_eq!(title, "Research");
        assert_eq!(
            texts(c, &[RowKind::User, RowKind::Bot]),
            ["Find audio notes", "Looking", "Found 4 sources"]
        );
        for text in ["Find audio notes", "Looking", "Found 4 sources"] {
            // (paper: a message wraps after "Research: Found 4")
            let text = if touch(c) {
                text
            } else {
                text.trim_end_matches(" sources")
            };
            assert!(c.sees(text), "{text:?} is on the glass");
        }
        assert!(
            c.wait_until(10_000, || home_unread(c) == Some(2)).await,
            "opened is read: {:?}",
            home_unread(c)
        );
        assert!(
            c.wait_until(10_000, || !lab
                .fake
                .log_of("SetGrokBotAgentClientState")
                .is_empty())
                .await,
            "the server was told"
        );

        // the bot writes while its chat is open: the row appears, and stays read
        let from = mark(c);
        say(&lab, RESEARCH, "Two more found");
        let live = wait_model(c, from, "the live row", row(RowKind::Bot, "Two more found")).await;
        assert!(!live.pending);
        // (paper: the line wraps before "found")
        let live_text = if touch(c) {
            "Two more found"
        } else {
            "Two more"
        };
        assert!(c.wait_text(live_text, 8000).await);
        shot(c, "chat-live");
        assert_eq!(
            texts(c, &[RowKind::User, RowKind::Bot]),
            [
                "Find audio notes",
                "Looking",
                "Found 4 sources",
                "Two more found"
            ]
        );
        // (a reply counts as read after it has been on the screen for a moment)
        assert!(
            c.wait_until(10_000, || lab
                .fake
                .log_of("SetGrokBotAgentClientState")
                .len()
                >= 2)
                .await,
            "the reply is marked read"
        );

        // back to the list: the chat is closed, the bot's row is up to date and read
        let (from, log) = (mark(c), log_mark());
        back(c).await;
        wait_logged(c, log, "ui: route Bots").await;
        assert!(actions_since(c, from).contains(&Action::CloseChat));
        assert!(c.wait_text("Two more found", 8000).await, "the new preview");
        assert!(
            c.wait_until(10_000, || bots(c).iter().any(|b| b.name == "Research"
                && b.unread == 0
                && b.preview == "Two more found"))
                .await,
            "{:?}",
            bots(c)
        );
        c.settle(3000).await;
        shot(c, "bots-again");
        assert!(!unread_dot(c, "Research") && unread_dot(c, "Housekeeper"));

        // back home: the count is what is still unread (1 + 1)
        let log = log_mark();
        back(c).await;
        wait_logged(c, log, "ui: route Home").await;
        assert!(c.wait_text(&count(2), 8000).await);
        shot(c, "home-again");
        assert_eq!(home_unread(c), Some(2));
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn bots_chat_and_the_unread_count() {
    bots_chat_and_unread(stationsim::boards::CORE2_V13);
}

#[test]
fn bots_chat_and_the_unread_count_with_two_keys_on_paper() {
    bots_chat_and_unread(stationsim::boards::EPAPER_1IN54_V2);
}

// ------------------------------------------------------------------------------------------
// 2 + 3: dictation, the message it sends, the streamed reply

/// Did the level meter of the dictation sheet move in these pictures of a recording?
fn meter_moved(c: &Ctl<'_>, frames: &[FrameBuf]) -> bool {
    if mono(c) {
        // paper: a bar of three steps. The pictures that show the recording sheet (its
        // "Speak…" line) differ from each other above that line.
        let mut bars: Vec<Vec<u16>> = Vec::new();
        for f in frames {
            if let Some(hint) = find_text(f, T.dict_speak).first() {
                let area = f.px[30 * f.w..hint.y as usize * f.w].to_vec();
                if !bars.contains(&area) {
                    bars.push(area);
                }
            }
        }
        bars.len() >= 2
    } else {
        // colour: the bars are drawn in the recording colour; how much of it is on the glass
        // (below the status bar) follows the level
        let red = |f: &FrameBuf| {
            f.px[30 * f.w..]
                .iter()
                .filter(|&&p| p == uikit::DARK.danger.0)
                .count()
        };
        let mut amounts: Vec<usize> = frames.iter().map(red).filter(|&n| n > 0).collect();
        amounts.sort_unstable();
        amounts.dedup();
        amounts.len() >= 5 && amounts[amounts.len() - 1] >= amounts[0] + 300
    }
}

fn dictation_to_a_streamed_reply(caps: BoardCaps) {
    const REPLY: &str = "Nothing new: the station hums along quietly.";
    let lab = lab_with(
        caps,
        json!({"reply_delay_ms": 500, "reply_chunk_delay_ms": 250}),
    );
    lab.go(async |c| {
        to_chat(&lab, c, "Grok").await;
        // (silence is digital silence here: what the recogniser must get is known exactly)
        c.world.mic.borrow_mut().noise = 0;

        // ---- a recording that ends by itself when the speaker has finished
        script_stt(&lab, "Any news today?");
        let clip = utterance(16_000, 300, 1300, 7);
        let from = start_recording(c, Button::Dictate).await;
        assert_eq!(c.world.mic.borrow().rate, 16_000);
        let (heard_before, lead) = speak(c, &clip);
        let (_, frames) = frames_during(
            c,
            wait_model(c, from, "the end of speech", |m| {
                (dictation(m)? == DictationModel::Recognising).then_some(())
            }),
        )
        .await;
        let result = wait_model(c, from, "the text", dictation_result).await;
        assert_eq!(result, Ok("Any news today?".into()));
        assert!(
            !recording(c),
            "the microphone is released before the result is shown"
        );
        let heard = (c.world.mic.borrow().delivered - heard_before) as usize;
        assert!(c.wait_text("Any news today?", 8000).await, "on the sheet");
        shot(c, "result");
        assert!(meter_moved(c, &frames), "the level meter moved");
        let status: Vec<AudioState> = models_since(c, from)
            .iter()
            .filter_map(|m| match m {
                Model::Status(s) => Some(s.audio),
                _ => None,
            })
            .collect();
        assert!(
            status.contains(&AudioState::Recording) && status.last() == Some(&AudioState::Idle),
            "the status bar's microphone: {status:?}"
        );
        // what the recogniser got: the microphone's audio at 16 kHz, all of it and nothing
        // else — 0.3 s, 1.3 s of speech and the 0.8 s of silence that ended the recording
        let first = lab.fake.recordings().pop().expect("a recording");
        assert_eq!(
            (first.source.as_str(), first.sample_rate),
            ("transcribe_audio", 16_000)
        );
        assert!(
            (2200..3600).contains(&first.duration_ms),
            "{} ms",
            first.duration_ms
        );
        let got = bytes_to_samples(&first.pcm);
        assert!(
            got.len() <= heard && got.len() + 3200 >= heard,
            "{} samples of the {heard} the microphone delivered",
            got.len()
        );
        let got = after_lead(&got, lead);
        // (the same sound sample for sample, at the level the uplink's gain control gives it;
        // a board with echo control hands it out one block late: the canceller's residual
        // suppressor works on the block before)
        let late = if caps.duplex_calls() { 128 } else { 0 };
        let (similarity, lag) = correlation(
            got,
            &high_passed(&clip_then_silence(&clip, got.len())),
            late + 2,
        );
        assert!(
            similarity > 0.95 && lag == -(late as isize),
            "similarity {similarity} at lag {lag}"
        );

        // ---- "Redo": a second take, ended by hand
        // (the speaker is still talking when "Done" is pressed, also at the paper's pace)
        script_stt(&lab, "Is all well?");
        let clip = utterance(16_000, 200, 12_000, 11);
        let from = start_recording(c, Button::Redo).await;
        let (heard_before, lead) = speak(c, &clip);
        assert!(
            c.wait_until(10_000, || c.world.mic.borrow().delivered
                >= heard_before + 16_000 * 3 / 2)
                .await
        );
        press(c, T.dict_stop).await;
        let result = wait_model(c, from, "the second text", dictation_result).await;
        assert_eq!(result, Ok("Is all well?".into()));
        assert!(!recording(c));
        let second = lab.fake.recordings().pop().unwrap();
        assert_eq!(second.source, "transcribe_audio");
        assert!(
            (1400..9000).contains(&second.duration_ms),
            "{} ms",
            second.duration_ms
        );
        let got = bytes_to_samples(&second.pcm);
        let got = after_lead(&got, lead);
        let (similarity, lag) = correlation(
            got,
            &high_passed(&clip_then_silence(&clip, got.len())),
            late + 2,
        );
        assert!(
            similarity > 0.95 && lag == -(late as isize),
            "similarity {similarity} at lag {lag}"
        );
        assert!(c.wait_text("Is all well?", 8000).await);

        // ---- "Send": the bubble at once, its echo, then the reply as it is written
        lab.fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some(REPLY.into()),
                preview_steps: Some(6),
                ..Default::default()
            },
        );
        let from = mark(c);
        let (_, frames) = frames_during(c, async {
            press_button(c, Button::Send).await;
            wait_model(c, from, "the reply", row(RowKind::Bot, REPLY)).await;
            wait_model(c, from, "the status line cleared", |m| {
                matches!(m, Model::Chat(ChatUpdate::Activity(BotActivity::Idle))).then_some(())
            })
            .await;
            c.settle(3000).await;
        })
        .await;
        shot(c, "reply");
        assert_eq!(
            actions_since(c, from),
            [Action::SendText("Is all well?".into())]
        );
        let at = |pick: &dyn Fn(&Model) -> bool| position(c, from, pick);
        let pending = at(&|m| {
            matches!(m, Model::Chat(ChatUpdate::Upsert(r))
                if r.kind == RowKind::User && r.text == "Is all well?" && r.pending)
        });
        let echo = at(&|m| {
            matches!(m, Model::Chat(ChatUpdate::Upsert(r))
                if r.kind == RowKind::User && r.text == "Is all well?" && !r.pending)
        });
        let busy = at(&|m| {
            matches!(
                m,
                Model::Chat(ChatUpdate::Activity(
                    BotActivity::Thinking | BotActivity::Typing
                ))
            )
        });
        let last = at(&|m| row(RowKind::Bot, REPLY)(m).is_some());
        assert!(
            pending.is_some() && pending < echo && echo < busy && busy < last,
            "pending bubble {pending:?}, echo {echo:?}, status line {busy:?}, reply {last:?}"
        );
        let previews: Vec<String> = models_since(c, from)
            .iter()
            .filter_map(|m| match m {
                Model::Chat(ChatUpdate::Preview(Some(text))) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(previews.len() >= 3, "{previews:?}");
        assert!(
            previews
                .windows(2)
                .all(|w| w[1].starts_with(&w[0]) && w[1].len() > w[0].len())
                && REPLY.starts_with(previews.last().unwrap()),
            "the reply grows: {previews:?}"
        );
        let rows = transcript(c);
        let tail: Vec<(RowKind, &str, bool)> = rows[rows.len() - 2..]
            .iter()
            .map(|r| (r.kind, r.text.as_str(), r.pending))
            .collect();
        assert_eq!(
            tail,
            [
                (RowKind::User, "Is all well?", false),
                (RowKind::Bot, REPLY, false)
            ],
            "the pending bubble was replaced by the transcript's row"
        );
        // the glass: the reply is there in the end ...
        assert!(c.sees("quietly."), "the end of the reply");
        if !mono(c) {
            // ... and on a fast panel one can watch it: the status line while the bot is
            // busy, then the text growing
            let seen = |text: &str| frames.iter().any(|f| !find_text(f, text).is_empty());
            assert!(
                seen(T.chat_status_running) || seen(T.chat_status_typing),
                "a status line was shown in one of {} pictures",
                frames.len()
            );
            assert!(
                frames
                    .iter()
                    .any(|f| !find_text(f, "Nothing").is_empty()
                        && find_text(f, "quietly.").is_empty()),
                "the reply was shown while it grew"
            );
        }
        // what the server received
        let sent = lab.fake.sent_messages();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(
            (sent[0]["text"].as_str(), sent[0]["agent_id"].as_str()),
            (Some("Is all well?"), Some(MAIN))
        );
        assert_eq!(lab.fake.recordings().len(), 2);
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn dictation_sends_a_message_and_the_reply_streams_in() {
    dictation_to_a_streamed_reply(stationsim::boards::CORE2_V13);
}

/// Push-to-talk on the paper board: BOOT held on Home records a
/// message for the main bot, the release sends it, and the replies are shown and spoken, one
/// after the other, until the bot falls silent. PWR pressed while BOOT is held cancels:
/// nothing is sent.
#[test]
fn push_to_talk_to_a_spoken_reply_on_paper() {
    const INTERIM: &str = "Let me check.";
    const REPLY: &str = "No, it is dry today.";
    let mut lab = lab_with(
        stationsim::boards::EPAPER_1IN54_V2,
        json!({"reply_delay_ms": 500}),
    );
    // (the replies end 3 s after the last one, not 30)
    lab.cloud().reply_quiet = embassy_time::Duration::from_secs(3);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        c.settle(3000).await;
        c.world.mic.borrow_mut().noise = 0;
        script_stt(&lab, "Is it raining?");
        lab.fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some(REPLY.into()),
                extra_rows: vec![
                    json!({"kind": "send-message", "message": {"type": "text", "content": INTERIM}}),
                ],
                ..Default::default()
            },
        );
        let clip = utterance(16_000, 200, 1300, 7);
        c.world.mic_play(&clip);
        let (from, log) = (mark(c), log_mark());
        // held for 2.6 s: the recording starts at 0.6 s; the release sends it
        c.key(Key::A, 2600).await;
        let talk = |want: fn(&TalkModel) -> bool| {
            move |m: &Model| match m {
                Model::Talk(Some(t)) if want(t) => Some(t.clone()),
                _ => None,
            }
        };
        let heard = wait_model(
            c,
            from,
            "what was heard",
            talk(|t| matches!(t, TalkModel::Thinking { .. })),
        )
        .await;
        assert_eq!(
            heard,
            TalkModel::Thinking {
                heard: "Is it raining?".into()
            }
        );
        assert_eq!(actions_since(c, from), [Action::TalkStart, Action::TalkEnd]);
        let rec = lab.fake.recordings().pop().expect("a recording");
        assert_eq!(
            (rec.source.as_str(), rec.sample_rate),
            ("transcribe_audio", 16_000)
        );
        // (the hold minus the long press, give or take a block)
        assert!(
            (1700..2200).contains(&rec.duration_ms),
            "{} ms",
            rec.duration_ms
        );
        // each reply while it is spoken, then the last one stays
        let answering = |reply: &'static str| {
            move |m: &Model| match m {
                Model::Talk(Some(t @ TalkModel::Answering { reply: r, .. })) if r == reply => {
                    Some(t.clone())
                }
                _ => None,
            }
        };
        let interim = wait_model(c, from, "the first reply", answering(INTERIM)).await;
        assert_eq!(
            interim,
            TalkModel::Answering {
                heard: "Is it raining?".into(),
                reply: INTERIM.into()
            }
        );
        wait_model(c, from, "the second reply", answering(REPLY)).await;
        assert!(c.wait_text("it is dry today.", 8000).await, "on the glass");
        shot(c, "talk-answer");
        wait_logged(c, log, "speech: Reply: 20 characters").await;
        let over = wait_model(
            c,
            from,
            "the end of the replies",
            talk(|t| matches!(t, TalkModel::Answered { .. })),
        )
        .await;
        assert_eq!(
            over,
            TalkModel::Answered {
                heard: "Is it raining?".into(),
                reply: REPLY.into()
            }
        );
        let spoken: Vec<_> = lab
            .fake
            .tts_requests()
            .iter()
            .map(|r| r["text"].clone())
            .collect();
        assert_eq!(spoken, [INTERIM, REPLY]);
        let sent = lab.fake.sent_messages();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(
            (sent[0]["text"].as_str(), sent[0]["agent_id"].as_str()),
            (Some("Is it raining?"), Some(MAIN))
        );
        // a press closes the answer: Home
        c.single(Key::B).await;
        assert!(c.wait_text("Call Grok", 8000).await);

        // ---- cancelled: PWR while BOOT is held
        c.world.mic_play(&clip);
        let from = mark(c);
        embassy_futures::join::join(c.key(Key::A, 3000), async {
            c.sleep(1500).await;
            c.key(Key::B, 80).await;
        })
        .await;
        c.settle(3000).await;
        assert_eq!(
            actions_since(c, from),
            [Action::TalkStart, Action::TalkCancel]
        );
        devices_released(c).await;
        assert_eq!(
            lab.fake.recordings().len(),
            1,
            "nothing more was recognised"
        );
        assert_eq!(lab.fake.sent_messages().len(), 1, "nothing more was sent");
        assert!(c.sees("Call Grok"));
    })
    .unwrap();
    lab.no_violations();
}

/// BOOT held a moment too short over an answer, with the panel slower than the long press, and
/// slower than the whole hold: the recording ends with the release, nothing is recognised or
/// sent.
#[test]
fn a_short_hold_over_an_answer_records_nothing_on_paper() {
    let lab = lab(stationsim::boards::EPAPER_1IN54_V2);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        c.settle(3000).await;
        c.world.mic.borrow_mut().noise = 0;
        let clip = utterance(16_000, 200, 1300, 7);
        for (n, flush_ms) in [(1, 650), (2, 1500)] {
            c.world.display.borrow_mut().flush_time = embassy_time::Duration::from_millis(300);
            script_stt(&lab, "Is it raining?");
            c.world.mic_play(&clip);
            let from = mark(c);
            c.key(Key::A, 2600).await;
            wait_model(c, from, "the answer", |m| {
                matches!(m, Model::Talk(Some(TalkModel::Answering { .. }))).then_some(())
            })
            .await;
            c.settle(3000).await;
            c.world.display.borrow_mut().flush_time =
                embassy_time::Duration::from_millis(flush_ms);
            let from = mark(c);
            c.key(Key::A, 900).await;
            c.sleep(2 * flush_ms + 1000).await;
            assert!(devices_free(c), "{flush_ms} ms: the microphone is still open");
            let got = actions_since(c, from);
            assert!(
                got.ends_with(&[Action::TalkStart, Action::TalkCancel]),
                "{flush_ms} ms: {got:?}"
            );
            assert_eq!(lab.fake.recordings().len(), n, "{flush_ms} ms");
            assert_eq!(lab.fake.sent_messages().len(), n, "{flush_ms} ms");
        }
    })
    .unwrap();
    lab.no_violations();
}

/// Cancel, a recording that is too short, and a microphone the shell is using.
#[test]
fn dictation_cancelled_too_short_and_a_busy_microphone() {
    let mut lab = lab(stationsim::boards::CORE2_V13);
    // "too short" must not depend on how fast this machine taps twice: here it is 1.5 s
    lab.cloud().tune_chat = Some(|cfg| {
        cfg.dictation.min_duration = embassy_time::Duration::from_millis(1500);
    });
    lab.go(async |c| {
        to_chat(&lab, c, "Grok").await;
        let machine = lab.machine().await;

        // ---- cancel while recording
        let from = start_recording(c, Button::Dictate).await;
        assert!(c.wait_text(T.dict_speak, 5000).await, "the sheet");
        press(c, T.cancel).await;
        wait_model(c, from, "the sheet closes", |m| {
            (dictation(m)? == DictationModel::Idle).then_some(())
        })
        .await;
        devices_released(c).await;
        assert_eq!(
            actions_since(c, from),
            [Action::DictateStart, Action::DictateCancel]
        );
        assert!(c.wait_text(T.chat_dictate, 5000).await, "the chat again");
        assert!(
            models_since(c, from)
                .iter()
                .all(|m| dictation_result(m).is_none()),
            "nothing was recognised"
        );
        // (the recording never left the station: it is sent only when the user is done)
        assert!(lab.fake.log_of("TranscribeAudio").is_empty());
        assert!(lab.fake.recordings().is_empty());

        // ---- stopped at once: nothing to recognise
        let from = start_recording(c, Button::Dictate).await;
        press(c, T.dict_stop).await;
        let result = wait_model(c, from, "too short", dictation_result).await;
        assert_eq!(result, Err(DictationFail::NoSpeech));
        devices_released(c).await;
        assert!(c.wait_text(T.dict_fail_nospeech, 5000).await);
        shot(c, "too-short");
        press(c, T.cancel).await;
        assert!(c.wait_text(T.chat_dictate, 5000).await);

        // ---- the bot is recording with the microphone (the shell's `rec`) when the user
        // taps Dictate: the user is told, the bot's recording goes on
        let opens = c.world.mic.borrow().opens;
        let rec = lab
            .fake
            .enqueue(
                &machine,
                EnqueueSpec::shell("rec /tmp/busy.wav 6 && wc -c < /tmp/busy.wav"),
            )
            .expect("enqueue");
        assert!(
            c.wait_until(10_000, || recording(c)).await,
            "the shell records"
        );
        let from = mark(c);
        press_button(c, Button::Dictate).await;
        let toast = wait_model(c, from, "the refusal", |m| match m {
            Model::Toast(kind, text) => Some((*kind, text.clone())),
            _ => None,
        })
        .await;
        assert_eq!(toast, (ToastKind::Error, "The microphone is busy".into()));
        let result = wait_model(c, from, "the sheet says so", dictation_result).await;
        assert_eq!(result, Err(DictationFail::Other));
        assert!(c.wait_text("The microphone is busy", 5000).await);
        shot(c, "busy");
        press(c, T.cancel).await;
        // a call begun now gets its line, and the microphone when the bot is done with it
        let (from, log) = (mark(c), log_mark());
        press(c, T.chat_call).await;
        wait_model(c, from, "the line", call_phase(CallPhase::Listening)).await;
        assert_eq!(
            c.world.mic.borrow().opens,
            opens + 1,
            "the capture is still the shell's"
        );
        let record = lab.done(&rec).await;
        assert_eq!(record.exit_code, Some(0), "{record:?}");
        // (`rec` names the file and its size; `wc` prints the number)
        let bytes: usize = record
            .stdout
            .lines()
            .last()
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or_else(|| panic!("a size: {:?}", record.stdout));
        assert_eq!(bytes, 44 + 2 * 16_000 * 6, "six seconds, all of them");
        assert!(
            c.wait_until(10_000, || {
                let mic = c.world.mic.borrow();
                mic.active && mic.opens == opens + 2
            })
            .await,
            "now the call has the microphone"
        );
        press(c, T.call_hangup).await;
        wait_logged(c, log, "chat: call ended").await;
        wait_logged(c, log, "ui: route Chat").await;
        devices_released(c).await;

        // ---- and with the microphone free, dictation just works
        script_stt(&lab, "Free again");
        c.world.mic_play(&utterance(16_000, 300, 1000, 13));
        let from = start_recording(c, Button::Dictate).await;
        let result = wait_model(c, from, "a text", dictation_result).await;
        assert_eq!(result, Ok("Free again".into()));
        assert!(c.wait_text("Free again", 5000).await);
        press(c, T.cancel).await;
        assert!(c.wait_text(T.chat_dictate, 5000).await);
        assert!(lab.fake.sent_messages().is_empty(), "nothing was sent");
        never_both_open(&c.world.audio_log.borrow());
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 4: calls

/// Keep audio for a listen (only with `CLOUD_SHOTS=<dir>`): raw 16-bit samples.
fn dump(name: &str, samples: &[i16]) {
    if let Some(dir) = std::env::var_os("CLOUD_SHOTS") {
        let test = std::thread::current().name().unwrap_or("test").to_string();
        let dir = std::path::Path::new(&dir).join(test);
        let _ = std::fs::create_dir_all(&dir);
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let _ = std::fs::write(dir.join(format!("{name}.s16")), bytes);
    }
}

/// What the call test brings out of the station for the comparisons that take a while.
struct CallAudio {
    /// The two things the user said (16 kHz) and where in the microphone's stream they began
    /// (samples since the call's first capture).
    said: [(Vec<i16>, usize); 2],
    /// What the emulator's voice socket received (24 kHz).
    uplink: Vec<i16>,
    /// The speaker's first stream of the call: rate and samples.
    played: (u32, Vec<i16>),
}

#[test]
fn a_call_in_turns_with_an_interruption_and_a_hang_up() {
    let lab = lab(stationsim::boards::CORE2_V13);
    let audio = lab
        .go(async |c| {
            to_chat(&lab, c, "Grok").await;
            lab.fake
                .script_voice(turn("How is the weather?", "Sunny, five degrees.", 2000));
            lab.fake.script_voice(turn(
                "Tell me more",
                "A long story about the weather of the week.",
                8000,
            ));
            let streams_before = c.world.speaker.borrow().played.len();
            let heard_before = c.world.mic.borrow().delivered;

            // ---- the line: connecting (the backend takes four seconds over it), then the
            // user's turn with the microphone open
            lab.fake
                .add_fault_json(json!({"target": "MintSandVoiceCallSecret", "times": 1,
                    "delay_ms": 4000, "action": "pass"}))
                .expect("a fault rule");
            let (from, log) = (mark(c), log_mark());
            press(c, T.chat_call).await;
            wait_logged(c, log, "ui: route Call").await;
            wait_logged(c, log, "chat: call began").await;
            assert!(c.wait_text(T.call_connecting, 5000).await);
            // the audio devices are the call's from now on, before it has opened either
            // (the request arrives some two seconds late: the call's slow request holds the
            // one connection of the unary calls until the second one is opened)
            let early = lab.sh("tone 440 100").await;
            assert_ne!(early.exit_code, Some(0), "{early:?}");
            assert!(early.stderr.contains("busy"), "{early:?}");
            wait_model(c, from, "the line", call_phase(CallPhase::Listening)).await;
            let refused = position(c, from, |m| {
                matches!(m, Model::Remote(uimodel::RemoteActivity::Exec(cmd)) if cmd == "tone 440 100")
            });
            assert!(
                refused.is_some()
                    && refused
                        < position(c, from, |m| call_phase(CallPhase::Listening)(m).is_some()),
                "that was while the call was still dialling"
            );
            assert!(
                position(c, from, |m| call_phase(CallPhase::Connecting)(m).is_some())
                    < position(c, from, |m| call_phase(CallPhase::Listening)(m).is_some())
            );
            assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
            assert_eq!(c.world.mic.borrow().rate, 16_000, "what the board has");
            assert!(c.wait_text(T.call_listening, 5000).await);
            shot(c, "call-listening");

            // ---- during the call the bot cannot have the audio devices; the rest of the
            // computer works, and the call's capture goes on
            let opens = c.world.mic.borrow().opens;
            let rec = lab.sh("rec /tmp/during.wav 1").await;
            assert_ne!(rec.exit_code, Some(0), "{rec:?}");
            assert!(
                format!("{}{}", rec.stdout, rec.stderr)
                    .to_lowercase()
                    .contains("busy"),
                "{rec:?}"
            );
            let tone = lab.sh("tone 440 100").await;
            assert_ne!(tone.exit_code, Some(0), "{tone:?}");
            assert!(tone.stderr.contains("busy"), "{tone:?}");
            assert_eq!(lab.ok("echo in a call").await, "in a call\n");
            {
                let mic = c.world.mic.borrow();
                assert!(mic.active && mic.opens == opens);
            }
            assert_eq!(c.world.speaker.borrow().played.len(), streams_before);

            // ---- first turn: the user speaks, the bot answers through the speaker
            let first = utterance(16_000, 300, 900, 3);
            let first_at = (c.world.mic.borrow().delivered - heard_before) as usize;
            c.world.mic_play(&first);
            wait_model(c, from, "the bot's turn", call_phase(CallPhase::Speaking)).await;
            assert!(position(c, from, |m| call_phase(CallPhase::Thinking)(m).is_some()).is_some());
            wait_model(
                c,
                from,
                "what the user said",
                caption(Speaker::User, "How is the weather?"),
            )
            .await;
            assert!(
                c.wait_until(10_000, || c.world.speaker.borrow().active)
                    .await
            );
            assert!(!c.world.mic.borrow().active, "never both");
            wait_model(
                c,
                from,
                "what the bot says",
                caption(Speaker::Bot, "Sunny, five degrees."),
            )
            .await;
            assert!(c.wait_text(T.call_speaking, 5000).await);
            assert!(c.wait_text("Sunny, five degrees.", 5000).await);
            shot(c, "call-speaking");

            // ---- played out: the user's turn again
            let from = mark(c);
            wait_model(c, from, "the user's turn", call_phase(CallPhase::Listening)).await;
            assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
            assert!(!c.world.speaker.borrow().active);
            let played = {
                let speaker = c.world.speaker.borrow();
                assert_eq!(speaker.played.len(), streams_before + 1);
                let (rate, _, samples) = speaker.played.last().unwrap();
                (*rate, samples.clone())
            };
            let status: Vec<AudioState> = c
                .models()
                .iter()
                .filter_map(|m| match m {
                    Model::Status(s) => Some(s.audio),
                    _ => None,
                })
                .collect();
            assert!(status.contains(&AudioState::Playing), "{status:?}");

            // ---- second turn: a long answer, cut short by a tap
            let second = utterance(16_000, 300, 800, 5);
            let second_at = (c.world.mic.borrow().delivered - heard_before) as usize;
            c.world.mic_play(&second);
            wait_model(
                c,
                from,
                "the second answer",
                call_phase(CallPhase::Speaking),
            )
            .await;
            let playing = || {
                let speaker = c.world.speaker.borrow();
                match speaker.played.last() {
                    Some((rate, _, samples)) if speaker.active => {
                        Some((samples.len(), *rate as usize))
                    }
                    _ => None,
                }
            };
            assert!(
                c.wait_until(10_000, || playing().is_some_and(|(n, rate)| n >= rate / 2))
                    .await,
                "the long answer plays"
            );
            assert!(c.wait_text(T.call_interrupt, 5000).await, "the hint");
            let (before, rate) = playing().expect("still playing");
            let from = mark(c);
            press(c, T.call_speaking).await;
            wait_model(c, from, "the turn back", call_phase(CallPhase::Listening)).await;
            assert_eq!(actions_since(c, from), [Action::CallInterrupt]);
            assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
            let cut = c.world.speaker.borrow().played.last().unwrap().2.len() - before;
            assert!(
                cut < rate,
                "the speaker stopped at the tap ({cut} more samples)"
            );
            assert_eq!(lab.ok("echo still in a call").await, "still in a call\n");

            // ---- hang up: back in the chat, which shows the call
            let (from, log) = (mark(c), log_mark());
            press(c, T.call_hangup).await;
            wait_logged(c, log, "ui: route Chat").await;
            wait_model(
                c,
                from,
                "the end",
                call_phase(CallPhase::Ended(CallEnd::Normal)),
            )
            .await;
            wait_logged(c, log, "chat: call ended").await;
            devices_released(c).await;
            let call_row = wait_model(c, from, "the call's row", |m| match m {
                Model::Chat(ChatUpdate::Upsert(row)) if row.kind == RowKind::Call => {
                    Some(row.text.clone())
                }
                _ => None,
            })
            .await;
            assert!(call_row.starts_with("Voice chat"), "{call_row:?}");
            assert!(c.wait_text("Voice chat", 8000).await);
            shot(c, "after-the-call");
            assert_eq!(texts(c, &[RowKind::Call]).len(), 1, "one row for the call");

            // ---- the bot has the audio devices again, and the chat is alive
            lab.ok("tone 880 200").await;
            {
                let speaker = c.world.speaker.borrow();
                let (rate, _, samples) = speaker.played.last().unwrap();
                assert_eq!(*rate, 16_000);
                assert!((3000..=3400).contains(&samples.len()), "{}", samples.len());
            }
            let size = lab
                .ok("rec /tmp/after.wav 1 && wc -c < /tmp/after.wav")
                .await;
            let bytes: Option<usize> = size.lines().last().and_then(|n| n.trim().parse().ok());
            assert_eq!(bytes, Some(44 + 2 * 16_000), "one second: {size:?}");
            devices_released(c).await;
            let from = mark(c);
            say(&lab, MAIN, "Have a nice day");
            wait_model(
                c,
                from,
                "a message after the call",
                row(RowKind::Bot, "Have a nice day"),
            )
            .await;

            // ---- the drivers: one device at a time, all the way through
            let log = c.world.audio_log.borrow().clone();
            never_both_open(&log);
            assert!(!c.world.speaker.borrow().overlapped_mic);
            let opens = |want: AudioEvent| log.iter().filter(|e| **e == want).count();
            assert!(
                opens(AudioEvent::MicOpen(16_000)) >= 4,
                "three turns and the shell's recording: {log:?}"
            );
            assert_eq!(opens(AudioEvent::SpeakerOpen(played.0)), 2, "{log:?}");
            assert_eq!(
                opens(AudioEvent::SpeakerOpen(16_000)),
                1,
                "the tone: {log:?}"
            );

            // ---- what the emulator saw: the desktop's app-run sequence
            let mints = lab.fake.voice_mints();
            assert_eq!(mints.len(), 1, "{mints:?}");
            assert_eq!(lab.fake.log_of("VoiceCallHarnessSession").len(), 1);
            let call = lab.fake.calls().pop().expect("a call");
            assert_eq!(call.turns, 2);
            assert!(
                call.client_events
                    .iter()
                    .any(|e| e["type"] == "response.cancel"),
                "the tap cancelled the reply"
            );
            assert_eq!(call.truncations.len(), 1, "{:?}", call.truncations);
            assert_eq!(
                (call.close_code, call.closed_by.as_deref()),
                (Some(1000), Some("client"))
            );
            let records = lab.fake.voice_records();
            assert_eq!(records.len(), 1, "{records:?}");
            assert_eq!(records[0]["record"]["ending"], "hung-up");
            let farewell = lab.fake.voice_tool_calls().pop().expect("the farewell");
            assert_eq!(farewell["ended"], "caller");
            let received = lab
                .fake
                .recordings()
                .into_iter()
                .rev()
                .find(|r| r.source == "voice_call")
                .expect("the call's audio");
            assert_eq!(received.sample_rate, 16_000, "the call's rate on the wire");
            CallAudio {
                said: [(first, first_at), (second, second_at)],
                uplink: bytes_to_samples(&received.pcm),
                played,
            }
        })
        .unwrap();
    lab.no_violations();

    // (the station is off: these take their time)
    // What the user said reached the voice socket: 16 kHz from the microphone, 16 kHz on the
    // wire as well (`grokvoice::call::uplink_rate`), where it was said (give or take what was
    // in flight when a turn changed).
    for (i, (clip, at)) in audio.said.iter().enumerate() {
        let speech = clip.iter().position(|&s| s != 0).unwrap();
        let want = clip[speech..].to_vec();
        let similarity = found_near(&want, &audio.uplink, at + speech, 8_000);
        assert!(
            similarity > 0.9,
            "utterance {i} at the voice socket: {similarity}"
        );
    }
    // What the bot said came out of the speaker: the emulator's reply, at the speaker's rate.
    let (rate, played) = audio.played;
    dump("played", &played);
    dump("uplink", &audio.uplink);
    assert!(stationsim::boards::CORE2_V13.audio.speaker_rates.contains(&rate));
    let reply = resample(&beeps(24_000, 2000), 24_000, rate);
    let second = rate as usize;
    // (the speaker is opened when the answer begins and is fed silence while the playout
    // collects its first second: what was played starts with that much quiet)
    let quiet = played.iter().position(|&s| s != 0).unwrap_or(0);
    assert!(
        quiet <= second * 12 / 10,
        "{quiet} samples of silence first"
    );
    let played = &played[quiet..];
    assert!(
        played.len() * 100 >= reply.len() * 95 && played.len() <= reply.len() + second * 5 / 100,
        "{} samples played of a reply of {}",
        played.len(),
        reply.len()
    );
    // The whole first second, from the first sample: no dropout after the start (there was
    // one of a few milliseconds while the playout started with less audio in hand than the
    // speaker path takes at once; the correlation was 0.73 then).
    let (similarity, _) = correlation(&reply[..second], played, second / 20);
    assert!(
        similarity > 0.95,
        "the speaker played the bot's audio: {similarity}"
    );
}

/// The paper board: a full-duplex call with two keys. The microphone and the speaker stay
/// open for the whole call; the mock microphone hears the speaker (`stationsim::EchoPath`), and the
/// audio task's echo control keeps the bot's voice out of what is sent: the bot is never
/// interrupted by itself. The microphone runs at 16 kHz like the Core2's (the board resamples
/// at the edge), and so does the uplink.
#[test]
fn a_full_duplex_call_with_two_keys_on_paper() {
    let lab = lab(stationsim::boards::EPAPER_1IN54_V2);
    let (said, at, uplink, played) = lab
        .go(async |c| {
            to_chat(&lab, c, "Grok").await;
            lab.fake
                .script_voice(turn("Is it raining?", "No, it is dry.", 3000));
            let heard_before = c.world.mic.borrow().delivered;
            let audio_from = c.world.audio_log.borrow().len();
            let (from, log) = (mark(c), log_mark());
            press_button(c, Button::Call).await;
            wait_logged(c, log, "ui: route Call").await;
            wait_model(c, from, "the line", call_phase(CallPhase::Listening)).await;
            assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
            assert_eq!(c.world.mic.borrow().rate, 16_000, "the uplink's rate");
            // (a full-duplex call: the user's turn is live at once)
            assert!(c.wait_text("Your turn", 8000).await);
            shot(c, "call-listening");
            // the user speaks (a 16 kHz clip in the air)
            let said = utterance(16_000, 300, 900, 9);
            let at = (c.world.mic.borrow().delivered - heard_before) as usize;
            c.world.mic_play(&said);
            wait_model(c, from, "the bot's turn", call_phase(CallPhase::Speaking)).await;
            wait_model(
                c,
                from,
                "what the user said",
                caption(Speaker::User, "Is it raining?"),
            )
            .await;
            assert!(
                c.wait_until(10_000, || c.world.speaker.borrow().active)
                    .await
            );
            assert!(
                c.world.mic.borrow().active,
                "the microphone stays open while the bot speaks"
            );
            wait_model(
                c,
                from,
                "what the bot says",
                caption(Speaker::Bot, "No, it is dry."),
            )
            .await;
            shot(c, "call-speaking");
            let from = mark(c);
            wait_model(c, from, "the user's turn", call_phase(CallPhase::Listening)).await;
            // the bot's words stay on the glass (at most one caption change per 3 s, and one
            // at the end of its turn)
            assert!(c.wait_text("it is dry.", 8000).await, "the caption");
            assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
            let played = {
                let speaker = c.world.speaker.borrow();
                let (rate, _, samples) = speaker.played.last().unwrap();
                (*rate, samples.clone())
            };
            // hang up: BOOT twice (back to the chat the call started from)
            let (from, log) = (mark(c), log_mark());
            c.double(Key::A).await;
            wait_logged(c, log, "ui: route Chat").await;
            wait_model(
                c,
                from,
                "the end",
                call_phase(CallPhase::Ended(CallEnd::Normal)),
            )
            .await;
            wait_logged(c, log, "chat: call ended").await;
            devices_released(c).await;
            wait_model(c, from, "the call's row", |m| {
                matches!(m, Model::Chat(ChatUpdate::Upsert(row)) if row.kind == RowKind::Call)
                    .then_some(())
            })
            .await;
            {
                use AudioEvent::*;
                // (the call's, between the "Hey Grok" listener's close and its next open)
                let log = &c.world.audio_log.borrow()[audio_from..];
                let call = log
                    .strip_prefix(&[MicClose])
                    .and_then(|l| l.strip_suffix(&[MicOpen(16_000)]))
                    .unwrap_or_else(|| panic!("the listener gives way and returns: {log:?}"));
                let opens = |e: AudioEvent| call.iter().filter(|x| **x == e).count();
                assert_eq!(
                    (opens(MicOpen(16_000)), opens(SpeakerOpen(24_000))),
                    (1, 1),
                    "both held for the whole call: {log:?}"
                );
                assert!(!log.iter().any(|e| matches!(e, MicRefused | SpeakerRefused)));
            }
            let call = lab.fake.calls().pop().expect("a call");
            assert_eq!(
                (call.turns, call.close_code, call.closed_by.as_deref()),
                (1, Some(1000), Some("client"))
            );
            // the bot's echo never reached the server: not interrupted, not cut
            assert_eq!(call.interruptions, 0, "the bot interrupted itself");
            assert!(call.truncations.is_empty(), "{:?}", call.truncations);
            let received = lab
                .fake
                .recordings()
                .into_iter()
                .rev()
                .find(|r| r.source == "voice_call")
                .expect("the call's audio");
            assert_eq!(received.sample_rate, 16_000);
            (said, at, bytes_to_samples(&received.pcm), played)
        })
        .unwrap();
    lab.no_violations();
    // 16 kHz from the microphone, 16 kHz on the wire
    let speech = said.iter().position(|&s| s != 0).unwrap();
    let want = said[speech..].to_vec();
    let similarity = found_near(&want, &uplink, at + speech, 8_000);
    assert!(
        similarity > 0.9,
        "the user at the voice socket: {similarity}"
    );
    let (rate, played) = played;
    assert_eq!(rate, 24_000);
    let reply = beeps(24_000, 3000);
    // (the answer starts when a second of it is there: up to that much quiet comes first)
    let (similarity, _) = correlation(&reply[6000..30_000], &played[6000..], 30_000);
    assert!(similarity > 0.95, "the bot at the speaker: {similarity}");
}

/// Production does not pace a reply: 3.5 s of audio came in 0.27 s, in events of up to 41 kB
/// (live, 2026-12), and a long answer comes the same way. The station's playout buffer holds
/// six seconds; beyond that the call stops reading the socket until the speaker has made
/// room (TCP holds the rest back at the server). A minute of speech sent at once is played
/// whole, in order and without a hole; the station stays usable meanwhile; a tap ends a long
/// answer at once and the next turn works as soon as the rest of the old answer has been
/// read and thrown away. The prompt is of production's size (a 30 kB `session.update`).
#[test]
fn a_minute_long_answer_sent_at_once_is_played_whole_and_a_tap_cuts_the_next() {
    const LONG_MS: u32 = 60_000;
    let lab = lab_with(
        stationsim::boards::CORE2_V13,
        json!({"voice_pace": 1000.0, "voice_delta_ms": 640, "voice_instructions_bytes": 22_000}),
    );
    let (played, cut_after, drained_in) = lab
        .go(async |c| {
            to_chat(&lab, c, "Grok").await;
            lab.fake
                .script_voice(turn("Tell me everything", "A very long answer.", LONG_MS));
            lab.fake
                .script_voice(turn("And again", "Another long answer.", 30_000));
            lab.fake
                .script_voice(turn("Thanks", "You are welcome.", 1500));
            let streams_before = c.world.speaker.borrow().played.len();
            let (from, log) = (mark(c), log_mark());
            press(c, T.chat_call).await;
            wait_logged(c, log, "ui: route Call").await;
            wait_model(c, from, "the line", call_phase(CallPhase::Listening)).await;
            assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
            // the prompt went out in one piece
            let session = lab.fake.calls().pop().expect("a call").session;
            let prompt = session["instructions"].as_str().unwrap_or_default().len();
            assert!(prompt >= 22_000, "a prompt of {prompt} bytes");

            // ---- the long answer
            c.world.mic_play(&utterance(16_000, 300, 900, 3));
            let from = mark(c);
            wait_model(c, from, "the bot's turn", call_phase(CallPhase::Speaking)).await;
            let started = std::time::Instant::now();
            // everything has left the server long before it has been heard
            assert!(
                c.wait_until(15_000, || {
                    lab.fake
                        .calls()
                        .pop()
                        .is_some_and(|call| call.audio_out_ms >= 6000)
                })
                .await
            );
            // the station is alive while the socket is held back
            assert_eq!(
                lab.ok("echo during the answer").await,
                "during the answer\n"
            );
            assert!(c.wait_text(T.call_speaking, 5000).await);
            assert!(
                c.wait_until(LONG_MS as u64 + 20_000, || {
                    position(c, from, |m| call_phase(CallPhase::Listening)(m).is_some()).is_some()
                })
                .await,
                "the answer ends"
            );
            let took = started.elapsed().as_secs_f64();
            assert!(
                (LONG_MS as f64 / 1000.0 - 1.0..LONG_MS as f64 / 1000.0 + 8.0).contains(&took),
                "a minute of speech took {took:.1} s"
            );
            assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
            let played = {
                let speaker = c.world.speaker.borrow();
                assert_eq!(speaker.played.len(), streams_before + 1, "one stream");
                let (rate, _, samples) = speaker.played.last().unwrap();
                (*rate, samples.clone())
            };
            let sent = lab.fake.calls().pop().expect("a call").audio_out_ms;
            assert_eq!(sent, LONG_MS as u64, "the emulator sent all of it");

            // ---- the next long answer, cut by a tap after two seconds
            c.world.mic_play(&utterance(16_000, 300, 800, 5));
            let from = mark(c);
            wait_model(
                c,
                from,
                "the second answer",
                call_phase(CallPhase::Speaking),
            )
            .await;
            let playing = || {
                let speaker = c.world.speaker.borrow();
                match speaker.played.last() {
                    Some((rate, _, samples)) if speaker.active => {
                        Some((samples.len(), *rate as usize))
                    }
                    _ => None,
                }
            };
            assert!(
                c.wait_until(10_000, || playing().is_some_and(|(n, rate)| n >= 2 * rate))
                    .await
            );
            let (before, rate) = playing().expect("still playing");
            let from = mark(c);
            let tapped = std::time::Instant::now();
            press(c, T.call_speaking).await;
            wait_model(c, from, "the turn back", call_phase(CallPhase::Listening)).await;
            assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
            let cut_after = c.world.speaker.borrow().played.last().unwrap().2.len() - before;
            assert!(
                cut_after < rate,
                "the speaker stopped at the tap ({cut_after} samples)"
            );
            let back = tapped.elapsed().as_secs_f64();
            assert!(back < 2.0, "the microphone was back after {back:.2} s");

            // ---- and the call goes on: the third turn is answered
            c.world.mic_play(&utterance(16_000, 300, 800, 7));
            let from = mark(c);
            wait_model(c, from, "the third answer", call_phase(CallPhase::Speaking)).await;
            wait_model(
                c,
                from,
                "what the bot says",
                caption(Speaker::Bot, "You are welcome."),
            )
            .await;
            let drained_in = tapped.elapsed().as_secs_f64();
            let from = mark(c);
            wait_model(c, from, "the user's turn", call_phase(CallPhase::Listening)).await;
            // only the new answer was heard after the cut: nothing of the 28 s thrown away
            {
                let speaker = c.world.speaker.borrow();
                let (_, _, third) = speaker.played.last().unwrap();
                assert!(
                    third.len() < 3 * rate,
                    "the third answer is 1.5 s, {} samples were played",
                    third.len()
                );
            }

            let (from, log) = (mark(c), log_mark());
            press(c, T.call_hangup).await;
            wait_model(
                c,
                from,
                "the end",
                call_phase(CallPhase::Ended(CallEnd::Normal)),
            )
            .await;
            wait_logged(c, log, "chat: call ended").await;
            devices_released(c).await;
            never_both_open(&c.world.audio_log.borrow());
            let call = lab.fake.calls().pop().expect("a call");
            assert_eq!(call.turns, 3);
            assert_eq!(
                (call.close_code, call.closed_by.as_deref()),
                (Some(1000), Some("client"))
            );
            (played, cut_after, drained_in)
        })
        .unwrap();
    lab.no_violations();
    println!(
        "burst: tap → speaker silent within {cut_after} samples; third answer {drained_in:.2} s \
         after the tap"
    );

    // Every sample of the minute, in order: the speaker runs at the wire's rate on this
    // board, so what was played is the reply itself after the start's silence.
    let (rate, played) = played;
    assert_eq!(rate, 24_000);
    dump("burst-played", &played);
    let reply = beeps(24_000, LONG_MS);
    // (the speaker may be fed silence first, while the playout collects its first 200 ms)
    let offset = (0..=9600)
        .find(|&lag| played[lag + 24_000..lag + 48_000] == reply[24_000..48_000])
        .expect("the reply's second second, sample for sample, within 0.4 s of the start");
    let body = &played[offset..];
    assert!(
        body.len() + 480 >= reply.len() && body.len() <= reply.len() + 2400,
        "{} samples played of a reply of {}",
        body.len(),
        reply.len()
    );
    let n = body.len().min(reply.len());
    // (the first and the last 100 ms may be shaped by the playout's fades)
    let wrong = (2400..n - 2400).filter(|&i| body[i] != reply[i]).count();
    assert_eq!(wrong, 0, "samples that differ from the reply (of {n})");
}

/// The emulator suite's second turn: a nine-second answer sent at four times real time (so
/// it has just arrived whole, three seconds of it still behind the full playout buffer) is
/// cut by a tap two seconds in; the microphone is back and the next turn works.
#[test]
fn an_answer_that_has_just_arrived_is_cut_by_a_tap() {
    let lab = lab_with(stationsim::boards::CORE2_V13, json!({"voice_pace": 4.0}));
    lab.go(async |c| {
        to_chat(&lab, c, "Grok").await;
        lab.fake.script_voice(turn(
            "And tomorrow?",
            "Tomorrow it rains all day long.",
            9000,
        ));
        lab.fake
            .script_voice(turn("Thanks", "You are welcome.", 1500));
        let (from, log) = (mark(c), log_mark());
        press(c, T.chat_call).await;
        wait_logged(c, log, "ui: route Call").await;
        wait_model(c, from, "the line", call_phase(CallPhase::Listening)).await;
        assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
        c.world.mic_play(&utterance(16_000, 300, 900, 3));
        let from = mark(c);
        wait_model(c, from, "the answer", call_phase(CallPhase::Speaking)).await;
        c.sleep(1500).await;
        assert_eq!(lab.ok("echo hi").await, "hi\n");
        let from = mark(c);
        press(c, T.call_speaking).await;
        assert_eq!(actions_since(c, from), [Action::CallInterrupt]);
        wait_model(c, from, "the turn back", call_phase(CallPhase::Listening)).await;
        assert!(
            c.wait_until(3000, || c.world.mic.borrow().active).await,
            "the microphone is back"
        );
        c.world.mic_play(&utterance(16_000, 300, 800, 7));
        let from = mark(c);
        wait_model(c, from, "the next answer", call_phase(CallPhase::Speaking)).await;
        let from = mark(c);
        wait_model(c, from, "the user's turn", call_phase(CallPhase::Listening)).await;
        press(c, T.call_hangup).await;
        wait_logged(c, log, "chat: call ended").await;
        devices_released(c).await;
    })
    .unwrap();
    lab.no_violations();
}

/// A refused call, a voice socket that drops, WiFi that goes away: the call ends, the
/// devices are free, the station goes on.
#[test]
fn calls_that_fail_leave_the_station_usable() {
    let lab = lab(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        to_chat(&lab, c, "Grok").await;

        // ---- the backend refuses the call
        lab.fake
            .inner
            .st()
            .voice
            .mint_refusals
            .push_back("rejected_429".into());
        let (from, log) = (mark(c), log_mark());
        press(c, T.chat_call).await;
        wait_model(
            c,
            from,
            "the refusal",
            call_phase(CallPhase::Ended(CallEnd::Refused)),
        )
        .await;
        assert!(c.wait_text(T.call_end_refused, 5000).await);
        shot(c, "refused");
        // (the call screen leaves by itself)
        wait_logged(c, log, "ui: route Chat").await;
        assert!(lab.fake.calls().is_empty(), "nothing was dialled");
        devices_released(c).await;
        lab.ok("tone 500 100").await;

        // ---- the voice socket is cut while the bot speaks
        lab.fake
            .script_voice(turn("Hello", "I am listening, and for long.", 6000));
        let (from, log) = (mark(c), log_mark());
        press(c, T.chat_call).await;
        wait_model(c, from, "the line", call_phase(CallPhase::Listening)).await;
        assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
        c.world.mic_play(&utterance(16_000, 300, 700, 41));
        wait_model(c, from, "the bot speaks", call_phase(CallPhase::Speaking)).await;
        assert!(
            c.wait_until(10_000, || c.world.speaker.borrow().active)
                .await
        );
        lab.on(|f| f.call_command(None, CallCommand::Drop))
            .expect("a live call");
        wait_model(
            c,
            from,
            "the loss",
            call_phase(CallPhase::Ended(CallEnd::Lost)),
        )
        .await;
        assert!(c.wait_text(T.call_end_lost, 5000).await);
        shot(c, "lost");
        devices_released(c).await;
        wait_logged(c, log, "chat: call ended").await;
        wait_logged(c, log, "ui: route Chat").await;
        assert_eq!(
            lab.fake.voice_records().last().unwrap()["record"]["ending"],
            "disconnected"
        );
        lab.ok("rec /tmp/after-drop.wav 1").await;
        devices_released(c).await;
        let from = mark(c);
        say(&lab, MAIN, "Did we get cut off?");
        wait_model(
            c,
            from,
            "the chat goes on",
            row(RowKind::Bot, "Did we get cut off?"),
        )
        .await;

        // ---- WiFi goes away in the middle of a call
        let (from, log) = (mark(c), log_mark());
        press(c, T.chat_call).await;
        wait_model(c, from, "the line", call_phase(CallPhase::Listening)).await;
        assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
        lab.offline.set(true);
        c.world.set_ap_visible("Lab", false);
        wait_model(
            c,
            from,
            "the loss",
            call_phase(CallPhase::Ended(CallEnd::Lost)),
        )
        .await;
        devices_released(c).await;
        wait_logged(c, log, "chat: call ended").await;
        wait_logged(c, log, "ui: route Chat").await;
        wait_model(c, from, "no WiFi in the status bar", |m| {
            matches!(m, Model::Status(s) if s.wifi == WifiLevel::Off).then_some(())
        })
        .await;
        assert!(
            c.wait_until(5000, || lab.fake.calls().iter().all(|call| !call.open))
                .await,
            "no voice socket stays open"
        );

        // ---- and comes back: the computer, the chat and calls work again
        let (from, log) = (mark(c), log_mark());
        lab.offline.set(false);
        c.world.set_ap_visible("Lab", true);
        wait_logged(c, log, "cloud: online as a computer").await;
        lab.ok("tone 660 100").await;
        wait_logged(c, log, "chat: backend reachable: true").await;
        let _ = from;
        let from = mark(c);
        say(&lab, MAIN, "Welcome back");
        wait_model(
            c,
            from,
            "a live row again",
            row(RowKind::Bot, "Welcome back"),
        )
        .await;
        c.settle(3000).await;
        let (from, log) = (mark(c), log_mark());
        press(c, T.chat_call).await;
        wait_model(c, from, "a line again", call_phase(CallPhase::Listening)).await;
        assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
        press(c, T.call_hangup).await;
        wait_model(
            c,
            from,
            "the end",
            call_phase(CallPhase::Ended(CallEnd::Normal)),
        )
        .await;
        wait_logged(c, log, "chat: call ended").await;
        devices_released(c).await;
        lab.ok("tone 700 100").await;
        never_both_open(&c.world.audio_log.borrow());
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 5: sign-out, a new sign-in, a revoked session

/// Settings → Account → Sign out, confirmed.
async fn sign_out(c: &Ctl<'_>) {
    let log = log_mark();
    open_settings(c).await;
    c.settle(2000).await;
    press(c, T.set_account).await;
    assert!(c.wait_text(T.set_sign_out, 5000).await);
    c.settle(2000).await;
    press(c, T.set_sign_out).await;
    c.settle(2000).await;
    tap_last(c, T.set_sign_out).await;
    wait_logged(c, log, "cloud: signed out").await;
    wait_logged(c, log, "ui: route SignIn").await;
}

#[test]
fn sign_out_forgets_the_bots_and_the_next_sign_in_loads_them_anew() {
    let lab = lab(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        to_chat(&lab, c, "Research").await;
        let from = mark(c);
        say(&lab, RESEARCH, "Before the sign-out");
        wait_model(
            c,
            from,
            "a live row",
            row(RowKind::Bot, "Before the sign-out"),
        )
        .await;
        assert!(watchers(&lab) >= 1, "the chat is watched");
        assert!(
            c.wait_until(10_000, || lab.fake.log_of("SetGrokBotAgentClientState").len() >= 2)
                .await,
            "the reply is marked read"
        );
        let log = log_mark();
        back(c).await;
        wait_logged(c, log, "ui: route Bots").await;
        back(c).await;
        wait_logged(c, log, "ui: route Home").await;
        assert!(c.wait_until(10_000, || home_unread(c) == Some(1)).await);

        // ---- sign out: nothing of the account is left
        let signed_out = mark(c);
        sign_out(c).await;
        assert!(
            c.wait_until(10_000, || watchers(&lab) == 0).await,
            "nothing is watched any more: {}",
            watchers(&lab)
        );
        assert!(
            c.wait_until(10_000, || home_unread(c) == Some(0)).await,
            "no unread count of nobody's bots: {:?}",
            home_unread(c)
        );
        // the account's bots change meanwhile (somebody else's could not be told apart by
        // the emulator, which has one user)
        let now = now_ms();
        seed(
            &lab,
            json!({
                "reset": true, "main_agent_id": MAIN,
                "agents": [
                    {"agent_id": "bot_new", "name": "Newcomer", "title": "Fresh", "avatar_shape": "gem", "avatar_color": "lemon",
                     "unread_count": 2, "last_message_preview": "Hello there", "last_activity_at_ms": now - MIN,
                     "rows": [bot(now - 2 * MIN, "Hello"), bot(now - MIN, "Hello there")]},
                    {"agent_id": MAIN, "name": "Grok", "title": "Your main bot", "role": "main",
                     "avatar_shape": "blob", "avatar_color": "violet",
                     "last_message_preview": "Fresh start", "last_activity_at_ms": now - HOUR,
                     "rows": [bot(now - HOUR, "Fresh start")]},
                ],
            }),
        );
        let requests = chat_requests(&lab).len();
        c.sleep(1500).await;
        assert_eq!(
            chat_requests(&lab).len(),
            requests,
            "signed out: the conversations ask for nothing"
        );

        // ---- the same user signs in again; the server is slow with the list this time
        lab.fake
            .add_fault_json(
                json!({"target": "ListGrokBotAgents", "delay_ms": 2500, "action": "pass"}),
            )
            .expect("a fault rule");
        lab.sign_in(c, false).await;
        // the list before it has arrived: no row of before the sign-out
        let log = log_mark();
        c.key(Key::A, 80).await;
        wait_logged(c, log, "ui: route Bots").await;
        c.settle(1000).await;
        shot(c, "bots-loading");
        assert!(
            bots(c).is_empty(),
            "the list has not arrived yet: {:?}",
            bots(c)
        );
        for stale in NAMES {
            assert!(!c.sees(stale), "{stale:?} of before the sign-out is shown");
        }
        lab.fake.clear_faults();
        back(c).await;
        wait_logged(c, log, "ui: route Home").await;
        lab.machine().await;
        assert!(
            c.wait_until(15_000, || home_unread(c) == Some(2)).await,
            "{:?}",
            home_unread(c)
        );
        let list = open_bots(c).await;
        assert_eq!(names(&list), ["Grok", "Newcomer"]);
        assert_eq!(list[1].unread, 2);
        assert!(c.sees("Newcomer") && c.sees("Hello there"));
        assert!(!c.sees("Research") && !c.sees("Housekeeper") && !c.sees("DevOps"));
        // no row of before on the way: nothing of the old account after the sign-out
        for m in models_since(c, signed_out) {
            match m {
                Model::Bots(Listing::Items(items)) => assert!(
                    items.iter().all(|b| ["Grok", "Newcomer"].contains(&b.name.as_str())),
                    "a stale list: {items:?}"
                ),
                Model::Home(home) => assert!(
                    [0, 2].contains(&home.unread),
                    "a stale unread count: {home:?}"
                ),
                Model::Chat(update) => panic!("a chat update of the old account: {update:?}"),
                _ => {}
            }
        }
        let (title, rows) = open_chat(c, "Newcomer").await;
        assert_eq!(title, "Newcomer");
        let got: Vec<&str> = rows
            .iter()
            .filter(|r| r.kind == RowKind::Bot)
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(got, ["Hello", "Hello there"]);
        assert!(c.sees("Hello there") && !c.sees("Before the sign-out"));
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn a_revoked_session_mid_chat_leads_back_to_sign_in() {
    let lab = lab(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        to_chat(&lab, c, "Grok").await;
        assert!(watchers(&lab) >= 1);

        // ---- the user signs the station out elsewhere while a chat is open: the next thing
        // the chat asks for (its watch has to dial again) finds out
        let (from, log) = (mark(c), log_mark());
        assert_eq!(lab.fake.revoke_sessions(), 1);
        lab.fake.expire_access_tokens();
        lab.on(|f| f.drop_transcript_watch(false));
        wait_logged(c, log, "cloud: session lost").await;
        wait_logged(c, log, "ui: route SignIn").await;
        assert!(
            !c.world.kv.borrow().map.contains_key("session"),
            "the dead tokens are not kept"
        );
        assert!(
            c.wait_until(10_000, || watchers(&lab) == 0).await,
            "the chat is closed"
        );
        // what the bot writes now is nobody's business on this station
        say(&lab, MAIN, "Anybody there?");
        c.sleep(1000).await;
        assert!(
            models_since(c, from)
                .iter()
                .all(|m| !matches!(m, Model::Chat(ChatUpdate::Upsert(_)))),
            "no row for a station nobody is signed in on"
        );

        // ---- signing in again: the bots load, the chat has what was missed
        let log = log_mark();
        lab.login_url(c).await;
        assert_eq!(lab.fake.approve_all(), 1);
        wait_logged(c, log, "cloud: signed in").await;
        wait_logged(c, log, "ui: route Home").await;
        lab.machine().await;
        let list = open_bots(c).await;
        assert_eq!(names(&list), NAMES);
        let (_, rows) = open_chat(c, "Grok").await;
        assert_eq!(rows.last().unwrap().text, "Anybody there?");
    })
    .unwrap();
    lab.no_violations();
}

/// The same while a call is on: the call ends with the session.
#[test]
fn a_revoked_session_ends_a_call() {
    let lab = lab(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        to_chat(&lab, c, "Grok").await;
        let (from, log) = (mark(c), log_mark());
        press(c, T.chat_call).await;
        wait_model(c, from, "the line", call_phase(CallPhase::Listening)).await;
        assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
        assert_eq!(lab.fake.revoke_sessions(), 1);
        lab.fake.expire_access_tokens();
        // (the conversations ask for nothing during a call: the computer channel finds out)
        assert_eq!(lab.fake.revoke_credentials("first"), Ok(1));
        wait_logged(c, log, "cloud: session lost").await;
        wait_logged(c, log, "ui: route SignIn").await;
        devices_released(c).await;
        wait_logged(c, log, "chat: call ended").await;
        assert!(
            c.wait_until(10_000, || lab.fake.calls().iter().all(|call| !call.open))
                .await,
            "the voice socket is closed"
        );
        assert!(c.wait_until(10_000, || watchers(&lab) == 0).await);

        // the audio devices are nobody's: after the next sign-in the bot may beep, and the
        // user may call
        let log = log_mark();
        lab.login_url(c).await;
        assert_eq!(lab.fake.approve_all(), 1);
        wait_logged(c, log, "ui: route Home").await;
        lab.machine().await;
        lab.ok("tone 880 100").await;
        open_bots(c).await;
        open_chat(c, "Grok").await;
        let (from, log) = (mark(c), log_mark());
        press(c, T.chat_call).await;
        wait_model(c, from, "a line again", call_phase(CallPhase::Listening)).await;
        assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
        press(c, T.call_hangup).await;
        wait_logged(c, log, "chat: call ended").await;
        devices_released(c).await;
        never_both_open(&c.world.audio_log.borrow());
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 6: offline

#[test]
fn wifi_drops_while_a_chat_is_open_and_comes_back() {
    let lab = lab(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        to_chat(&lab, c, "Grok").await;
        let from = mark(c);
        say(&lab, MAIN, "Still online");
        wait_model(c, from, "a live row", row(RowKind::Bot, "Still online")).await;

        // ---- the link goes away. (For a moment only the link: the host's sockets would
        // still work, so whatever the conversations asked for now would reach the emulator.)
        let (from, log) = (mark(c), log_mark());
        c.world.set_ap_visible("Lab", false);
        wait_logged(c, log, "chat: backend reachable: false").await;
        wait_model(c, from, "offline in the status bar", |m| {
            matches!(m, Model::Status(s) if s.wifi == WifiLevel::Off && s.cloud == CloudState::Offline)
                .then_some(())
        })
        .await;
        c.sleep(300).await;
        let asked = chat_requests(&lab).len();
        // leaving the chat and opening it again: the list from memory, the chat says why not
        back(c).await;
        wait_logged(c, log, "ui: route Bots").await;
        c.settle(3000).await;
        assert!(NAMES.iter().all(|n| c.sees(n)), "the list is still there");
        let from = mark(c);
        press(c, "Grok").await;
        wait_model(c, from, "the chat says offline", |m| {
            matches!(m, Model::Chat(ChatUpdate::Failed(LoadFail::Offline))).then_some(())
        })
        .await;
        assert!(c.wait_text(T.err_offline, 5000).await);
        shot(c, "offline");
        c.sleep(2000).await;
        let now = chat_requests(&lab);
        assert_eq!(
            now.len(),
            asked,
            "nothing is dialled while offline: {:?}",
            &now[asked..]
        );

        // ---- now really gone, sockets and all; the bot writes meanwhile
        lab.offline.set(true);
        say(&lab, MAIN, "While you were away, one");
        c.sleep(300).await;
        say(&lab, MAIN, "While you were away, two");
        c.sleep(1200).await;
        assert!(
            models_since(c, from)
                .iter()
                .all(|m| !matches!(m, Model::Chat(ChatUpdate::Upsert(_) | ChatUpdate::Open { .. }))),
            "nothing arrives without a network"
        );

        // ---- the link returns: the chat opens by itself with what was missed, once, in order
        let (from, log) = (mark(c), log_mark());
        lab.offline.set(false);
        c.world.set_ap_visible("Lab", true);
        wait_model(c, from, "the chat opens", chat_open).await;
        wait_logged(c, log, "chat: backend reachable: true").await;
        assert!(c.wait_text("While you were away, two", 8000).await);
        shot(c, "back-online");
        let from = mark(c);
        say(&lab, MAIN, "Welcome back");
        wait_model(c, from, "live again", row(RowKind::Bot, "Welcome back")).await;
        let rows = texts(c, &[RowKind::Bot]);
        assert_eq!(
            rows[rows.len() - 4..],
            [
                "Still online",
                "While you were away, one",
                "While you were away, two",
                "Welcome back"
            ]
        );
        assert_eq!(
            rows.iter()
                .filter(|t| t.starts_with("While you were away"))
                .count(),
            2,
            "each once"
        );
        wait_logged(c, log, "cloud: online as a computer").await;
        assert_eq!(lab.ok("echo back").await, "back\n");
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 7: a reboot with a session

#[test]
fn after_a_reboot_the_bots_load_without_a_sign_in() {
    let lab = lab(stationsim::boards::CORE2_V13);
    let rebooted = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        assert_eq!(names(&open_bots(c).await), NAMES);
        let log = log_mark();
        back(c).await;
        wait_logged(c, log, "ui: route Home").await;
        reboot(c).await;
    });
    assert_eq!(rebooted, Outcome::Exit(Exit::Reboot));

    lab.go(async |c| {
        let log = log_mark();
        wait_logged(c, log, "cloud: signed in").await;
        wait_logged(c, log, "ui: route Home").await;
        assert!(
            !logged(log, "signin: code ready") && !logged(log, "ui: route SignIn"),
            "nobody is asked to sign in"
        );
        assert_eq!(lab.fake.logins().len(), 1, "the one login of before");
        // the unread count arrives by itself, the list when asked for
        assert!(
            c.wait_until(15_000, || home_unread(c) == Some(4)).await,
            "{:?}",
            home_unread(c)
        );
        let list = open_bots(c).await;
        assert_eq!(names(&list), NAMES);
        let unread: Vec<u16> = list.iter().map(|b| b.unread).collect();
        assert_eq!(unread, [0, 3, 1, 0]);
        let (title, rows) = open_chat(c, "Grok").await;
        assert_eq!(title, "Grok");
        assert_eq!(rows.last().unwrap().text, "Answer 8");
        assert!(c.sees("Answer 8"));
        lab.machine().await;
        assert_eq!(lab.ok("echo up again").await, "up again\n");
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 8: the computer channel beside a conversation

#[test]
fn the_bot_uses_the_shell_while_its_reply_streams() {
    const REPLY: &str = "One two three four five six seven eight nine ten eleven twelve.";
    // a reply that takes a few seconds to arrive
    let lab = lab_with(
        stationsim::boards::CORE2_V13,
        json!({"reply_delay_ms": 300, "reply_chunk_delay_ms": 300}),
    );
    lab.go(async |c| {
        to_chat(&lab, c, "Grok").await;
        let from = mark(c);
        lab.on(|f| {
            f.say(
                MAIN,
                "",
                ReplyScript {
                    text: Some(REPLY.into()),
                    preview_steps: Some(12),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        wait_model(c, from, "the reply begins", |m| {
            matches!(m, Model::Chat(ChatUpdate::Preview(Some(_)))).then_some(())
        })
        .await;
        assert_eq!(lab.ok("echo hi").await, "hi\n");
        let ls = lab.request(EnqueueSpec::ls("/")).await;
        assert_eq!(ls.outcome.as_deref(), Some("ok"), "{:?}", ls.error);
        wait_model(c, from, "the reply ends", row(RowKind::Bot, REPLY)).await;
        // the command ran while the reply was still being written
        let ran = position(
            c,
            from,
            |m| matches!(m, Model::Remote(uimodel::RemoteActivity::Exec(cmd)) if cmd == "echo hi"),
        );
        let last_preview = models_since(c, from)
            .iter()
            .rposition(|m| matches!(m, Model::Chat(ChatUpdate::Preview(Some(_)))));
        assert!(
            ran.is_some() && ran < last_preview,
            "the command at {ran:?}, the last piece of the reply at {last_preview:?}"
        );
        let previews = models_since(c, from)
            .iter()
            .filter(|m| matches!(m, Model::Chat(ChatUpdate::Preview(Some(_)))))
            .count();
        assert!(previews >= 6, "the reply kept growing: {previews} steps");
        assert!(c.wait_text("twelve.", 5000).await);
    })
    .unwrap();
    lab.no_violations();
}
