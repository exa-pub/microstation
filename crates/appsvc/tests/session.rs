//! End to end, the way the bot works on the station: a real `shell::Session` (the
//! emulated shell), this crate behind a `ShellEnv` adapter that only delegates, and a real
//! build server in this process, reached over a socket.
//!
//! write a source file with a heredoc → `build` → `run … &` → look at the screen through
//! `/dev/screen.png` → `apps` → `stop` → `home set` → a compile error and its diagnostics →
//! a C app → a home app that crashes, is fixed by a new build and comes back.

mod common;

use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use appsvc::testkit::{sleep_ms, Framebuffer, Station, World};
use appsvc::{AppService, Board, Config, Slot, KEY_BUILD_URL};
use embassy_time::Duration;
use shell::{
    AbortReason, ByteSink, ByteSource, EnvResult, ExecOutcome, ExecRequest, OutputSink, Session,
    SessionConfig, ShellEnv, SourceLang,
};

/// What `crates/station` will write: every app method of `ShellEnv` is one delegation.
struct Env {
    apps: Rc<dyn AppService>,
}

#[shell::async_trait(?Send)]
impl ShellEnv for Env {
    async fn build(
        &self,
        name: &str,
        lang: SourceLang,
        src: &mut dyn ByteSource,
        wasm: &mut dyn ByteSink,
        log: &mut dyn ByteSink,
    ) -> EnvResult<bool> {
        self.apps.build(name, lang, src, wasm, log).await
    }
    async fn app_run(
        &self,
        path: &str,
        args: &[String],
        stdout: &mut dyn ByteSink,
    ) -> EnvResult<i32> {
        self.apps.app_run(path, args, stdout).await
    }
    async fn app_stop(&self, name: &str) -> EnvResult<()> {
        self.apps.app_stop(name).await
    }
    async fn home_set(&self, path: &str) -> EnvResult<()> {
        self.apps.home_set(path).await
    }
    async fn home_get(&self) -> EnvResult<String> {
        self.apps.home_get().await
    }
}

#[derive(Default)]
struct Output {
    out: Vec<u8>,
    err: Vec<u8>,
}

#[shell::async_trait(?Send)]
impl OutputSink for Output {
    async fn stdout(&mut self, data: &[u8]) {
        self.out.extend_from_slice(data);
    }
    async fn stderr(&mut self, data: &[u8]) {
        self.err.extend_from_slice(data);
    }
}

/// Runs one command line like the remote agent does; returns (exit status, stdout, stderr).
async fn sh(session: &Session, command: &str) -> (i32, String, String) {
    let mut sink = Output::default();
    let result = session
        .exec(
            ExecRequest {
                command,
                timeout: Some(Duration::from_secs(120)),
                ..ExecRequest::default()
            },
            &mut sink,
        )
        .await;
    let code = match result.outcome {
        ExecOutcome::Exited(c) => c,
        other => panic!("`{command}`: {other:?}"),
    };
    (
        code,
        String::from_utf8_lossy(&sink.out).to_string(),
        String::from_utf8_lossy(&sink.err).to_string(),
    )
}

/// The build server of this test binary, on a socket of its own.
fn build_server() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/buildsrv-cache");
        let cfg = buildsrv::testutil::config(cache);
        let builder = Arc::new(buildsrv::Builder::new(cfg).expect("build server setup"));
        let addr = buildsrv::server::spawn(builder, "127.0.0.1:0").expect("listen");
        format!("http://{addr}")
    })
}

struct Bot {
    world: World,
    svc: Rc<appsvc::Service<appsvc::testkit::TestPlatform>>,
    station: Station,
    session: Session,
}

