//! Runs a `.wasm` app in the TestHost and writes a PNG of the screen.
//!
//! `cargo run --release --features test-host --example apprun -- app.wasm [--frames N]
//!  [--png out.png] [--screen WxH] [--epaper] [--arg TEXT] [--tap MS,X,Y]... [--slice FUEL]`

use apprt::testhost::TestHost;
use apprt::{App, Caps, Limits, LoadOptions};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut path = None;
    let mut frames = 30u64;
    let mut png = None;
    let mut host = TestHost::new();
    let mut limits = Limits::default();
    let mut arg = String::new();
    while let Some(a) = args.next() {
        let mut val = || args.next().expect("missing value");
        match a.as_str() {
            "--frames" => frames = val().parse().expect("frames"),
            "--png" => png = Some(val()),
            "--arg" => arg = val(),
            "--slice" => limits.slice_fuel = val().parse().expect("fuel"),
            "--epaper" => host = TestHost::epaper(),
            "--screen" => {
                let v = val();
                let (w, h) = v.split_once('x').expect("WxH");
                host = TestHost::with_screen(
                    w.parse().expect("width"),
                    h.parse().expect("height"),
                    Caps::CORE2_V13,
                    "test",
                );
            }
            "--tap" => {
                let v: Vec<i64> = val()
                    .split(',')
                    .map(|p| p.parse().expect("number"))
                    .collect();
                host.tap(v[0] as u64, v[1] as i16, v[2] as i16);
            }
            _ => path = Some(a),
        }
    }
    let path = path.expect("usage: apprun app.wasm [options]");
    let wasm = std::fs::read(&path).expect("read wasm");
    let info = apprt::inspect(&wasm).expect("inspect");
    println!(
        "{path}: {} bytes, manifest {:?}, memory {:?}, {} functions",
        wasm.len(),
        info.manifest.raw(),
        info.memory,
        info.functions
    );
    let t0 = std::time::Instant::now();
    let mut app = match App::load(
        &wasm,
        LoadOptions {
            limits,
            ..Default::default()
        },
    ) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("load failed: {e}");
            std::process::exit(2);
        }
    };
    let load = t0.elapsed();
    app.set_arg(&arg);
    let t1 = std::time::Instant::now();
    let reason = host.run_frames(&mut app, frames);
    let run = t1.elapsed();
    let s = app.stats();
    println!("exit: {reason}");
    println!(
        "load {:.2} ms, run {:.2} ms: {} frames, {} fuel ({:.0} M fuel/s), {} slices, {} host calls, {} suspends, {} throttles",
        load.as_secs_f64() * 1e3,
        run.as_secs_f64() * 1e3,
        s.frames,
        s.fuel,
        s.fuel as f64 / run.as_secs_f64() / 1e6,
        s.slices,
        s.host_calls,
        s.suspends,
        s.throttles
    );
    for (level, line) in &host.logs {
        println!("log[{level:?}] {line}");
    }
    if let Some(png) = png {
        std::fs::write(&png, host.fb.to_png()).expect("write png");
        println!("wrote {png}");
    }
}
