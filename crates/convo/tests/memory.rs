//! Heap use of the conversations, measured with a counting allocator.
//!
//! Only allocations made on the client's thread are counted; the emulator runs on its own
//! threads, the client talks to it over plain TCP (no TLS library in the picture), and there
//! is no UI: outputs are counted and dropped where the station would hand them to the UI
//! core. What is counted besides this crate: `grokclient` and `grokvoice` (their connection
//! buffers and parsers) and the tokio bookkeeping of the test's sockets and timers — so the
//! numbers are upper bounds. The caller-supplied buffers (`Mem`: recording, jitter buffer,
//! socket staging) are allocated before the measurement and are not part of it.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::*;
use convo::{BoardCaps, Config, Conversations, Outbox, Output, ServiceEvent};
use fakegrok::chats::ReplyScript;
use fakegrok::speech::SttScript;
use fakegrok::voice::VoiceScript;
use serde_json::{json, Value};
use uimodel::{Action, CallModel, CallPhase, ChatUpdate, DictationModel, Listing, Model, RowKind};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACKED: Cell<bool> = const { Cell::new(false) };
}

fn tracked() -> bool {
    TRACKED.try_with(Cell::get).unwrap_or(false)
}

/// Every block carries a small header that says whether it was allocated by the tracked
/// thread, so that the count stays exact when another thread frees it (and the other way
/// round).
fn header(layout: Layout) -> (usize, Layout) {
    let align = layout.align().max(16);
    (
        align,
        Layout::from_size_align(layout.size() + align, align).expect("layout"),
    )
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let (head, total) = header(layout);
        let base = unsafe { System.alloc(total) };
        if base.is_null() {
            return base;
        }
        let mine = tracked();
        unsafe { (base as *mut usize).write(usize::from(mine)) };
        if mine {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        unsafe { base.add(head) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let (head, total) = header(layout);
        let base = unsafe { ptr.sub(head) };
        if unsafe { (base as *const usize).read() } == 1 {
            CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.dealloc(base, total) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn current() -> usize {
    CURRENT.load(Ordering::Relaxed)
}

/// Peak since the last call, then reset to the current level.
fn take_peak() -> usize {
    PEAK.swap(current(), Ordering::Relaxed)
}

/// Where the station would hand outputs to the UI: they are looked at and dropped.
#[derive(Default)]
struct CountingOut {
    lists: Cell<u32>,
    first_bot: Cell<u32>,
    bots_shown: Cell<usize>,
    opens: Cell<u32>,
    replies: Cell<u32>,
    previews: Cell<u32>,
    longest_row: Cell<usize>,
    results: Cell<u32>,
    listening: Cell<u32>,
    speaking: Cell<u32>,
    ended: Cell<u32>,
    unread: Cell<u16>,
    outputs: Cell<u32>,
}

impl Outbox for CountingOut {
    fn try_send(&self, out: Output) -> Result<(), Output> {
        self.outputs.set(self.outputs.get() + 1);
        let bump = |c: &Cell<u32>| c.set(c.get() + 1);
        match &out {
            Output::Ui(Model::Bots(Listing::Items(items))) => {
                bump(&self.lists);
                self.bots_shown.set(items.len());
                self.first_bot.set(items.first().map_or(0, |b| b.id));
            }
            Output::Ui(Model::Chat(ChatUpdate::Open { rows, .. })) => {
                bump(&self.opens);
                self.longest_row
                    .set(rows.iter().map(|r| r.text.len()).max().unwrap_or(0));
            }
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row)))
                if row.kind == RowKind::Bot && !row.pending =>
            {
                bump(&self.replies);
                self.longest_row
                    .set(self.longest_row.get().max(row.text.len()));
            }
            Output::Ui(Model::Chat(ChatUpdate::Preview(Some(_)))) => bump(&self.previews),
            Output::Ui(Model::Dictation(DictationModel::Result(_))) => bump(&self.results),
            Output::Ui(Model::Call(CallModel { phase, .. })) => match phase {
                CallPhase::Listening => bump(&self.listening),
                CallPhase::Speaking => bump(&self.speaking),
                CallPhase::Ended(_) => bump(&self.ended),
                _ => {}
            },
            Output::Service(ServiceEvent::Unread(n)) => self.unread.set(*n),
            _ => {}
        }
        Ok(())
    }

    async fn ready(&self) {}

    fn level(&self, _mic: u8, _speaker: u8) {}
}

async fn until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + T;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn settle(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

#[test]
fn heap_use_on_the_list_in_a_chat_while_dictating_and_in_a_call() {
    // The emulator: its own threads, nothing of it is counted.
    let server =
        Server::start(json!({"reply_delay_ms": 30, "reply_chunk_delay_ms": 10, "voice_pace": 2.0}));
    let shapes = ["blob", "hex", "cloud", "gem"];
    let mut agents: Vec<Value> = (0..200)
        .map(|i| {
            json!({
                "agent_id": format!("bot_{i:03}"), "name": format!("Bot number {i:03}"), "title": "one of many",
                "description": "d".repeat(400), "avatar_shape": shapes[i % 4], "avatar_color": "blue",
                "last_activity_at_ms": 1_765_000_000_000i64 - (i as i64) * 60_000, "unread_count": i % 3,
                "last_message_preview": format!("The last thing bot {i:03} said, which is not short at all: {}", "bla ".repeat(40)),
            })
        })
        .collect();
    agents[0]["role"] = json!("main");
    agents[0]["voice_id"] = json!("ara");
    agents[0]["rows"] = (0..60)
        .map(|i| json!({"body": {"kind": "send-message", "timestampMs": 1_765_000_000_000i64 + i * 1000, "message": {"type": "text", "content": format!("Row {i}: {}", "text ".repeat(60))}}}))
        .collect();
    server.seed(json!({"reset": true, "main_agent_id": "bot_000", "agents": agents}));

    let rig = Rig::plain(&server, BoardCaps::HALF_DUPLEX);
    rig.board.record.set(false);
    rig.board.say(utterance(16_000, 200, 1200, 4000, 5));
    rig.board.say(utterance(16_000, 400, 900, 8000, 7));
    rig.board.say(vec![0; 16_000]);
    let out = CountingOut::default();
    let mut buffers = Buffers::new();
    let mut config = Config::default();
    config.avatars.px = 0;

    TRACKED.with(|t| t.set(true));
    let report = run(async {
        let session = rig.session();
        rig.login(&server, &session).await;
        settle(100).await;
        let signed_in = current();
        take_peak();

        let devices = Devices::new(&rig);
        let parts = convo::Parts {
            mic: &devices.mic,
            speaker: &devices.speaker,
            blobs: &rig.blobs,
            clock: &rig.wall,
            out: &out,
            caps: rig.caps,
        };
        let convo = Conversations::new(&session, &parts, config);
        let script = async {
            let mut report = Vec::new();
            let mut measure = |what: &'static str| {
                let peak = take_peak().saturating_sub(signed_in);
                let steady = current().saturating_sub(signed_in);
                report.push((what, steady, peak));
                (steady, peak)
            };

            // (a) The bots list of an account with 200 bots, the roster watch connected.
            assert!(convo.action(Action::LoadBots).is_none());
            until("the list", || out.lists.get() >= 1 && out.unread.get() > 0).await;
            settle(600).await;
            assert_eq!(out.bots_shown.get(), 64);
            let (list_steady, list_peak) = measure("bots list (200 bots, 64 shown), idle");
            // A refresh while idle.
            assert!(convo.action(Action::LoadBots).is_none());
            until("the refreshed list", || out.lists.get() >= 2).await;
            settle(300).await;
            let (_, refresh_peak) = measure("refreshing the bots list");

            // (b) A chat, and a 120 kB reply streaming in.
            convo.action(Action::OpenBot {
                bot: out.first_bot.get(),
            });
            until("the chat", || out.opens.get() == 1).await;
            settle(500).await;
            let (chat_steady, _) = measure("chat open (12 rows), idle");
            server
                .on(|f| {
                    f.say(
                        "bot_000",
                        "",
                        ReplyScript {
                            long_chars: Some(120_000),
                            preview_steps: Some(12),
                            ..Default::default()
                        },
                    )
                })
                .unwrap();
            until("the long reply", || out.replies.get() >= 1).await;
            settle(300).await;
            assert!(
                out.previews.get() >= 4 && out.longest_row.get() <= uimodel::MAX_ROW_BYTES,
                "{} previews, row of {} bytes",
                out.previews.get(),
                out.longest_row.get()
            );
            let (_, reply_peak) = measure("120 kB reply streaming in");

            // (c) Dictation.
            server.fake.script_stt(SttScript {
                text: "dictated text".into(),
                ..Default::default()
            });
            convo.action(Action::DictateStart);
            settle(1200).await;
            let (dictation_steady, _) = measure("dictating");
            convo.action(Action::DictateStop);
            until("the text", || out.results.get() == 1).await;
            settle(200).await;
            let (_, dictation_peak) = measure("dictation: recognising");

            // (d) A call: the user speaks, the bot answers, hang up.
            server.fake.script_voice(VoiceScript {
                user_transcript: Some("question".into()),
                reply_transcript: Some("an answer with a caption".into()),
                reply_ms: Some(2500),
                ..Default::default()
            });
            convo.action(Action::CallStart {
                bot: out.first_bot.get(),
                session: 0,
            });
            until("the line", || out.listening.get() >= 1).await;
            settle(400).await;
            let (call_steady, connect_peak) = measure("call: connected, listening");
            until("the bot speaking", || out.speaking.get() >= 1).await;
            settle(1200).await;
            let (_, speaking_peak) = measure("call: bot speaking");
            convo.action(Action::CallHangUp);
            until("the end", || out.ended.get() >= 1).await;
            settle(800).await;
            let (after_steady, _) = measure("back in the chat after the call");

            // Leaving everything: what stays is the roster.
            convo.action(Action::CloseChat);
            settle(600).await;
            let (final_steady, _) = measure("bots list again");

            println!(
                "heap above a signed-in session ({} B), client thread:",
                signed_in
            );
            for (what, steady, peak) in &report {
                println!("  {what:<44} steady {steady:>7} B   peak {peak:>7} B");
            }
            // Bounds: a little above what was measured, so that a regression shows.
            assert!(list_steady < 56_000, "bots list: {list_steady}");
            assert!(
                list_peak < 140_000 && refresh_peak < 140_000,
                "list refresh: {list_peak} / {refresh_peak}"
            );
            assert!(chat_steady < 60_000, "chat: {chat_steady}");
            // (a reply is kept whole up to `uimodel::MAX_ROW_BYTES`, 32 KiB: the row as read, the
            // copy for the UI and a preview of it are alive at once; PSRAM on the device)
            assert!(reply_peak < 200_000, "long reply: {reply_peak}");
            assert!(
                dictation_steady < 90_000 && dictation_peak < 110_000,
                "dictation: {dictation_steady} / {dictation_peak}"
            );
            assert!(
                call_steady < 70_000 && connect_peak < 130_000 && speaking_peak < 100_000,
                "call: {call_steady} / {connect_peak} / {speaking_peak}"
            );
            assert!(
                after_steady < chat_steady + 16_000,
                "after the call: {after_steady} vs {chat_steady}"
            );
            assert!(
                final_steady < list_steady + 12_000,
                "nothing piles up: {final_steady} vs {list_steady}"
            );
            report
        };
        with_background(
            convo.run(rig.voice_net(), buffers.mem()),
            session.maintain(),
            script,
        )
        .await
    });
    TRACKED.with(|t| t.set(false));
    assert!(report.len() >= 9);

    // Decoding a picture avatar (256x256, as the app uploads them), fed in network-sized
    // pieces.
    let picture = image::RgbaImage::from_fn(256, 256, |x, y| {
        image::Rgba([x as u8, y as u8, (x ^ y) as u8, 255])
    });
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(picture.clone())
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    #[cfg_attr(not(feature = "jpeg"), allow(unused_mut))]
    let mut files = vec![("PNG", png.into_inner(), 64_000)];
    #[cfg(feature = "jpeg")]
    {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .encode_image(&image::DynamicImage::ImageRgba8(picture).to_rgb8())
            .unwrap();
        files.push(("JPEG", jpeg, 260_000));
    }
    let opts = convo::avatar::ImageOpts {
        px: 64,
        matte: 0,
        max_bytes: 1 << 20,
        max_dim: 2048,
        jpeg_max_dim: 640,
    };
    for (name, file, cap) in files {
        TRACKED.with(|t| t.set(true));
        let base = current();
        take_peak();
        let mut sink = convo::avatar::ImageSink::new(opts);
        for piece in file.chunks(2048) {
            sink.push(piece).unwrap();
        }
        let decoded = sink.finish().unwrap();
        let peak = take_peak() - base;
        TRACKED.with(|t| t.set(false));
        assert_eq!(decoded.pixels.len(), 4096);
        println!("  decoding a 256x256 {name} avatar ({} B file)      peak {peak:>7} B (8 kB of it the result)", file.len());
        assert!(peak < cap, "{name}: {peak}");
    }
    assert_eq!(rig.board.refusals.get(), 0);
    server.assert_clean();
}