impl Bot {
    fn new(board: Board) -> Bot {
        let world = World::new(board);
        let url = build_server();
        world
            .settings
            .borrow_mut()
            .insert(KEY_BUILD_URL.to_string(), url.as_bytes().to_vec());
        world.http.borrow_mut().passthrough = Some(url.to_string());
        let svc = world.service(Config::default());
        let station = Station::new(&world, svc.clone());
        let env: Rc<dyn ShellEnv> = Rc::new(Env { apps: svc.clone() });
        let session = Session::new(world.vfs.clone(), env, SessionConfig::default());
        Bot {
            world,
            svc,
            station,
            session,
        }
    }

    fn run<T>(&self, script: impl core::future::Future<Output = T>) -> T {
        let side = embassy_futures::join::join(self.station.run(), self.session.run_background());
        appsvc::testkit::run_with(&self.svc, side, script)
    }

    /// What the bot sees when it reads `/dev/screen.png`.
    async fn screenshot(&self) -> Framebuffer {
        struct Bytes(Vec<u8>);
        #[shell::async_trait(?Send)]
        impl ByteSink for Bytes {
            async fn write_all(&mut self, data: &[u8]) -> shell::IoResult<()> {
                self.0.extend_from_slice(data);
                Ok(())
            }
        }
        let mut png = Bytes(Vec::new());
        self.session
            .read_file("/dev/screen.png", 0, None, &mut png)
            .await
            .expect("screenshot");
        decode_png(&png.0)
    }
}

/// Decodes any 8-bit PNG into RGB565.
fn decode_png(bytes: &[u8]) -> Framebuffer {
    let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND);
    let mut reader = dec.read_info().expect("png header");
    let mut buf = vec![0; reader.output_buffer_size().expect("png size")];
    let info = reader.next_frame(&mut buf).expect("png data");
    let step = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => panic!("unexpected png colour type {other:?}"),
    };
    let mut fb = Framebuffer::new(info.width, info.height);
    fb.pixels = buf[..info.buffer_size()]
        .chunks_exact(step)
        .map(|c| ((c[0] as u16 >> 3) << 11) | ((c[1] as u16 >> 2) << 5) | (c[2] as u16 >> 3))
        .collect();
    fb
}

const HELLO_RS: &str = r#"#![no_std]
#![no_main]
use m5app::prelude::*;

fn main() {
    let (w, h) = gfx::size();
    let mut n = 0;
    loop {
        gfx::clear(GREEN);
        gfx::fill_rect(10, 10, w - 20, h - 20, BLACK);
        gfx::text_centered(w / 2, h / 2 - 10, "hello, station", Font::Large, WHITE);
        gfx::frame();
        if n % 20 == 0 {
            log!("hello from the app, second {}", n / 20);
        }
        n += 1;
    }
}
m5app::app!(main, name = "hello");
"#;

const BAD_RS: &str = r#"#![no_std]
#![no_main]
use m5app::prelude::*;

fn main() {
    let (w, h) = gfx::size();
    gfx::clear(colour);
    gfx::frame();
}
m5app::app!(main, name = "bad");
"#;

const BLINK_C: &str = r#"#include "m5app.h"
M5_APP("blink");

void app_main(void) {
    int w = m5_width(), h = m5_height();
    for (int i = 0; i < 4; i++) {
        m5_clear(i % 2 ? M5_RED : M5_BLUE);
        m5_fill_circle(w / 2, h / 2, 20, M5_WHITE);
        m5_frame();
        m5_logf("blink %d", i);
    }
    m5_exit(i_am_done());
}
"#;

fn heredoc(path: &str, text: &str) -> String {
    format!("cat > {path} <<'EOF'\n{text}EOF")
}

