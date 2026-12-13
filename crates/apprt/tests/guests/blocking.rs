//! Exercises every blocking host call and checks the values it is resumed with.
//! Any failed check aborts with the line number; success ends with exit code 0.
//@ mem=64k
#![no_std]
#![no_main]
use m5app::prelude::*;

macro_rules! check {
    ($cond:expr) => {
        if !$cond {
            sys::abort(concat!("check failed at line ", line!(), ": ", stringify!($cond)));
        }
    };
}

fn wav(samples: &[i16]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + samples.len() as u32 * 2).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&[1, 0, 1, 0]);
    v.extend_from_slice(&8000u32.to_le_bytes());
    v.extend_from_slice(&16000u32.to_le_bytes());
    v.extend_from_slice(&[2, 0, 16, 0]);
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(samples.len() as u32 * 2).to_le_bytes());
    for s in samples {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

fn main() {
    // --- time and display
    let t0 = time::now_ms();
    time::sleep_ms(50);
    check!(time::now_ms() - t0 == 50);
    gfx::frame();
    let dt = gfx::frame();
    check!(dt == 33);

    // --- input: a timeout, then the scripted tap at t = 1000 ms
    check!(input::wait(100).is_none());
    check!(input::wait(-1) == Some(Event::TouchDown { x: 10, y: 20 }));
    check!(time::now_ms() == 1000);
    check!(input::touch() == Some((10, 20)));
    check!(input::wait(5000) == Some(Event::TouchUp { x: 10, y: 20 }));

    // --- audio
    let pcm: Vec<i16> = (0..800).map(|i| (i * 37 % 2000) as i16).collect();
    check!(audio::play_pcm(&pcm, 16000, 70).is_ok());
    check!(audio::play_pcm(&pcm, 100, 70) == Err(Error::INVAL));
    let t1 = time::now_ms();
    check!(!audio::wait_timeout(10));
    audio::wait();
    check!(time::now_ms() - t1 == 50);
    check!(audio::play_wav(&wav(&pcm[..400]), 40).is_ok());
    check!(audio::play_wav(b"not a wav file", 40) == Err(Error::INVAL));
    check!(audio::play_file("missing.wav", 50) == Err(Error::NOT_FOUND));
    check!(audio::play_file("/beep.wav", 50).is_ok());
    let mut rec = [0i16; 1600];
    check!(audio::record(&mut rec, 16000, 50) == Ok(800));
    check!(rec[0] == 8000 && rec[799] != 0 && rec[800] == 0);
    check!(audio::record_file("rec.wav", 16000, 100) == Ok(100));

    // --- files
    {
        let mut f = fs::File::create("dir/a.txt").unwrap();
        check!(f.write(b"hello world") == Ok(11));
    }
    check!(fs::stat("dir/a.txt") == Ok(fs::Stat { size: 11, is_dir: false }));
    check!(fs::stat("dir").map(|s| s.is_dir) == Ok(true));
    {
        let mut f = fs::File::open("dir/a.txt").unwrap();
        let mut b = [0u8; 5];
        check!(f.read(&mut b) == Ok(5) && &b == b"hello");
        check!(f.seek(6) == Ok(6));
        check!(f.read(&mut b) == Ok(5) && &b == b"world");
        check!(f.read(&mut b) == Ok(0));
        check!(f.seek_end(-5) == Ok(6));
        check!(f.write(b"x") == Err(Error::DENIED));
    }
    check!(fs::File::append("dir/a.txt").unwrap().write(b" again") == Ok(6));
    let mut buf = [0u8; 64];
    check!(fs::read_str("dir/a.txt", &mut buf) == Ok("hello world again"));
    check!(fs::rename("dir/a.txt", "b.txt").is_ok());
    check!(fs::mkdir("empty").is_ok());
    let listing = fs::list("", &mut buf).unwrap();
    check!(listing == "b.txt\nbeep.wav\nempty/\nrec.wav");
    let mut tiny = [0u8; 8];
    check!(fs::list("/", &mut tiny) == Ok("b.txt"));
    check!(fs::remove("b.txt").is_ok());
    check!(fs::remove("b.txt") == Err(Error::NOT_FOUND));
    check!(!fs::exists("b.txt"));
    check!(fs::File::open("../etc/passwd").err() == Some(Error::INVAL));
    check!(fs::File::open("nope").err() == Some(Error::NOT_FOUND));

    // --- settings
    check!(kv::get("volume", &mut buf).is_none());
    check!(kv::set("volume", b"11"));
    check!(kv::get_str("volume", &mut buf) == Some("11"));
    check!(kv::get_i32("volume") == Some(11));
    check!(kv::set_i32("n", -42) && kv::get_i32("n") == Some(-42));
    kv::remove("volume");
    check!(kv::get("volume", &mut buf).is_none());
    check!(!kv::set("", b"x"));

    // --- http
    let mut body = [0u8; 256];
    let json = http::get("https://example.test/data", &mut body).unwrap();
    check!(json::get(json, "a.b[2]", &mut buf) == Some("x"));
    check!(json::get_i32(json, "a.b[1]") == Some(2));
    check!(json::get_f32(json, "a.t") == Some(-3.5));
    check!(json::get_bool(json, "a.ok") == Some(true));
    check!(json::get(json, "a.zz", &mut buf).is_none());
    {
        let mut r = http::request(http::Method::Post, "http://example.test/post", "X-A: 1\nX-B: 2", b"payload").unwrap();
        check!(r.status() == 201);
        check!(r.header("content-type", &mut buf) == Some("application/json"));
        check!(r.header("x-missing", &mut buf).is_none());
        let mut part = [0u8; 4];
        check!(r.read(&mut part) == Ok(4) && &part == b"crea");
        check!(r.read_all(&mut body) == Ok(3));
    }
    check!(http::get("https://example.test/missing", &mut body) == Err(Error::IO));
    check!(http::get("https://unreachable.test/", &mut body) == Err(Error::NETWORK));
    check!(http::get("ftp://example.test/", &mut body) == Err(Error::INVAL));

    log!("blocking: all ok");
}
m5app::app!(main, name = "blocking");
