//! Parks in the blocking call named by the launch argument (the test host makes that call hang)
//! and reports if it ever returns. Used to test kills while an app is blocked.
#![no_std]
#![no_main]
use m5app::prelude::*;

fn main() {
    let mut name_buf = [0u8; 32];
    let name = sys::arg(&mut name_buf);
    let mut buf = [0u8; 64];
    let mut samples = [0i16; 32];
    // Something to leak: these stay open while the app is parked.
    let mut file = fs::File::open_with("keep.txt", fs::READ | fs::WRITE | fs::CREATE).unwrap();
    let mut resp = http::request(http::Method::Get, "https://example.test/data", "", &[]).unwrap();
    match name {
        "sleep_ms" => time::sleep_ms(1000),
        "present" => {
            gfx::frame();
        }
        "wait_event" => {
            input::wait(-1);
        }
        "play_pcm" => {
            let _ = audio::play_pcm(&samples, 16000, 50);
        }
        "play_file" => {
            let _ = audio::play_file("keep.txt", 50);
        }
        "audio_wait" => audio::wait(),
        "record" => {
            let _ = audio::record(&mut samples, 16000, 10);
        }
        "record_file" => {
            let _ = audio::record_file("r.wav", 16000, 10);
        }
        "fs_open" => {
            let _ = fs::File::open("keep.txt");
        }
        "fs_read" => {
            let _ = file.read(&mut buf);
        }
        "fs_write" => {
            let _ = file.write(b"data");
        }
        "fs_seek" => {
            let _ = file.seek(0);
        }
        "fs_close" => drop(fs::File::open("keep.txt").unwrap()),
        "fs_remove" => {
            let _ = fs::remove("x");
        }
        "fs_mkdir" => {
            let _ = fs::mkdir("d");
        }
        "fs_rename" => {
            let _ = fs::rename("a", "b");
        }
        "fs_stat" => {
            let _ = fs::stat("keep.txt");
        }
        "fs_list" => {
            let _ = fs::list("", &mut buf);
        }
        "kv_get" => {
            let _ = kv::get("k", &mut buf);
        }
        "kv_set" => {
            let _ = kv::set("k", b"v");
        }
        "kv_remove" => kv::remove("k"),
        "http_request" => {
            let _ = http::get("https://example.test/data", &mut buf);
        }
        "http_read" => {
            let _ = resp.read(&mut buf);
        }
        "http_close" => drop(http::request(http::Method::Get, "https://example.test/data", "", &[]).unwrap()),
        _ => sys::abort("unknown blocking call"),
    }
    log!("returned from {}", name);
    sys::exit(1);
}
m5app::app!(main, name = "blockers");
