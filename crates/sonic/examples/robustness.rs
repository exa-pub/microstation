//! Runs the robustness matrix and prints a Markdown report.
//!
//! `cargo run --release --features sim --example robustness -- [trials] [filter] [chime|classic]`
//!
//! Without a modem: the chime into the chime's receiver. With one: that modem's sound into the
//! station's receiver (both receivers at once).
use sonic::sim::*;
use sonic::Modem;
use std::sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let trials: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100);
    let filter = args.get(2).cloned().unwrap_or_default();
    let dual = match args.get(3).map(|s| s.as_str()) {
        None => None,
        Some("chime") => Some(Modem::Chime),
        Some("classic") => Some(Modem::Classic),
        Some(m) => panic!("unknown modem {m}"),
    };
    // seeds depend on the position in the full list, so a filtered run
    // reproduces exactly the rows of the full report (and of the test)
    let list: Vec<(usize, Scenario)> =
        scenarios().into_iter().enumerate().filter(|(_, s)| s.name.contains(&filter) || s.group.contains(&filter)).collect();
    let results = Arc::new(Mutex::new(vec![(0usize, 0usize, 0usize, 0usize, 0f32); list.len()]));
    let next = Arc::new(AtomicUsize::new(0));
    let list = Arc::new(list);
    let threads: Vec<_> = (0..std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4))
        .map(|_| {
            let (list, results, next) = (list.clone(), results.clone(), next.clone());
            std::thread::spawn(move || loop {
                let job = next.fetch_add(1, Ordering::SeqCst);
                let (si, t) = (job / trials, job % trials);
                if si >= list.len() {
                    break;
                }
                let (index, s) = &list[si];
                let mut rng = SimRng::new((*index as u64 + 1) * 1_000_003 + t as u64);
                let r = match dual {
                    None => run_trial(&s.channel, s.len, &mut rng),
                    Some(m) => run_trial_dual(m, &s.channel, s.len, &mut rng),
                };
                let mut res = results.lock().unwrap();
                let e = &mut res[si];
                e.0 += r.ok as usize;
                e.1 += r.wrong as usize;
                if let Some(i) = r.info {
                    e.2 += i.corrected as usize;
                    e.3 += (i.erased > 0) as usize + 1000 * i.combined as usize;
                    e.4 += i.snr_db;
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let res = results.lock().unwrap();
    let mut group = "";
    for ((_, s), r) in list.iter().zip(res.iter()) {
        if s.group != group {
            group = s.group;
            println!("\n**{group}**\n");
            println!("| scenario | frame | success | avg. RS corrections | needed erasures | avg. tone SNR |");
            println!("|---|---|---|---|---|---|");
        }
        let ok = r.0.max(1) as f32;
        println!(
            "| {} | {} B | {}/{} ({:.0} %){} | {:.1} | {} | {:.0} dB |",
            s.name,
            s.len,
            r.0,
            trials,
            100.0 * r.0 as f32 / trials as f32,
            if r.1 > 0 { format!(" **{} wrong**", r.1) } else { String::new() },
            r.2 as f32 / ok,
            r.3,
            r.4 / ok
        );
    }
}