#[test]
fn bot_session() {
    let bot = Bot::new(Board::CORE2_V13);
    let s = &bot.session;
    bot.run(async {
        // The user is in a chat when the bot starts working.
        bot.station.leave_home();

        // --- write and build
        let (code, _, err) = sh(s, &heredoc("/apps/hello.rs", HELLO_RS)).await;
        assert_eq!((code, err.as_str()), (0, ""));
        let (code, out, err) = sh(s, "build /apps/hello.rs").await;
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.starts_with("/apps/hello.wasm ("), "{out}");
        assert!(out.ends_with(" bytes)\n"), "{out}");
        // The one-line summary of the device-side inspection.
        assert!(err.starts_with("ok: hello, "), "{err}");
        assert!(err.contains(" bytes, memory 32 KiB, "), "{err}");
        assert!(err.contains(" imports, about "), "{err}");
        let (_, out, _) = sh(s, "ls /apps").await;
        assert_eq!(out, "hello.rs\nhello.wasm\n");

        // --- run in the background, look at the screen
        let (code, out, err) = sh(s, "run /apps/hello.wasm &").await;
        assert_eq!((code, out.as_str()), (0, ""), "{err}");
        sleep_ms(2500).await;
        // The station showed the app (it follows foreground apps to the home route).
        assert!(bot.station.on_home.get());
        let shot = bot.screenshot().await;
        assert_eq!(shot.pixels, bot.world.picture().pixels);
        let body = bot.world.board.app_rect(false);
        assert_eq!(
            shot.pixel(body.x as u32 + 2, body.y as u32 + 2),
            0x07e0,
            "green border"
        );
        assert_eq!(
            shot.pixel(body.x as u32 + 20, body.y as u32 + 20),
            0,
            "black panel"
        );
        assert!(common::count_in(&shot, body, 0xffff) > 200, "white text");
        let (code, out, _) = sh(s, "apps").await;
        assert_eq!(code, 0);
        assert!(out.contains("hello fg running visible"), "{out}");
        assert!(
            out.contains("--- log of hello (last lines) ---\nhello from the app, second 0\n"),
            "{out}"
        );
        let (_, out, _) = sh(s, "cat /proc/apps | head -1").await;
        assert!(out.starts_with("apps: 1 loaded, memory "), "{out}");
        let (_, out, _) = sh(s, "jobs").await;
        assert!(out.contains("run /apps/hello.wasm"), "{out}");

        // --- stop; the job's file has the app's output and why it ended
        let (code, out, err) = sh(s, "stop hello").await;
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));
        sleep_ms(100).await;
        let (_, out, _) = sh(s, "cat /tmp/terminals/*.txt").await;
        assert!(
            out.contains("hello from the app, second 0\nhello from the app, second 1\n"),
            "{out}"
        );
        assert!(out.contains("[hello: stopped]\n"), "{out}");
        assert!(out.contains("exit_code: 137"), "{out}");
        let (code, _, err) = sh(s, "stop hello").await;
        assert_eq!(code, 1);
        assert_eq!(err, "stop: no app is running (`hello` not found)\n");
        let (_, out, _) = sh(s, "apps").await;
        assert!(out.contains("apps: 0 loaded"), "{out}");
        assert!(out.contains("ended: hello: stopped"), "{out}");

        // --- make it the home screen
        let (code, out, _) = sh(s, "home show").await;
        assert_eq!(
            (code, out.as_str()),
            (0, "default (built-in home screen)\n")
        );
        let (code, _, err) = sh(s, "home set /apps/hello.wasm").await;
        assert_eq!((code, err.as_str()), (0, ""));
        let (_, out, _) = sh(s, "cd /apps && home show").await;
        assert_eq!(out, "/apps/hello.wasm\n");
        sleep_ms(1500).await;
        let shot = bot.screenshot().await;
        assert_eq!(shot.pixel(body.x as u32 + 2, body.y as u32 + 2), 0x07e0);
        let screen = bot.svc.screen().unwrap();
        assert_eq!((screen.name.as_str(), screen.slot), ("hello", Slot::Home));
        let (_, out, _) = sh(s, "apps").await;
        assert!(out.contains("hello home running visible"), "{out}");
        assert!(out.contains("home: /apps/hello.wasm\n"), "{out}");
        // Away from the home screen it is paused; the shell still sees it.
        bot.station.leave_home();
        sleep_ms(100).await;
        let (_, out, _) = sh(s, "apps").await;
        assert!(out.contains("hello home paused hidden"), "{out}");
        bot.station.show_home();

        // --- a compile error comes back readable
        sh(s, &heredoc("/apps/bad.rs", BAD_RS)).await;
        let (code, out, err) = sh(s, "build bad.rs").await;
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(
            err.contains("error[E0425]: cannot find value `colour` in this scope"),
            "{err}"
        );
        assert!(err.contains("app.rs:7:16"), "{err}");
        assert!(err.contains("gfx::clear(colour);"), "{err}");
        assert!(
            err.ends_with("build: failed (see the compiler messages above)\n"),
            "{err}"
        );
        assert!(err.len() < 2500, "{err}");
        let (_, out, _) = sh(s, "ls /apps").await;
        assert_eq!(
            out,
            "bad.rs\nhello\nhello.rs\nhello.wasm\n".replace("hello\n", "")
        );
        // The bot fixes it with sed and builds again.
        let (code, _, err) = sh(
            s,
            "sed -i 's/colour/RED/' bad.rs && build bad.rs -o /apps/red.wasm",
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("ok: bad, "), "{err}");
        // An unknown source type and a missing file are the shell's own errors.
        let (code, _, err) = sh(s, "build /apps/hello.wasm").await;
        assert_eq!(
            (code, err.as_str()),
            (
                1,
                "build: /apps/hello.wasm: unknown source type (expected .rs or .c)\n"
            )
        );

        // --- a C app, run in the foreground to its end
        if buildsrv::testutil::find_clang().is_some() {
            sh(s, &heredoc("/apps/blink.c", BLINK_C)).await;
            let (code, _, err) = sh(s, "build /apps/blink.c").await;
            assert_eq!(code, 1);
            assert!(err.contains("i_am_done"), "{err}");
            assert!(err.contains("app.c:12"), "{err}");
            sh(s, "sed -i 's/i_am_done()/5/' /apps/blink.c").await;
            let (code, _, err) = sh(s, "build /apps/blink.c").await;
            assert_eq!(code, 0, "{err}");
            assert!(err.starts_with("ok: blink, "), "{err}");
            let (code, out, err) = sh(s, "run /apps/blink.wasm; echo \"status $?\"").await;
            assert_eq!(code, 0, "{err}");
            assert_eq!(
                out,
                "blink 0\nblink 1\nblink 2\nblink 3\n[blink: exited with code 5]\nstatus 5\n"
            );
            // While it ran it had the screen; now the home app is back.
            sleep_ms(500).await;
            let (_, out, _) = sh(s, "apps").await;
            assert!(out.contains("hello home running visible"), "{out}");
        }

        // --- `run` with an argument, piped, and with a timeout
        let (code, out, _) = sh(s, "run /apps/hello.wasm | head -2").await;
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "hello from the app, second 0\nhello from the app, second 1\n"
        );
        sleep_ms(200).await;
        let (_, out, _) = sh(s, "apps").await;
        assert!(
            !out.contains("hello fg"),
            "the app outlived its reader: {out}"
        );
        let (code, out, err) = sh(s, "timeout 3 run /apps/hello.wasm; echo \"status $?\"").await;
        assert_eq!(code, 0, "{err}");
        assert!(out.ends_with("status 124\n"), "{out}");
        assert!(out.contains("second 2\n"), "{out}");
        let (code, _, err) = sh(s, "run /apps/nothing.wasm").await;
        assert_eq!(
            (code, err.as_str()),
            (1, "run: /apps/nothing.wasm: No such file or directory\n")
        );
        let (code, _, err) = sh(s, "run /apps/hello.rs").await;
        assert_eq!(
            (code, err.as_str()),
            (126, "run: /apps/hello.rs: not a wasm binary\n")
        );

        // --- back to the built-in clock
        let (code, _, _) = sh(s, "home set default").await;
        assert_eq!(code, 0);
        let (_, out, _) = sh(s, "home show").await;
        assert_eq!(out, "default (built-in home screen)\n");
        sleep_ms(100).await;
        assert_eq!(bot.svc.screen(), None);
    });
    assert_eq!(bot.world.screen.borrow().outside, 0);
    assert_eq!(bot.world.root.open_handles(), 0);
}

