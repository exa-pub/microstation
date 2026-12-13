//! Runs into the per-app resource quotas and checks that each one answers with the documented
//! error instead of misbehaving. The test sets small limits; see `tests/limits.rs`.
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

fn main() {
    let mut name = [0u8; 16];
    match sys::arg(&mut name) {
        "files" => {
            let files: Vec<fs::File> = (0..4).map(|i| fs::File::create(&sfmt!(8, "f{}", i)).unwrap()).collect();
            check!(fs::File::create("f4").err() == Some(Error::LIMIT));
            drop(files);
            let mut f = fs::File::create("big").unwrap();
            let chunk = [7u8; 4096];
            check!(f.write(&chunk) == Ok(4096));
            check!(f.write(&chunk) == Ok(4096));
            // Only 1808 bytes of quota are left: a short write, then the limit.
            check!(f.write(&chunk) == Ok(1808));
            check!(f.write(&chunk) == Err(Error::LIMIT));
            check!(audio::record_file("r.wav", 16000, 100) == Err(Error::LIMIT));
        }
        "http" => {
            let a = http::request(http::Method::Get, "https://example.test/data", "", &[]).unwrap();
            let mut big = http::request(http::Method::Get, "https://example.test/big", "", &[]).unwrap();
            check!(http::request(http::Method::Get, "https://example.test/data", "", &[]).err() == Some(Error::LIMIT));
            drop(a);
            let mut buf = vec![0u8; 20_000];
            check!(big.read_all(&mut buf) == Ok(20_000));
            // 10_000 bytes of the 30_000 budget are left.
            check!(big.read(&mut buf) == Ok(10_000));
            check!(big.read(&mut buf) == Err(Error::LIMIT));
            drop(big);
            for _ in 0..3 {
                check!(http::request(http::Method::Get, "https://example.test/data", "", &[]).is_ok());
            }
            // Five requests were made (the refused one does not count); the sixth is over quota.
            check!(http::request(http::Method::Get, "https://example.test/data", "", &[]).err() == Some(Error::LIMIT));
        }
        "record" => {
            let mut pcm = vec![0i16; 16000];
            // Asked for 1 s; one call is capped at 200 ms.
            check!(audio::record(&mut pcm, 16000, 1000) == Ok(3200));
            check!(audio::record(&mut pcm, 16000, 1000) == Ok(3200));
            // 100 ms of the total budget are left.
            check!(audio::record(&mut pcm, 16000, 1000) == Ok(1600));
            check!(audio::record(&mut pcm, 16000, 1000) == Err(Error::LIMIT));
        }
        "log" => {
            let long = "€".repeat(100);
            sys::log(&long);
            for i in 0..49 {
                log!("line {}", i);
            }
            time::sleep_ms(1000);
            log!("after the pause");
        }
        _ => sys::exit(2),
    }
}
m5app::app!(main, name = "quota");
