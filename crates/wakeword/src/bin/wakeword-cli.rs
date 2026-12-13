//! Host tool around the detector: run it over WAV files, evaluate a folder or manifest of
//! recordings, dump features and scores, time it.
//!
//! ```text
//! wakeword-cli info   [--model m.wwm]
//! wakeword-cli detect <file.wav> [options] [--trace scores.csv]
//! wakeword-cli eval   <dir | manifest.tsv> [options] [--json]
//! wakeword-cli features <file.wav> <out.i8>          (raw int8, 32 per frame)
//! wakeword-cli bench  <file.wav> [options]
//!
//! options: --model <file.wwm>   weights (default: the built-in model)
//!          --sensitivity relaxed|default|strict      --threshold <1..255>
//!          --no-gate            --chunk <samples> (default 320)     --batch <1..4> network steps per batch
//!          --window <seconds>   eval: a positive counts if a detection falls inside the file
//!                               (default) or, with a manifest giving `end=<s>`, within this
//!                               many seconds after the phrase end (default 0.8)
//! ```
//!
//! `eval` input: a directory with `positive/`, `negative/` and optionally `confusable/<phrase>/`
//! sub-folders of WAV files, or a tab-separated manifest `path<TAB>label[<TAB>end=<seconds>]`
//! with label `positive`, `negative` or `confusable:<phrase>` (paths relative to the manifest).
//! WAV files must be 16 kHz, 16-bit PCM (mono, or more channels which are averaged).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use wakeword::{
    Config, Detection, Detector, Frontend, GateConfig, Model, Sensitivity, HOP, N_MEL, SAMPLE_RATE,
};

struct Opts {
    model: Option<PathBuf>,
    cfg: Config,
    chunk: usize,
    trace: Option<PathBuf>,
    json: bool,
    window: f64,
    args: Vec<String>,
}

fn parse_opts(mut it: impl Iterator<Item = String>) -> Result<Opts, String> {
    let mut o = Opts {
        model: None,
        cfg: Config::default(),
        chunk: HOP,
        trace: None,
        json: false,
        window: 0.8,
        args: Vec::new(),
    };
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--model" => o.model = Some(PathBuf::from(val("--model")?)),
            "--sensitivity" => {
                o.cfg.sensitivity = match val("--sensitivity")?.as_str() {
                    "relaxed" => Sensitivity::Relaxed,
                    "default" => Sensitivity::Default,
                    "strict" => Sensitivity::Strict,
                    other => return Err(format!("unknown sensitivity {other}")),
                }
            }
            "--threshold" => {
                o.cfg.threshold = Some(
                    val("--threshold")?
                        .parse()
                        .map_err(|_| "bad --threshold".to_string())?,
                )
            }
            "--no-gate" => {
                o.cfg.gate = GateConfig {
                    enabled: false,
                    ..o.cfg.gate
                }
            }
            "--batch" => {
                o.cfg.batch_steps = val("--batch")?
                    .parse()
                    .map_err(|_| "bad --batch".to_string())?
            }
            "--chunk" => {
                o.chunk = val("--chunk")?
                    .parse::<usize>()
                    .map_err(|_| "bad --chunk".to_string())?
                    .max(1)
            }
            "--trace" => o.trace = Some(PathBuf::from(val("--trace")?)),
            "--window" => {
                o.window = val("--window")?
                    .parse()
                    .map_err(|_| "bad --window".to_string())?
            }
            "--json" => o.json = true,
            _ if a.starts_with("--") => return Err(format!("unknown option {a}")),
            _ => o.args.push(a),
        }
    }
    Ok(o)
}

fn load_model(o: &Opts) -> Result<Model, String> {
    match &o.model {
        None => Model::parse(wakeword::models::DEFAULT).map_err(|e| e.to_string()),
        Some(p) => {
            let bytes = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
            Model::parse(Box::leak(bytes.into_boxed_slice()))
                .map_err(|e| format!("{}: {e}", p.display()))
        }
    }
}