#[test]
fn a_cancelled_command_stops_its_app() {
    let bot = Bot::new(Board::CORE2_V13);
    let s = &bot.session;
    bot.run(async {
        bot.station.report();
        sh(s, &heredoc("/apps/hello.rs", HELLO_RS)).await;
        assert_eq!(sh(s, "build /apps/hello.rs").await.0, 0);
        // The protocol's soft timeout aborts a foreground `run`.
        let mut sink = Output::default();
        let result = s
            .exec(
                ExecRequest {
                    command: "run /apps/hello.wasm",
                    timeout: Some(Duration::from_millis(2500)),
                    ..ExecRequest::default()
                },
                &mut sink,
            )
            .await;
        assert_eq!(result.outcome, ExecOutcome::Aborted(AbortReason::Timeout));
        assert_eq!(
            String::from_utf8_lossy(&sink.out),
            "hello from the app, second 0\nhello from the app, second 1\nhello from the app, second 2\n"
        );
        sleep_ms(50).await;
        let (_, out, _) = sh(s, "apps").await;
        assert!(out.contains("apps: 0 loaded"), "{out}");
        assert!(out.contains("the command that ran it was cancelled"), "{out}");
        // `kill` of a background job does the same.
        sh(s, "run /apps/hello.wasm &").await;
        sleep_ms(1000).await;
        let (_, out, _) = sh(s, "apps").await;
        assert!(out.contains("hello fg running visible"), "{out}");
        let (code, _, _) = sh(s, "kill %1 || kill $!").await;
        assert_eq!(code, 0);
        sleep_ms(50).await;
        let (_, out, _) = sh(s, "apps").await;
        assert!(out.contains("apps: 0 loaded"), "{out}");
    });
}

