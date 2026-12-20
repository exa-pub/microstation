//! `callreplay run CAPTURE [OUT_DIR]`: the report of a capture (`OUT_DIR`: also the wire
//! frames, the decisions and the report as files, to diff two runs).
//! `callreplay synth NAME FILE`: write a synthetic capture (`bot_only`, `barge`, `half`, `loopback`).

use std::process::exit;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") if args.len() >= 2 => {
            let data = std::fs::read(&args[1]).unwrap_or_else(|e| {
                eprintln!("callreplay: {}: {e}", args[1]);
                exit(1)
            });
            let cap = callreplay::Capture::parse(&data).unwrap_or_else(|e| {
                eprintln!("callreplay: {}: {e}", args[1]);
                exit(1)
            });
            let (out, m) = callreplay::bench(&cap);
            print!("{}", m.report());
            if let Some(dir) = args.get(2) {
                std::fs::create_dir_all(dir).expect("the output directory");
                let write = |name: &str, lines: &[String]| {
                    std::fs::write(format!("{dir}/{name}"), lines.join("\n") + "\n").expect("write")
                };
                write("wire.txt", &out.wire);
                write("decisions.txt", &out.decisions);
                write("report.txt", &[m.report()]);
            }
        }
        Some("synth") if args.len() == 3 => {
            let Some(cap) = callreplay::synth::by_name(&args[1]) else {
                eprintln!(
                    "callreplay: no synthetic capture {} (one of {:?})",
                    args[1],
                    callreplay::synth::NAMES
                );
                exit(2)
            };
            std::fs::write(&args[2], cap.to_bytes()).expect("write");
        }
        _ => {
            eprintln!("usage: callreplay run CAPTURE [OUT_DIR] | callreplay synth NAME FILE");
            exit(2)
        }
    }
}