/// Minimal RIFF/WAVE reader: PCM 16-bit, 16 kHz, channels averaged.
fn read_wav(path: &Path) -> Result<Vec<i16>, String> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let err = |m: &str| format!("{}: {m}", path.display());
    if b.len() < 12 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err(err("not a RIFF/WAVE file"));
    }
    let mut at = 12;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    while at + 8 <= b.len() {
        let id = &b[at..at + 4];
        let len = u32::from_le_bytes([b[at + 4], b[at + 5], b[at + 6], b[at + 7]]) as usize;
        let body = at + 8;
        let end = body.saturating_add(len).min(b.len());
        if id == b"fmt " && len >= 16 && end - body >= 16 {
            let f = &b[body..];
            fmt = Some((
                u16::from_le_bytes([f[0], f[1]]),
                u16::from_le_bytes([f[2], f[3]]),
                u32::from_le_bytes([f[4], f[5], f[6], f[7]]),
                u16::from_le_bytes([f[14], f[15]]),
            ));
        } else if id == b"data" {
            let (tag, ch, rate, bits) = fmt.ok_or_else(|| err("data chunk before fmt chunk"))?;
            if !(tag == 1 || tag == 0xFFFE) || bits != 16 || ch == 0 {
                return Err(err("only 16-bit PCM is supported"));
            }
            if rate != SAMPLE_RATE {
                return Err(err(&format!(
                    "sample rate is {rate} Hz, need 16000 (convert with `ffmpeg -ar 16000 -ac 1`)"
                )));
            }
            let ch = ch as usize;
            let out = b[body..end]
                .chunks_exact(2 * ch)
                .map(|fr| {
                    let s: i32 = fr
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|s| i16::from_le_bytes(*s) as i32)
                        .sum();
                    (s / ch as i32) as i16
                })
                .collect();
            return Ok(out);
        }
        at = body + len + (len & 1);
    }
    Err(err("no data chunk"))
}

struct Run {
    detections: Vec<Detection>,
    max_score: u8,
    frames: u32,
    open_frames: u32,
}

fn run_file(model: Model, o: &Opts, pcm: &[i16], mut trace: Option<&mut String>) -> Run {
    let mut det = Detector::with_model(model, o.cfg);
    let mut detections = Vec::new();
    let mut max_score = 0u8;
    let mut on_trace = |t: &wakeword::Trace| {
        max_score = max_score.max(t.score);
        if let Some(out) = trace.as_deref_mut() {
            let _ = writeln!(
                out,
                "{:.2},{},{},{},{},{}",
                (t.frame as f64 + 1.0) * HOP as f64 / SAMPLE_RATE as f64,
                t.level_q8,
                t.active_channels,
                t.gate_open as u8,
                t.raw.map_or(-1, |v| v as i32),
                t.score
            );
        }
    };
    for c in pcm.chunks(o.chunk) {
        detections.extend(det.push_traced(c, &mut on_trace));
    }
    detections.extend(det.flush_traced(&mut on_trace));
    let st = det.gate_stats();
    Run {
        detections,
        max_score,
        frames: st.frames,
        open_frames: st.open_frames,
    }
}

fn cmd_info(o: &Opts) -> Result<(), String> {
    let m = load_model(o)?;
    let ops = m.operating_points();
    println!(
        "model: {} bytes, {} multiply-adds per step, stride {} frames",
        m.size_bytes(),
        m.macs_per_step(),
        m.stride()
    );
    println!(
        "streaming state: {} bytes of {}",
        m.state_bytes(),
        wakeword::MAX_STATE
    );
    println!(
        "receptive field: {} frames = {:.2} s",
        m.receptive_frames(),
        m.receptive_frames() as f64 * 0.02
    );
    println!(
        "thresholds relaxed/default/strict: {}/{}/{}, smoothing {} steps",
        ops.thresholds[0], ops.thresholds[1], ops.thresholds[2], ops.smooth
    );
    println!(
        "size_of::<Detector>() = {} bytes, size_of::<Frontend>() = {} bytes",
        core::mem::size_of::<Detector>(),
        core::mem::size_of::<Frontend>()
    );
    Ok(())
}