#[test]
fn a_broken_home_app_is_fixed_by_a_new_build() {
    let bot = Bot::new(Board::EPAPER_1IN54_V2);
    let s = &bot.session;
    let crashing = HELLO_RS.replace(
        "gfx::frame();",
        "gfx::frame(); let z = n - n; log!(\"{}\", 10 / z);",
    );
    bot.run(async {
        bot.station.report();
        sh(s, &heredoc("/apps/hello.rs", &crashing)).await;
        let (code, _, err) = sh(s, "build /apps/hello.rs").await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(sh(s, "home set /apps/hello.wasm").await.0, 0);
        sleep_ms(30_000).await;
        let (_, out, _) = sh(s, "apps").await;
        assert!(
            out.contains("home: /apps/hello.wasm (disabled after 3 failures"),
            "{out}"
        );
        assert!(
            out.contains(
                "last error: hello: aborted: panic at app.rs:12: attempt to divide by zero"
            ),
            "{out}"
        );
        assert_eq!(bot.svc.screen(), None);
        // The bot reads that, repairs the source and builds: the home app is back without
        // another `home set`.
        sh(s, &heredoc("/apps/hello.rs", HELLO_RS)).await;
        let (code, _, err) = sh(s, "build /apps/hello.rs").await;
        assert_eq!(code, 0, "{err}");
        sleep_ms(8000).await;
        let (_, out, _) = sh(s, "apps").await;
        assert!(out.contains("hello home running visible"), "{out}");
        assert!(out.contains("home: /apps/hello.wasm\n"), "{out}");
    });
    // On the e-paper board everything on the glass is black or white.
    assert!(bot
        .world
        .picture()
        .pixels
        .iter()
        .all(|p| matches!(p, 0 | 0xffff)));
    let toasts = bot.station.messages();
    assert_eq!(
        toasts
            .iter()
            .filter(|m| m.starts_with("home hello: aborted: panic at app.rs:12"))
            .count(),
        3,
        "{toasts:?}"
    );
}

