//! The tools of an app-run call, as the desktop runs them, against a strict service (one that
//! speaks after a tool's output only when asked, as the desktop expects): an ordinary tool's
//! result is spoken once, a hand-off is answered with the receipt and its answer comes back
//! from the chat as news, `end_the_call` plays the good-bye out and hangs up here. Short
//! delays: the real ones (12 s, 65 s, the 15 s bound of the good-bye) are in `tests/call.rs`.

mod common;

use std::time::{Duration, Instant};

use common::*;
use convo::{Config, Output};
use fakegrok::voice::{CallRecord, TaskScript, VoiceScript};
use serde_json::{json, Value};
use uimodel::{CallEnd, CallModel, CallPhase, ChatUpdate, Model, Route, Speaker};

const MAIN: &str = "bot_main_0001";

fn config() -> Config {
    let mut config = Config {
        separator_gap: None,
        ..Config::default()
    };
    config.call.greeting = false;
    // (the chat is read for the answers of handed-on work more often than on the device)
    config.call.news_poll = embassy_time::Duration::from_millis(400);
    config
}

fn strict() -> Server {
    Server::start(json!({"voice_pace": 4.0, "voice_strict_tools": true}))
}

fn phase(want: CallPhase) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Call(CallModel { phase, .. })) if *phase == want)
}

fn caption(who: Speaker, text: &'static str) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Caption(c)) if c.who == who && c.text == text)
}

async fn open_main_chat(c: &Ctx<'_>) {
    c.st.go(Route::Bots);
    c.st.wait_for("the bots list", |o| {
        matches!(o, Output::Ui(Model::Bots(uimodel::Listing::Items(_))))
    })
    .await;
    c.st.press(zone::row(0));
    c.st.wait_for("the chat", |o| {
        matches!(o, Output::Ui(Model::Chat(ChatUpdate::Open { .. })))
    })
    .await;
    c.st.settle(150).await;
}

/// The caller's turn that makes the voice model call `name`.
fn calls(user: &str, name: &str, arguments: &str) -> VoiceScript {
    VoiceScript {
        user_transcript: Some(user.into()),
        tool_name: Some(name.into()),
        tool_arguments: Some(arguments.into()),
        ..Default::default()
    }
}

fn says(reply: &str, reply_ms: u32) -> VoiceScript {
    VoiceScript {
        reply_transcript: Some(reply.into()),
        reply_ms: Some(reply_ms),
        ..Default::default()
    }
}

fn of_type<'r>(rec: &'r CallRecord, ty: &str) -> Vec<&'r Value> {
    rec.client_events
        .iter()
        .filter(|e| e["type"] == ty)
        .collect()
}