fn cmd_detect(o: &Opts) -> Result<(), String> {
    let path = o.args.first().ok_or("detect: which file?")?;
    let model = load_model(o)?;
    let pcm = read_wav(Path::new(path))?;
    let mut csv = String::from("time_s,level_q8,active_channels,gate,raw,score\n");
    let run = run_file(model, o, &pcm, o.trace.as_ref().map(|_| &mut csv));
    for d in &run.detections {
        println!(
            "detection at {:.2} s, score {} (threshold {})",
            d.position as f64 / SAMPLE_RATE as f64,
            d.score,
            d.threshold
        );
    }
    println!(
        "{}: {:.1} s, {} detection(s), peak score {}, network ran on {} % of the frames",
        path,
        pcm.len() as f64 / SAMPLE_RATE as f64,
        run.detections.len(),
        run.max_score,
        if run.frames == 0 {
            0
        } else {
            run.open_frames as u64 * 100 / run.frames as u64
        }
    );
    if let Some(p) = &o.trace {
        std::fs::write(p, csv).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    Ok(())
}

struct Item {
    path: PathBuf,
    label: String,
    end: Option<f64>,
}

fn wavs_in(dir: &Path, label: &str, out: &mut Vec<Item>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            if label == "confusable" {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                wavs_in(&p, &format!("confusable:{name}"), out);
            } else {
                wavs_in(&p, label, out);
            }
        } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")) {
            out.push(Item {
                path: p,
                label: label.to_string(),
                end: None,
            });
        }
    }
}

fn collect(target: &Path) -> Result<Vec<Item>, String> {
    let mut items = Vec::new();
    if target.is_dir() {
        for label in ["positive", "negative", "confusable"] {
            wavs_in(&target.join(label), label, &mut items);
        }
        if items.is_empty() {
            return Err(format!(
                "{}: no positive/ negative/ confusable/ folders with WAV files",
                target.display()
            ));
        }
    } else {
        let text =
            std::fs::read_to_string(target).map_err(|e| format!("{}: {e}", target.display()))?;
        let base = target.parent().unwrap_or(Path::new("."));
        for line in text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        {
            let mut f = line.split('\t');
            let (Some(p), Some(label)) = (f.next(), f.next()) else {
                return Err(format!("bad manifest line: {line}"));
            };
            let end = f.find_map(|x| x.strip_prefix("end=").and_then(|v| v.parse().ok()));
            items.push(Item {
                path: base.join(p),
                label: label.to_string(),
                end,
            });
        }
    }
    Ok(items)
}

