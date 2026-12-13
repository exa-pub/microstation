//! Heap use of the client, measured with a counting allocator.
//!
//! Only allocations made on the client's thread are counted; the emulator runs on its own
//! runtime threads, and the client talks to it over plain HTTP so that no TLS library is in
//! the picture. What is counted besides `grokclient` itself: the tokio socket registrations of
//! the test connector and the bookkeeping of the test station (which stores hashes, not files).
//! The numbers are therefore upper bounds for the crate.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{broker_config, MemStore, OsRng, Parts, Rig, TestClock, TokioConnector, T};
use fakegrok::chats::ReplyScript;
use fakegrok::computer::EnqueueSpec;
use fakegrok::{Fake, Options};
use grokclient::chats::{ChatRef, ChatWindow, Chats, WatchConfig};
use grokclient::http::ConnRole;
use grokclient::transcript::{RowKind, RowLimits};
use serde_json::json;

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACKED: Cell<bool> = const { Cell::new(false) };
}

fn tracked() -> bool {
    TRACKED.try_with(Cell::get).unwrap_or(false)
}

fn grow(n: usize) {
    let now = CURRENT.fetch_add(n, Ordering::Relaxed) + n;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

fn shrink(n: usize) {
    let _ = CURRENT.try_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
        Some(c.saturating_sub(n))
    });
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
            grow(layout.size());
        }
        unsafe { base.add(head) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let (head, total) = header(layout);
        let base = unsafe { ptr.sub(head) };
        if unsafe { (base as *const usize).read() } == 1 {
            shrink(layout.size());
        }
        unsafe { System.dealloc(base, total) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn current() -> usize {
    CURRENT.load(Ordering::Relaxed)
}

/// Peak since the last call (or since tracking began), then reset to the current level.
fn take_peak() -> usize {
    PEAK.swap(current(), Ordering::Relaxed)
}

/// Runs a future on the emulator's runtime, so that what it allocates is not counted.
async fn on_fake<R: Send + 'static>(
    rt: &tokio::runtime::Handle,
    f: impl std::future::Future<Output = R> + Send + 'static,
) -> R {
    rt.spawn(f).await.expect("emulator task")
}

const UPLOAD: usize = 24 * 1024 * 1024;

#[test]
fn heap_use_idle_during_a_large_upload_and_while_watching_a_chat() {
    // The emulator: its own threads, nothing of it is counted.
    common::init_log();
    let fake_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let fake: Fake = fake_rt.block_on(async {
        let mut opts = Options::for_tests();
        opts.config = opts.config.patched(&json!({"strict_headers": true, "checksum": "strict", "heartbeat_interval_ms": 200, "reply_delay_ms": 30, "reply_chunk_delay_ms": 10})).unwrap();
        Fake::start(opts).await.unwrap()
    });
    let api = fake.api();
    let handle = fake_rt.handle().clone();
    let rig = Rig {
        fake,
        connector: TokioConnector::new(None),
        clock: TestClock::system(),
        rng: OsRng,
        store: MemStore::default(),
        machine_id: grokclient::session::uuid_v4(&OsRng),
        tls: false,
    };
    let mut parts = Parts::default();
    parts.station.keep_limit = 0; // hashes only
    let client_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    TRACKED.with(|t| t.set(true));
    let report = client_rt.block_on(async {
        // Everything is measured relative to this point: the test's own frame is not the client's.
        let base = current();
        take_peak();
        // A call that waits 300 ms for the unary connection may use the overflow connection.
        let mut config = rig.config();
        config.overflow_after = Some(embassy_time::Duration::from_millis(300));
        let session = rig.session_with(config);
        rig.login(&session).await;
        let signed_in = current() - base;
        let login_peak = take_peak() - base;

        let mut cfg = broker_config();
        cfg.max_upload_bytes = 64 * 1024 * 1024;
        let numbers = {
        // No event log: the UI's queue is not the client's memory either.
        let broker = grokclient::computer::Broker::new(&session, &parts.machines, &parts.station, &parts.prompt, &(), cfg);
        let run = broker.run();
        tokio::pin!(run);
        let script = async {
            // (a) idle, connected: let heartbeats, safety polls and keep-alive ticks go by.
            let a = api.clone();
            on_fake(&handle, async move { a.wait_online("first", T).await.map(|_| ()) }).await.unwrap();
            let startup_peak = take_peak() - base;
            tokio::time::sleep(Duration::from_millis(2500)).await;
            let idle = current() - base;
            let idle_peak = take_peak() - base;

            // A few small requests: the working set of ordinary traffic.
            for i in 0..5 {
                let a = api.clone();
                let ok = on_fake(&handle, async move {
                    let id = a.enqueue("first", EnqueueSpec::shell(&format!("echo {i}; burst 4 2000"))).unwrap();
                    a.wait_request(&id, T).await.is_some_and(|r| r.stdout.len() == 8002)
                })
                .await;
                assert!(ok);
            }
            let traffic_peak = take_peak() - base;

            // (b) a 24 MiB upload, generated and checked on the emulator's side.
            let a = api.clone();
            let uploaded = on_fake(&handle, async move {
                // A link of about 10 MiB/s, so that the transfer takes a few seconds.
                a.set_net_faults(fakegrok::state::NetFaultsConfig { write_chunk: 16 * 1024, tcp_chunk: 0, chunk_delay_ms: 1 });
                let spec: EnqueueSpec = serde_json::from_value(json!({"kind": "upload", "path": "big/firmware.bin", "generate": {"size": UPLOAD, "seed": 42}})).unwrap();
                let id = a.enqueue("first", spec).unwrap();
                let record = a.wait_request(&id, Duration::from_secs(120)).await.expect("upload answered");
                a.set_net_faults(fakegrok::state::NetFaultsConfig::default());
                (record.outcome.as_deref() == Some("ok"), record.upload_sha256.unwrap_or_default(), record.keepalives)
            })
            .await;
            let upload_peak = take_peak() - base;
            // The overflow connection goes when the main one is next released. On a loaded
            // machine that can be after the upload's end, or a call may have waited long
            // enough for another one: what stays is measured without it.
            let deadline = tokio::time::Instant::now() + T;
            while session.pool().overflow_open() {
                assert!(tokio::time::Instant::now() < deadline, "the overflow connection stays");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let after_upload = current() - base;
            assert!(uploaded.0, "the upload was stored");
            (startup_peak, idle, idle_peak, traffic_peak, upload_peak, after_upload, uploaded.1, uploaded.2)
        };
        tokio::select! {
            _ = &mut run => panic!("the broker ended"),
            n = script => n,
        }
        };
        // The file that arrived is the file that was sent.
        let stored = parts.station.get("big/firmware.bin").expect("stored");
        assert_eq!(stored.len as usize, UPLOAD);
        assert_eq!(stored.sha256, numbers.6);

        // (c) watching a chat while a long reply streams in.
        let before_chat = current() - base;
        take_peak();
        let chats = Chats::new(&session);
        let chat = ChatRef::main("bot_main_0001");
        let page = chats.list_rows(&chat, None, 8, &RowLimits::default()).await.unwrap();
        let mut window = ChatWindow::new(8);
        window.load(page.clone());
        let config = WatchConfig { inline_body_max_bytes: 256 * 1024, ..WatchConfig::default() };
        let mut watch = chats.watch(chat.clone(), Some(&page), config);
        let a = api.clone();
        on_fake(&handle, async move { a.script_reply("bot_main_0001", ReplyScript { long_chars: Some(120_000), preview_steps: Some(12), ..Default::default() }) }).await;
        chats.send(&chat, "Tell me everything").await.unwrap();
        let deadline = tokio::time::Instant::now() + T;
        while !window.rows().any(|r| r.kind == RowKind::Bot && r.truncated) {
            assert!(tokio::time::Instant::now() < deadline, "no reply: {window:?}");
            let mut updates = Vec::new();
            watch.next(|u| updates.push(u)).await.unwrap();
            updates.into_iter().for_each(|u| window.apply(u));
        }
        let chat_peak = take_peak() - base;
        let chat_steady = current() - base;
        (signed_in, login_peak, numbers, before_chat, chat_peak, chat_steady)
    });
    TRACKED.with(|t| t.set(false));

    let (
        signed_in,
        login_peak,
        (startup_peak, idle, idle_peak, traffic_peak, upload_peak, after_upload, _, keepalives),
        before_chat,
        chat_peak,
        chat_steady,
    ) = report;
    println!("heap (bytes, client thread only):");
    println!("  signed in, no station            steady {signed_in:>7}   peak {login_peak:>7}");
    println!("  (a) idle connected station       steady {idle:>7}   peak {idle_peak:>7}   (start-up peak {startup_peak})");
    println!("      small requests                                peak {traffic_peak:>7}");
    println!("  (b) 24 MiB upload                after  {after_upload:>7}   peak {upload_peak:>7}   ({keepalives} keep-alives sent meanwhile)");
    println!("  (c) watching a chat, 120 kB reply steady {chat_steady:>7}   peak {chat_peak:>7}   (before: {before_chat})");
    let roles = rig.connector.roles.borrow().clone();
    println!("  connections opened: {roles:?}");

    // Hard caps (measured: 14.3 kB idle, 26 kB upload peak, +8 kB for a watched chat). The idle
    // station holds two connections' buffers (8 kB unary, 3 kB watch), the tokens and a few
    // strings.
    assert!(idle < 20 * 1024, "idle steady state {idle}");
    assert!(idle_peak < 24 * 1024, "idle peak {idle_peak}");
    assert!(startup_peak < 24 * 1024, "start-up peak {startup_peak}");
    assert!(
        traffic_peak < 48 * 1024,
        "small requests peak {traffic_peak}"
    );
    // The upload passes through in constant memory: one thousandth of the file, most of it
    // the transient overflow connection that carried the keep-alives.
    assert!(upload_peak < 40 * 1024, "upload peak {upload_peak}");
    assert!(
        after_upload < idle + 6 * 1024,
        "nothing of the upload stays: {after_upload} vs {idle}"
    );
    assert!(
        keepalives >= 1,
        "the request was kept alive while its data arrived"
    );
    // Calls that wait 300 ms for the main connection take the overflow one: the upload's
    // keep-alives always; on a loaded machine an ordinary call now and then as well.
    assert!(
        roles.iter().any(|r| *r == ConnRole::Overflow),
        "keep-alives used the transient connection: {roles:?}"
    );
    // The first unary connection is closed if the broker's poll is in flight on it when the
    // broker ends (usually); otherwise the chat calls reuse it.
    assert!(
        (1..=2).contains(&roles.iter().filter(|r| **r == ConnRole::Unary).count()),
        "at most one unary connection per session phase: {roles:?}"
    );
    // The chat: one more connection (4 kB), a window of rows cut to 2 kB each; a 120 kB reply
    // row is stream-parsed, not buffered.
    assert!(
        chat_peak < before_chat + 24 * 1024,
        "chat peak {chat_peak} from {before_chat}"
    );
    assert!(
        chat_steady < before_chat + 16 * 1024,
        "chat steady {chat_steady} from {before_chat}"
    );
    let v = rig.fake.violations();
    assert!(v.is_empty(), "{v:#?}");
}