fn outputs(rec: &CallRecord) -> Vec<String> {
    of_type(rec, "conversation.item.create")
        .into_iter()
        .filter(|e| e["item"]["type"] == "function_call_output")
        .map(|e| e["item"]["output"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Responses the service began (each one a spoken continuation or a tool call).
fn responses(rec: &CallRecord) -> usize {
    rec.server_events
        .iter()
        .filter(|t| *t == "response.created")
        .count()
}

fn last_call(c: &Ctx<'_>) -> CallRecord {
    c.server.fake.calls().pop().expect("a call was dialled")
}

/// The caller asks once, then is quiet for the rest of the call.
fn ask(c: &Ctx<'_>) {
    c.rig.board.say(utterance(16_000, 500, 900, 30_000, 31));
}

async fn hang_up(c: &Ctx<'_>) {
    c.st.forget();
    c.st.press(zone::CALL_HANGUP);
    c.st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
        .await;
}

/// An ordinary tool (`search_conversations`): its output goes into the call and the bot is
/// asked to speak once — on a strict service, and on one that answers the output by itself
/// (whose answer then carries the result: one continuation either way). Also when the bot
/// said something before it called the tool (the request waits for that to be played).
#[test]
fn an_ordinary_tool_result_is_spoken_once() {
    ordinary_tool(true, false);
}

#[test]
fn an_ordinary_tool_result_after_the_bot_spoke() {
    ordinary_tool(true, true);
}

#[test]
fn an_ordinary_tool_result_on_a_service_that_answers_by_itself() {
    ordinary_tool(false, false);
}

fn ordinary_tool(strict_peer: bool, preamble: bool) {
    {
        let server = Server::start(json!({"voice_pace": 4.0, "voice_strict_tools": strict_peer}));
        scenario(&server, DUPLEX, config(), async |c| {
            let (st, fake) = (c.st, &c.server.fake);
            open_main_chat(c).await;
            fake.inner.st().voice.search_output = Some(json!({"matches": ["погода"]}));
            let mut turn = calls(
                "Что мы обсуждали вчера?",
                "search_conversations",
                r#"{"query":"вчера"}"#,
            );
            if preamble {
                turn.reply_transcript = Some("Сейчас посмотрю.".into());
                turn.reply_ms = Some(900);
                turn.speak_then_call = true;
            }
            fake.script_voice(turn);
            fake.script_voice(says("Вчера мы говорили о погоде.", 600));
            ask(c);
            st.press(zone::CHAT_CALL);
            st.wait_for(
                "the answer",
                caption(Speaker::Bot, "Вчера мы говорили о погоде."),
            )
            .await;
            st.wait_for("listening again", phase(CallPhase::Listening))
                .await;
            st.settle(500).await;
            let rec = last_call(c);
            assert_eq!(outputs(&rec), [r#"{"matches":["погода"]}"#]);
            assert_eq!(
                responses(&rec),
                2,
                "the tool call, then one answer: {rec:#?}"
            );
            let asked = of_type(&rec, "response.create").len();
            if strict_peer {
                assert_eq!(asked, 1, "asked once");
            } else {
                assert!(asked <= 1, "never twice");
            }
            let tool = &fake.voice_tool_calls()[0];
            assert_eq!(
                (tool["name"].as_str(), tool["input"]["query"].as_str()),
                (Some("search_conversations"), Some("вчера"))
            );
            hang_up(c).await;
        });
        server.assert_clean();
    }
}

/// `send_task`: the receipt closes the tool call at once and is spoken (the session's
/// instructions); the request is relayed; the bot's answer — a `send-message` to the call's
/// channel in its chat — comes back as news (`async_update.add`, no `response.create` of the
/// station's) exactly once, however often it is seen; rows of other calls and the chat's
/// ordinary replies stay out; a row after the hang-up goes nowhere.
#[test]
fn a_hand_off_comes_back_as_news() {
    let server = strict();
    scenario(&server, DUPLEX, config(), async |c| {
        let (st, fake) = (c.st, &c.server.fake);
        open_main_chat(c).await;
        fake.script_voice(calls(
            "Узнай курс биткоина",
            "send_task",
            r#"{"request":"узнать курс биткоина"}"#,
        ));
        fake.script_voice(says("Уже ищу.", 500));
        fake.script_task(TaskScript {
            outcome_ms: Some(1500),
            outcome: Some("Биткоин стоит сто тысяч.".into()),
            ..Default::default()
        });
        ask(c);
        st.press(zone::CHAT_CALL);
        st.wait_for("the receipt spoken", caption(Speaker::Bot, "Уже ищу."))
            .await;
        let call_id = fake.voice_tool_calls()[0]["call_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let channel = format!("voice:{call_id}");
        // Rows that are not this call's answer.
        fake.channel_message(MAIN, "voice:call-of-someone-else", "FOREIGN", None);
        c.server.say(MAIN, "Обычный ответ в чате");
        st.wait_for(
            "the news spoken",
            caption(Speaker::Bot, "Биткоин стоит сто тысяч."),
        )
        .await;
        // The same row again (updated): not news again.
        let rows = fake.transcript(MAIN, "")["rows"]
            .as_array()
            .unwrap()
            .clone();
        let answer = rows
            .iter()
            .find(|r| r["body"]["message"]["channel"] == channel.as_str())
            .unwrap_or_else(|| panic!("the answer row in {rows:#?}"));
        let id = answer["entry_id"].as_str().unwrap().to_owned();
        fake.channel_message(MAIN, &channel, "Биткоин стоит сто тысяч.", Some(&id));
        st.settle(1500).await;

        let rec = last_call(c);
        assert_eq!(outputs(&rec), [r#"{"receipt":"The task is under way."}"#]);
        let asked = of_type(&rec, "response.create");
        assert_eq!(asked.len(), 1, "the receipt's only: {asked:#?}");
        assert_eq!(
            asked[0]["response"]["instructions"],
            "Tell the user in one short sentence that the work has started."
        );
        let updates = fake.inner.st().voice.async_updates.clone();
        assert_eq!(updates.len(), 1, "{updates:#?}");
        let update = &updates[0];
        assert!(update["event_id"]
            .as_str()
            .unwrap()
            .starts_with("seeded-nudge-"));
        assert_eq!(update["async_update"]["topic"], "work_landed");
        assert_eq!(
            update["async_update"]["payload"][0]["message"],
            json!({"type": "text", "content": "Биткоин стоит сто тысяч."})
        );
        let relay = &fake.voice_tool_calls()[0];
        assert_eq!(
            (relay["name"].as_str(), relay["input"]["request"].as_str()),
            (Some("send_task"), Some("узнать курс биткоина"))
        );
        assert_eq!(relay["line"]["receipt_owed"], true);
        assert_eq!(responses(&rec), 3, "tool call, receipt, news");

        hang_up(c).await;
        // After the hang-up: nobody listens for it any more.
        fake.channel_message(MAIN, &channel, "LATE", None);
        st.settle(1000).await;
        assert_eq!(fake.inner.st().voice.async_updates.len(), 1);
    });
    server.assert_clean();
}

/// A relay the bot does not take: the harness's words for it are news at once.
#[test]
fn a_declined_hand_off_is_news() {
    let server = strict();
    scenario(&server, DUPLEX, config(), async |c| {
        let (st, fake) = (c.st, &c.server.fake);
        open_main_chat(c).await;
        fake.script_voice(calls(
            "Сделай отчёт",
            "send_task",
            r#"{"request":"сделать отчёт"}"#,
        ));
        fake.script_voice(says("Передаю.", 400));
        fake.script_task(TaskScript {
            refuse: Some("Бот сейчас занят.".into()),
            ..Default::default()
        });
        ask(c);
        st.press(zone::CHAT_CALL);
        st.wait_for(
            "the refusal spoken",
            caption(Speaker::Bot, "Бот сейчас занят."),
        )
        .await;
        st.settle(300).await;
        let rec = last_call(c);
        assert_eq!(of_type(&rec, "response.create").len(), 1);
        assert_eq!(of_type(&rec, "async_update.add").len(), 1);
        hang_up(c).await;
    });
    server.assert_clean();
}

/// The station's own refusals: a `send_task` without a request, arguments too long for the
/// device, a result too large for the call. Each closes the tool call with an error, and the
/// bot is asked to speak.
#[test]
fn a_hand_off_without_a_request_is_refused() {
    refused(
        "send_task",
        r#"{"task":"x"}"#.into(),
        None,
        "missing request",
    );
}

#[test]
fn arguments_too_long_for_the_device_are_refused() {
    let long_query = format!(r#"{{"query":"{}"}}"#, "x".repeat(1500));
    refused("search_conversations", long_query, None, "cut off");
}

#[test]
fn a_result_too_large_for_the_call_is_refused() {
    let huge = Some(json!({"text": "x".repeat(60_000)}));
    refused(
        "search_conversations",
        r#"{"query":"всё"}"#.into(),
        huge,
        "too large",
    );
}

fn refused(name: &str, arguments: String, output: Option<Value>, error: &str) {
    {
        let server = strict();
        scenario(&server, DUPLEX, config(), async |c| {
            let (st, fake) = (c.st, &c.server.fake);
            open_main_chat(c).await;
            fake.inner.st().voice.search_output = output.clone();
            fake.script_voice(calls("Сделай что-нибудь", name, &arguments));
            fake.script_voice(says("Не получилось.", 400));
            ask(c);
            st.press(zone::CHAT_CALL);
            st.wait_for("the bot says so", caption(Speaker::Bot, "Не получилось."))
                .await;
            let rec = last_call(c);
            let out = outputs(&rec);
            assert_eq!(out.len(), 1);
            let out: Value = serde_json::from_str(&out[0]).unwrap();
            assert!(out["error"].as_str().unwrap().contains(error), "{out}");
            assert_eq!(of_type(&rec, "response.create").len(), 1);
            hang_up(c).await;
        });
        server.assert_clean();
    }
}

/// "Hang up" (`end_the_call`): the harness is told, nothing goes back into the call, the
/// good-bye is played out — the speaker's own queue too — and then the station closes the
/// line (1000), once; the service never closes it. The call is recorded and the bot told, as
/// after the caller's hang-up; the screen says the bot hung up. Both duplex classes, with and
/// without a good-bye.
#[test]
fn the_bot_ends_the_call_after_its_good_bye() {
    bot_ends(DUPLEX, true);
}

#[test]
fn the_bot_ends_the_call_after_its_good_bye_half_duplex() {
    bot_ends(CORE2_V13, true);
}

#[test]
fn the_bot_ends_the_call_without_a_good_bye() {
    bot_ends(DUPLEX, false);
}

fn bot_ends(board: (&'static str, uimodel::ScreenDesc), goodbye: bool) {
    {
        let server = strict();
        scenario(&server, board, config(), async |c| {
            let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
            open_main_chat(c).await;
            let mut turn = calls("Клади трубку", "end_the_call", "{}");
            if goodbye {
                turn.reply_transcript = Some("Пока!".into());
                turn.reply_ms = Some(1200);
                turn.speak_then_call = true;
            }
            fake.script_voice(turn);
            ask(c);
            st.press(zone::CHAT_CALL);
            st.wait_for("the call", phase(CallPhase::Listening)).await;
            st.wait("the tool call", |_| !fake.voice_tool_calls().is_empty())
                .await;
            let called = Instant::now();
            st.wait_for("the end", phase(CallPhase::Ended(CallEnd::ByBot)))
                .await;
            let took = called.elapsed();
            st.wait("the record", |_| !fake.voice_records().is_empty())
                .await;
            st.settle(300).await;

            let rec = last_call(c);
            assert_eq!(
                (rec.closed_by.as_deref(), rec.close_code),
                (Some("client"), Some(1000))
            );
            assert!(outputs(&rec).is_empty(), "nothing goes back");
            assert!(of_type(&rec, "response.create").is_empty());
            if goodbye {
                let played = board.played.borrow().len();
                assert!(
                    played >= 24 * 1150,
                    "the good-bye was played: {played} samples"
                );
                let closed = rec.closed_ms.unwrap() as u64;
                let heard = board.audible_end_ms.get();
                assert!(
                    closed >= heard,
                    "closed {} ms before the last sample was heard",
                    heard - closed
                );
            } else {
                assert!(took < Duration::from_millis(1500), "hung up after {took:?}");
            }
            let tools = fake.voice_tool_calls();
            let named = |n: &str| tools.iter().filter(|t| t["name"] == n).count();
            assert_eq!(named("end_the_call"), 1, "{tools:#?}");
            let farewell: Vec<&Value> = tools.iter().filter(|t| t["ended"] == "caller").collect();
            assert_eq!(farewell.len(), 1, "{tools:#?}");
            let records = fake.voice_records();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["record"]["ending"], "hung-up");
            assert_eq!(fake.calls().len(), 1);
            st.wait("the devices released", |_| {
                !board.mic_is_open() && !board.speaker_is_open()
            })
            .await;
        });
        server.assert_clean();
    }
}