fn cmd_eval(o: &Opts) -> Result<(), String> {
    let target = o.args.first().ok_or("eval: which directory or manifest?")?;
    let model = load_model(o)?;
    let items = collect(Path::new(target))?;
    // label -> (files, files with a detection, detections, seconds)
    let mut stats: std::collections::BTreeMap<String, (u32, u32, u32, f64)> = Default::default();
    let mut frames = 0u64;
    let mut open = 0u64;
    let mut latency = Vec::new();
    for it in &items {
        let pcm = read_wav(&it.path)?;
        let run = run_file(model, o, &pcm, None);
        frames += run.frames as u64;
        open += run.open_frames as u64;
        let e = stats.entry(it.label.clone()).or_default();
        e.0 += 1;
        e.3 += pcm.len() as f64 / SAMPLE_RATE as f64;
        let hits = match (it.label.as_str(), it.end) {
            ("positive", Some(end)) => {
                let h: Vec<_> = run
                    .detections
                    .iter()
                    .map(|d| d.position as f64 / SAMPLE_RATE as f64 - end)
                    .filter(|&dt| dt > -1.5 && dt <= o.window)
                    .collect();
                if let Some(&dt) = h.first() {
                    latency.push(dt);
                }
                h.len() as u32
            }
            _ => run.detections.len() as u32,
        };
        e.2 += hits;
        if hits > 0 {
            e.1 += 1;
        }
    }
    let duty = if frames == 0 {
        0.0
    } else {
        open as f64 * 100.0 / frames as f64
    };
    if o.json {
        let mut s = String::from("{\"labels\":{");
        for (i, (label, (n, hit, dets, secs))) in stats.iter().enumerate() {
            let _ = write!(s, "{}\"{}\":{{\"files\":{n},\"files_detected\":{hit},\"detections\":{dets},\"seconds\":{secs:.2}}}", if i > 0 { "," } else { "" }, label.replace('"', "'"));
        }
        let _ = write!(s, "}},\"network_duty_percent\":{duty:.1}}}");
        println!("{s}");
        return Ok(());
    }
    println!(
        "{:<34} {:>6} {:>9} {:>10} {:>9}",
        "label", "files", "detected", "detections", "hours"
    );
    for (label, (n, hit, dets, secs)) in &stats {
        println!(
            "{:<34} {:>6} {:>9} {:>10} {:>9.3}",
            label,
            n,
            hit,
            dets,
            secs / 3600.0
        );
    }
    if let Some((n, hit, _, _)) = stats.get("positive") {
        println!(
            "positives: {hit}/{n} detected = {:.1} % (false-reject rate {:.1} %)",
            *hit as f64 * 100.0 / *n as f64,
            100.0 - *hit as f64 * 100.0 / *n as f64
        );
        if !latency.is_empty() {
            latency.sort_by(|a, b| a.total_cmp(b));
            println!(
                "latency after the phrase end: median {:.2} s, 90 % within {:.2} s",
                latency[latency.len() / 2],
                latency[latency.len() * 9 / 10]
            );
        }
    }
    if let Some((_, _, dets, secs)) = stats.get("negative") {
        println!(
            "negatives: {dets} false accepts in {:.2} h = {:.2} per hour",
            secs / 3600.0,
            *dets as f64 / (secs / 3600.0).max(1e-9)
        );
    }
    let (cn, ch) = stats
        .iter()
        .filter(|(l, _)| l.starts_with("confusable"))
        .fold((0, 0), |a, (_, s)| (a.0 + s.0, a.1 + s.1));
    if cn > 0 {
        println!(
            "confusables: {ch}/{cn} triggered = {:.1} %",
            ch as f64 * 100.0 / cn as f64
        );
    }
    println!("network ran on {duty:.1} % of the frames");
    Ok(())
}

fn cmd_features(o: &Opts) -> Result<(), String> {
    let (Some(inp), Some(out)) = (o.args.first(), o.args.get(1)) else {
        return Err("features: <file.wav> <out.i8>".into());
    };
    let pcm = read_wav(Path::new(inp))?;
    let mut fe = Frontend::new();
    let mut feat = [0i8; N_MEL];
    let mut bytes = Vec::new();
    let mut rest = &pcm[..];
    while !rest.is_empty() {
        let (used, info) = fe.push(rest, &mut feat);
        rest = &rest[used..];
        if info.is_some() {
            bytes.extend(feat.iter().map(|&v| v as u8));
        }
    }
    std::fs::write(out, &bytes).map_err(|e| format!("{out}: {e}"))?;
    println!("{} frames", bytes.len() / N_MEL);
    Ok(())
}

fn cmd_bench(o: &Opts) -> Result<(), String> {
    let path = o.args.first().ok_or("bench: which file?")?;
    let model = load_model(o)?;
    let pcm = read_wav(Path::new(path))?;
    let secs = pcm.len() as f64 / SAMPLE_RATE as f64;
    let reps = ((600.0 / secs.max(0.1)) as usize).clamp(1, 500);
    let t = Instant::now();
    let mut n = 0;
    for _ in 0..reps {
        n += run_file(model, o, &pcm, None).detections.len();
    }
    let dt = t.elapsed().as_secs_f64();
    println!(
        "{:.1} s of audio x {reps}: {:.3} s, {:.0}x real time on this host ({} detections)",
        secs,
        dt,
        secs * reps as f64 / dt,
        n
    );
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let res = parse_opts(args).and_then(|o| match cmd.as_str() {
        "info" => cmd_info(&o),
        "detect" => cmd_detect(&o),
        "eval" => cmd_eval(&o),
        "features" => cmd_features(&o),
        "bench" => cmd_bench(&o),
        _ => Err("usage: wakeword-cli info|detect|eval|features|bench ... (see the source header or the README)".into()),
    });
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("wakeword-cli: {e}");
            ExitCode::FAILURE
        }
    }
}