#[test]
fn build_server_trouble_is_reported() {
    let bot = Bot::new(Board::CORE2_V13);
    let s = &bot.session;
    bot.run(async {
        sh(s, &heredoc("/apps/hello.rs", HELLO_RS)).await;
        // Nobody listens there.
        bot.world.settings.borrow_mut().insert(
            KEY_BUILD_URL.to_string(),
            b"http://127.0.0.1:9/".to_vec(),
        );
        bot.world.http.borrow_mut().passthrough = Some("http://127.0.0.1:9".into());
        let (code, out, err) = sh(s, "build /apps/hello.rs").await;
        assert_eq!((code, out.as_str()), (1, ""));
        assert_eq!(err, "build: cannot use the build server at http://127.0.0.1:9: network error\n");
        let (_, out, _) = sh(s, "ls /apps").await;
        assert_eq!(out, "hello.rs\n", "no partial output file");

        // It never answers: the build gives up after its timeout (90 s of virtual time).
        bot.world.http.borrow_mut().passthrough = None;
        bot.world.http.borrow_mut().hang_request = true;
        let (code, _, err) = sh(s, "build /apps/hello.rs").await;
        assert_eq!(code, 1);
        assert_eq!(err, "build: cannot use the build server at http://127.0.0.1:9: no answer in time\n");

        // It answers with something that is not a module.
        bot.world.route("http://127.0.0.1:9/build", 200, b"<html>captive portal</html>");
        let (code, _, err) = sh(s, "build /apps/hello.rs").await;
        assert_eq!(code, 1);
        assert_eq!(
            err,
            "the build server returned a module this device cannot run: not a wasm binary\nbuild: failed (see the compiler messages above)\n"
        );
        // It is busy.
        bot.world.http.borrow_mut().routes.clear();
        bot.world.route("http://127.0.0.1:9/build", 503, b"busy: 2 builds are running, try again\n");
        let (code, _, err) = sh(s, "build /apps/hello.rs").await;
        assert_eq!(code, 1);
        assert_eq!(
            err,
            "build server: HTTP 503\nbusy: 2 builds are running, try again\nbuild: failed (see the compiler messages above)\n"
        );
        let (_, out, _) = sh(s, "ls /apps").await;
        assert_eq!(out, "hello.rs\n");
    });
}

#[test]
fn build_file_does_the_whole_job_without_the_shell() {
    let bot = Bot::new(Board::CORE2_V13);
    bot.run(async {
        bot.world
            .write_file("/home/app.rs", HELLO_RS.as_bytes())
            .await;
        let mut log = appsvc::testkit::Capture::default();
        let ok = bot.svc.build_file("/home/app.rs", None, &mut log).await;
        assert_eq!(ok, Ok(true), "{}", log.text());
        assert!(log.text().starts_with("ok: hello, "), "{}", log.text());
        let wasm = bot.world.read_file("/home/app.wasm").await.unwrap();
        assert!(appsvc::module_summary(&wasm, &Default::default()).is_ok());
        // A failed build leaves the old module alone and no temporary file behind.
        bot.world
            .write_file("/home/app.rs", BAD_RS.as_bytes())
            .await;
        let mut log = appsvc::testkit::Capture::default();
        let ok = bot.svc.build_file("/home/app.rs", None, &mut log).await;
        assert_eq!(ok, Ok(false));
        assert!(log.text().contains("error[E0425]"), "{}", log.text());
        assert_eq!(bot.world.read_file("/home/app.wasm").await.unwrap(), wasm);
        assert!(bot.world.read_file("/home/app.wasm.build~").await.is_none());
        let err = bot.svc.build_file("/home/app.txt", None, &mut log).await;
        assert_eq!(
            err.unwrap_err().0,
            "/home/app.txt: unknown source type (expected .rs or .c)"
        );
    });
}
