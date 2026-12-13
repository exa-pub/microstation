//! Test guest of `appsvc`: one behaviour per mode. The mode is the launch argument, or the
//! constant below when the test bakes it in (home apps get no argument).
//@ mem=96k stack=8k
#![no_std]
#![no_main]
use m5app::prelude::*;

const MODE: &str = "";

static mut BIG: [i16; 20_000] = [0; 20_000];
static mut BLOCK: [u8; 4096] = [0x5a; 4096];

fn big() -> &'static mut [i16; 20_000] {
    unsafe { &mut *core::ptr::addr_of_mut!(BIG) }
}

fn block() -> &'static mut [u8; 4096] {
    unsafe { &mut *core::ptr::addr_of_mut!(BLOCK) }
}

/// A picture that identifies the app: a frame, a cross and a number.
fn picture(n: u32, color: Color) {
    let (w, h) = gfx::size();
    gfx::clear(BLUE);
    gfx::rect(0, 0, w, h, color);
    gfx::line(0, 0, w - 1, h - 1, color);
    gfx::line(0, h - 1, w - 1, 0, color);
    gfx::text_centered(w / 2, h / 2 - 10, &sfmt!(16, "{}", n), Font::Large, color);
}

fn main() {
    let mut arg_buf = [0u8; 64];
    let arg = sys::arg(&mut arg_buf);
    let mode = if MODE.is_empty() { arg } else { MODE };
    let (mode, param) = mode.split_once(':').unwrap_or((mode, ""));
    let n: u32 = param.parse().unwrap_or(0);
    match mode {
        "hello" => {
            log!("hello {}", param);
        }
        "panic" => {
            let v: Vec<u32> = Vec::new();
            let i = core::hint::black_box(3);
            log!("{}", v[i]);
        }
        "exit3" => {
            log!("leaving with 3");
            sys::exit(3);
        }
        // Counts frames on screen and in the log.
        "ticker" => {
            let mut count = 0u32;
            loop {
                picture(count, WHITE);
                gfx::frame();
                count += 1;
                if count % 10 == 0 {
                    log!("tick {}", count);
                }
            }
        }
        // Draws once and then only sleeps: what a well-behaved e-paper app does.
        "once" => {
            picture(42, YELLOW);
            gfx::frame();
            log!("drawn");
            loop {
                time::sleep_ms(600_000);
            }
        }
        // Redraws the same picture every frame.
        "static" => loop {
            picture(7, WHITE);
            gfx::frame();
        },
        // A given number of frames, then a normal end.
        "frames" => {
            let (w, h) = gfx::size();
            for i in 0..n {
                gfx::fill_rect((i * 3 % w as u32) as i32, (i / 7 % h as u32) as i32, 3, 3, WHITE);
                gfx::frame();
            }
            log!("frames done {}", n);
        }
        // Reports every input event.
        "input" => {
            picture(0, GREEN);
            gfx::frame();
            loop {
                match input::wait(-1) {
                    Some(Event::TouchDown { x, y }) => log!("down {} {}", x, y),
                    Some(Event::TouchMove { x, y }) => log!("move {} {}", x, y),
                    Some(Event::TouchUp { x, y }) => log!("up {} {}", x, y),
                    Some(Event::KeyDown(k)) => log!("keydown {}", k as u32),
                    Some(Event::KeyUp(k)) => log!("keyup {}", k as u32),
                    None => {}
                }
            }
        }
        // Never yields: the watchdog's business.
        "spin" => {
            let mut x = 1u32;
            loop {
                x = core::hint::black_box(x.wrapping_mul(1664525).wrapping_add(1013904223));
            }
        }
        // CPU-bound, but polite enough for the watchdog: for the throttling tests.
        "busy" => {
            let mut x = 1u32;
            loop {
                for _ in 0..50_000 {
                    x = core::hint::black_box(x.wrapping_mul(1664525).wrapping_add(1013904223));
                }
                time::sleep_ms(0);
            }
        }
        // Sets keys, then writes into its own directory, until each fails.
        "fill" => {
            let mut keys = 0;
            while keys < 1000 && kv::set(&sfmt!(24, "key{}", keys), b"value") {
                keys += 1;
            }
            log!("fill: {} keys", keys);
            let mut total = 0usize;
            let mut files = 0;
            let err = 'outer: loop {
                let mut f = match fs::File::create(&sfmt!(32, "data/f{}.bin", files)) {
                    Ok(f) => f,
                    Err(e) => break e,
                };
                files += 1;
                for _ in 0..64 {
                    match f.write(block()) {
                        Ok(n) => total += n,
                        Err(e) => break 'outer e,
                    }
                }
            };
            log!("fill: {} bytes in {} files, then {}", total, files, err);
        }
        "tmpfill" => {
            let mut total = 0usize;
            let mut f = fs::File::create("/tmp/probe.bin").unwrap();
            let err = loop {
                match f.write(block()) {
                    Ok(n) => total += n,
                    Err(e) => break e,
                }
            };
            log!("tmpfill: {} bytes, then {}", total, err);
        }
        // What the tree looks like from inside.
        "paths" => {
            let mut buf = [0u8; 256];
            let show = |what: &str, r: m5app::Result<()>| match r {
                Ok(()) => log!("{}: ok", what),
                Err(e) => log!("{}: {}", what, e),
            };
            show("write own", fs::write("notes/a.txt", b"own"));
            show("write /tmp", fs::write("/tmp/probe.txt", b"tmp"));
            show("write /home", fs::write("/home/x.txt", b"no"));
            show("write other app", fs::write("apps/other/x.txt", b"no"));
            show("write own by full path", fs::write("/apps/probe/notes/b.txt", b"own"));
            show("remove /home file", fs::remove("home/notes.txt"));
            show("mkdir /sd", fs::mkdir("sd/x"));
            show("rename own to tmp", fs::rename("notes/a.txt", "tmp/a.txt"));
            show("rename in own", fs::rename("notes/a.txt", "notes/c.txt"));
            match fs::read_str("home/notes.txt", &mut buf) {
                Ok(s) => log!("read /home: {}", s),
                Err(e) => log!("read /home: {}", e),
            }
            match fs::read_str("dev/screen.png", &mut buf) {
                Ok(_) => log!("read dev: ok"),
                Err(e) => log!("read dev: {}", e),
            }
            match fs::list("", &mut buf) {
                Ok(s) => log!("list own: {}", s.replace('\n', " ")),
                Err(e) => log!("list own: {}", e),
            }
            match fs::list("/apps", &mut buf) {
                Ok(s) => log!("list /apps: {}", s.replace('\n', " ")),
                Err(e) => log!("list /apps: {}", e),
            }
            let n = kv::get_i32("runs").unwrap_or(0) + 1;
            kv::set_i32("runs", n);
            kv::set("ключ / key", b"v");
            log!("runs {}", n);
        }
        // As many requests as possible, as fast as possible.
        "flood" => {
            let (mut ok, mut limit, mut other) = (0, 0, 0);
            let mut buf = [0u8; 64];
            for _ in 0..300 {
                match http::get("https://flood.test/x", &mut buf) {
                    Ok(_) => ok += 1,
                    Err(Error::LIMIT) => limit += 1,
                    Err(_) => other += 1,
                }
            }
            log!("flood: {} ok, {} limited, {} failed", ok, limit, other);
        }
        // Keeps the speaker busy for as long as it can.
        "hold-speaker" => loop {
            audio::tone(440, 10_000, 80);
            if !audio::wait_timeout(2000) {
                log!("still playing");
            } else {
                log!("queue empty");
                time::sleep_ms(500);
            }
        },
        // Keeps the microphone for as long as it can.
        "hold-mic" => loop {
            match audio::record(big(), 16_000, 30_000) {
                Ok(n) => log!("recorded {}", n),
                Err(e) => {
                    log!("record: {}", e);
                    time::sleep_ms(500);
                }
            }
        },
        // Records half a second into a file and plays it back, then a resampled buffer.
        "wav" => {
            audio::tone(1000, 2000, 50);
            time::sleep_ms(200);
            // On a half-duplex board recording ends the app's own playback.
            match audio::record_file("rec/a.wav", 8000, 500) {
                Ok(ms) => log!("recorded {} ms", ms),
                Err(e) => log!("record_file: {}", e),
            }
            match fs::stat("rec/a.wav") {
                Ok(st) => log!("file {} bytes", st.size),
                Err(e) => log!("stat: {}", e),
            }
            match audio::play_file("rec/a.wav", 100) {
                Ok(()) => log!("playing"),
                Err(e) => log!("play_file: {}", e),
            }
            audio::wait();
            log!("played");
            let r = audio::play_file("/apps/probe.wasm", 100);
            log!("not a wav: {:?}", r);
            let r = audio::play_file("missing.wav", 100);
            log!("missing: {:?}", r);
            for (i, s) in big().iter_mut().enumerate().take(11_025) {
                *s = if i / 25 % 2 == 0 { 4000 } else { -4000 };
            }
            let r = audio::play_pcm(&big()[..11_025], 22_050, 50);
            audio::wait();
            log!("pcm: {:?}", r);
        }
        "power" => {
            sys::backlight(0);
            for _ in 0..5 {
                sys::vibrate(1000);
            }
            log!("power done");
            loop {
                gfx::frame();
            }
        }
        // One blocking call each, to be killed in.
        "block-sleep" => time::sleep_ms(3_600_000),
        "block-event" => {
            input::wait(-1);
        }
        "block-frame" => loop {
            picture(1, RED);
            gfx::frame();
        },
        "block-http" => {
            let mut buf = [0u8; 64];
            let r = http::get("https://hang.test/x", &mut buf);
            log!("http: {:?}", r.map(|s| s.len()));
        }
        "block-http-read" => {
            let mut resp = http::request(http::Method::Get, "https://slow.test/x", "", &[]).unwrap();
            let mut buf = [0u8; 64];
            let r = resp.read(&mut buf);
            log!("read: {:?}", r);
        }
        "block-play" => loop {
            let _ = audio::play_pcm(big(), 16_000, 50);
        },
        "block-audio-wait" => {
            audio::tone(300, 10_000, 50);
            audio::wait();
        }
        "block-record" => {
            let r = audio::record(big(), 16_000, 30_000);
            log!("record: {:?}", r);
        }
        "block-record-file" => {
            let r = audio::record_file("rec.wav", 16_000, 30_000);
            log!("record_file: {:?}", r);
        }
        "block-fs" => {
            let mut i = 0u32;
            loop {
                let name = sfmt!(24, "work/f{}.txt", i % 4);
                let _ = fs::write(&name, block());
                let mut f = fs::File::open(&name).unwrap();
                let _ = f.read(block());
                let _ = fs::stat(&name);
                let mut buf = [0u8; 64];
                let _ = fs::list("work", &mut buf);
                if i % 4 == 3 {
                    let _ = fs::remove(&name);
                }
                i += 1;
            }
        }
        "block-kv" => {
            let mut i = 0;
            loop {
                kv::set_i32("n", i);
                let _ = kv::get_i32("n");
                kv::remove("n");
                i += 1;
            }
        }
        other => {
            log!("probe: unknown mode `{}`", other);
            sys::exit(2);
        }
    }
}
m5app::app!(main, name = "probe");
