//! The command language of the simulator: one command per line, from a script file and/or a
//! TCP control connection. See `README.md` for the list.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write as _;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use station::platform::{Key, LinkStatus};
use stationsim::{offload, password_sound, read_png, Ap, Ctl, World};

use crate::audio::{self, Wav};

/// A host command that runs longer than this is killed and fails the script.
const HOST_TIMEOUT: Duration = Duration::from_secs(300);

/// The variables commands set. They can be large (a command's whole output), so unlike the
/// others they are not put into the environment of host commands.
const RESULT_VARS: [&str; 4] = ["out", "qr", "log", "rest"];

/// Where the mock network serves a file of the update source: the key of
/// `NetWorld::files` (`update.sim:80/fw/<board>/<file>`).
pub fn update_site(world: &World, file: &str) -> String {
    format!(
        "update.sim:80/fw/{}/{file}",
        stationsim::board_id(&world.caps)
    )
}

/// What the runner should do after a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Continue,
    /// Power-cycle the station (the world and the settings store stay).
    Restart,
    Quit,
}

/// Lines waiting on the control socket, with the connection to answer on.
pub type ControlQueue = Arc<Mutex<VecDeque<(String, TcpStream)>>>;

pub struct Script {
    lines: Vec<(usize, String)>,
    pos: usize,
    /// Variables for `$NAME`: set by `--var`, by `set`, and by the commands that remember
    /// something (`qr`, `out`, `log`, `rest`).
    vars: BTreeMap<String, String>,
    /// Where in the log the station's current run began (`expect-log` looks from here).
    log_from: usize,
    out_dir: PathBuf,
    control: Option<ControlQueue>,
    verbose: bool,
    /// Where `speaker-wav` begins: a playback (an index into what the speaker played) and a
    /// sample in it.
    speaker_from: (usize, usize),
}

/// Split a line into words; double quotes group, `\"` and `\\` escape inside them.
pub fn words(line: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut quoted = false;
    let mut it = line.chars();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                quoted = !quoted;
                have = true;
            }
            '\\' if quoted => cur.push(it.next().ok_or("dangling backslash")?),
            '#' if !quoted && !have => break,
            c if c.is_whitespace() && !quoted => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                cur.push(c);
                have = true;
            }
        }
    }
    if quoted {
        return Err("unterminated quote".into());
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

fn num<T: std::str::FromStr>(w: &[String], i: usize, what: &str) -> Result<T, String> {
    w.get(i)
        .ok_or_else(|| format!("missing {what}"))?
        .parse()
        .map_err(|_| format!("bad {what}: {:?}", w[i]))
}

fn arg<'a>(w: &'a [String], i: usize, what: &str) -> Result<&'a str, String> {
    w.get(i)
        .map(|s| s.as_str())
        .ok_or_else(|| format!("missing {what}"))
}

fn is_name_start(c: char) -> bool {
    c == '_' || c.is_ascii_alphabetic()
}

fn is_name_char(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

/// True for a name `$NAME` can refer to: a letter or `_`, then letters, digits and `_`.
pub fn is_var_name(name: &str) -> bool {
    name.starts_with(is_name_start) && name.chars().all(is_name_char)
}

/// Replace `$NAME` and `${NAME}` with what `lookup` knows; `$$` is a literal `$`, and so is a
/// `$` that no name follows. An unknown variable is an error (a typo must not become "").
pub fn expand(text: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, used) = if let Some(more) = after.strip_prefix('$') {
            out.push('$');
            rest = more;
            continue;
        } else if let Some(braced) = after.strip_prefix('{') {
            let end = braced.find('}').ok_or("`${` without `}`")?;
            if !is_var_name(&braced[..end]) {
                return Err(format!("bad variable name in ${{{}}}", &braced[..end]));
            }
            (&braced[..end], end + 2)
        } else {
            let len = after.find(|c| !is_name_char(c)).unwrap_or(after.len());
            if len == 0 || !after.starts_with(is_name_start) {
                out.push('$');
                rest = after;
                continue;
            }
            (&after[..len], len)
        };
        out.push_str(&lookup(name).ok_or_else(|| format!("unknown variable ${name}"))?);
        rest = &after[used..];
    }
    out.push_str(rest);
    Ok(out)
}

/// What a host command left behind.
struct HostOutput {
    /// The exit status; `None` if a signal ended it.
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Run `sh -c command` in `dir` and wait for it (blocking: call it through `offload`).
fn run_host(
    command: &str,
    dir: &Path,
    env: &BTreeMap<String, String>,
) -> Result<HostOutput, String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start sh in {}: {e}", dir.display()))?;
    // both pipes are drained while the command runs: a full pipe would stop it
    fn drain(
        pipe: Option<impl std::io::Read + Send + 'static>,
    ) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut all = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut all);
            }
            all
        })
    }
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let deadline = Instant::now() + HOST_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "still running after {} s: killed",
                    HOST_TIMEOUT.as_secs()
                ));
            }
            Err(e) => return Err(format!("cannot wait for the command: {e}")),
        }
    };
    let text = |h: std::thread::JoinHandle<Vec<u8>>| {
        String::from_utf8_lossy(&h.join().unwrap_or_default()).into_owned()
    };
    Ok(HostOutput {
        code: status.code(),
        stdout: text(stdout),
        stderr: text(stderr),
    })
}

/// The last few lines of a command's stderr, for an error message.
fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    lines[lines.len().saturating_sub(6)..].join(" | ")
}

/// Compare two PNG files pixel by pixel at the panel's colour depth (RGB565), whatever their
/// encoding.
fn png_equal(a: &Path, b: &Path) -> Result<(), String> {
    let load = |p: &Path| read_png(p).ok_or_else(|| format!("{}: not a readable PNG", p.display()));
    let ((wa, ha, pa), (wb, hb, pb)) = (load(a)?, load(b)?);
    if (wa, ha) != (wb, hb) {
        return Err(format!("the sizes differ: {wa}x{ha} and {wb}x{hb}"));
    }
    let panel = |c: &[u8; 3]| uikit::Color::rgb(c[0], c[1], c[2]).0;
    let (pa, pb) = (pa.as_chunks::<3>().0, pb.as_chunks::<3>().0);
    let differ: Vec<usize> = (0..pa.len())
        .filter(|&i| panel(&pa[i]) != panel(&pb[i]))
        .collect();
    match differ.first() {
        None => Ok(()),
        Some(&i) => Err(format!(
            "{} of {} pixels differ, the first at {},{}: #{:02x}{:02x}{:02x} and #{:02x}{:02x}{:02x}",
            differ.len(),
            pa.len(),
            i % wa,
            i / wa,
            pa[i][0],
            pa[i][1],
            pa[i][2],
            pb[i][0],
            pb[i][1],
            pb[i][2]
        )),
    }
}

impl Script {
    pub fn new(
        text: &str,
        out_dir: PathBuf,
        control: Option<ControlQueue>,
        verbose: bool,
        vars: BTreeMap<String, String>,
    ) -> Self {
        Self {
            lines: text
                .lines()
                .enumerate()
                .map(|(i, l)| (i + 1, l.trim().to_string()))
                .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'))
                .collect(),
            pos: 0,
            vars,
            log_from: 0,
            out_dir,
            control,
            verbose,
            speaker_from: (0, 0),
        }
    }

    /// Queue a 16 kHz sound for the microphone; returns its length in milliseconds.
    fn hear(&self, world: &World, pcm: Vec<i16>) -> u64 {
        let ms = pcm.len() as u64 * 1000 / audio::RATE as u64;
        // (the simulated microphone converts to the rate of whoever captures)
        world.mic_play_at(&pcm, audio::RATE);
        ms
    }

    /// The station is about to start (again): `expect-log` and `expect-no-log` look at what it
    /// logs from now on.
    pub fn booting(&mut self) {
        self.log_from = stationsim::log_lines().len();
    }

    fn path(&self, name: &str) -> PathBuf {
        let p = PathBuf::from(name);
        if p.is_absolute() {
            p
        } else {
            self.out_dir.join(p)
        }
    }

    /// Run commands until one asks for a restart or to quit, or one fails.
    pub async fn run(&mut self, ctl: &Ctl<'_>) -> Result<Step, String> {
        loop {
            if self.pos < self.lines.len() {
                let (no, line) = self.lines[self.pos].clone();
                if self.verbose {
                    eprintln!("[script:{no}] {line}");
                }
                // advance first: a command that restarts the station must not run again
                self.pos += 1;
                match self.exec(ctl, &line).await {
                    Ok((step, detail)) => {
                        // what a command found out (a position, a level) belongs in the log;
                        // the output of `host` and the line of `wait-log` are there already
                        let said = line.starts_with("host") || line.starts_with("wait-log");
                        if self.verbose && !detail.is_empty() && !said {
                            eprintln!("[script:{no}] = {detail}");
                        }
                        if step != Step::Continue {
                            return Ok(step);
                        }
                    }
                    Err(e) => return Err(format!("line {no}: {line}: {e}")),
                }
                continue;
            }
            let Some(queue) = self.control.clone() else {
                return Ok(Step::Quit);
            };
            let next = queue.lock().unwrap().pop_front();
            match next {
                None => ctl.sleep(20).await,
                Some((line, mut conn)) => {
                    let r = self.exec(ctl, &line).await;
                    // one line per answer, whatever the detail contains
                    let one_line = |s: &str| s.trim_end().replace('\n', "\\n");
                    let reply = match &r {
                        Ok((_, detail)) if detail.is_empty() => "ok\n".to_string(),
                        Ok((_, detail)) => format!("ok {}\n", one_line(detail)),
                        Err(e) => format!("err {}\n", one_line(e)),
                    };
                    let _ = conn.write_all(reply.as_bytes());
                    match r {
                        Ok((Step::Continue, _)) | Err(_) => {}
                        Ok((step, _)) => return Ok(step),
                    }
                }
            }
        }
    }

    /// The value of a variable: what a command or `--var` set, else the process environment.
    fn var(&self, name: &str) -> Option<String> {
        self.vars
            .get(name)
            .cloned()
            .or_else(|| std::env::var(name).ok())
    }

    fn set(&mut self, name: &str, value: impl Into<String>) {
        self.vars.insert(name.to_string(), value.into());
    }

    /// `host CMD…`: run a command of the host without stopping the simulation.
    async fn host(&mut self, command: &str) -> Result<String, String> {
        if command.is_empty() {
            return Err("missing command".into());
        }
        let command = expand(command, |n| self.var(n))?;
        let dir = self.out_dir.clone();
        let mut env = self.vars.clone();
        env.retain(|name, _| !RESULT_VARS.contains(&name.as_str()));
        let done = offload(move || run_host(&command, &dir, &env)).await?;
        if self.verbose {
            for l in done.stdout.lines() {
                eprintln!("[host] {l}");
            }
            for l in done.stderr.lines() {
                eprintln!("[host!] {l}");
            }
        }
        let out = done.stdout.trim().to_string();
        self.set("out", out.clone());
        match done.code {
            Some(0) => Ok(out),
            Some(code) => Err(format!("exit status {code}: {}", tail(&done.stderr))),
            None => Err(format!("ended by a signal: {}", tail(&done.stderr))),
        }
    }

    /// Execute one command; returns what to do next and a detail string for the control reply.
    async fn exec(&mut self, ctl: &Ctl<'_>, line: &str) -> Result<(Step, String), String> {
        // `host` hands the rest of the line to the shell as it is (after `$NAME` expansion)
        if let Some(rest) = line.trim_start().strip_prefix("host") {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                return Ok((Step::Continue, self.host(rest.trim()).await?));
            }
        }
        let w = words(line)?
            .iter()
            .map(|word| expand(word, |n| self.var(n)))
            .collect::<Result<Vec<String>, String>>()?;
        let Some(cmd) = w.first() else {
            return Ok((Step::Continue, String::new()));
        };
        let world = ctl.world;
        let ok = |s: String| Ok((Step::Continue, s));
        match cmd.as_str() {
            "echo" => {
                eprintln!("{}", w[1..].join(" "));
                ok(String::new())
            }
            "wait" => {
                ctl.sleep(num(&w, 1, "milliseconds")?).await;
                ok(String::new())
            }
            "wait-log" => {
                let (ms, text) = (num(&w, 1, "timeout")?, arg(&w, 2, "text")?);
                match ctl.wait_log(text, ms).await {
                    Some(l) => {
                        let after = l.find(text).map_or("", |i| &l[i + text.len()..]);
                        self.set("rest", after.trim());
                        self.set("log", l.clone());
                        ok(l)
                    }
                    None => Err(format!("no log line with {text:?} within {ms} ms")),
                }
            }
            "wait-text" => {
                let (ms, text) = (num(&w, 1, "timeout")?, arg(&w, 2, "text")?);
                if ctl.wait_text(text, ms).await {
                    ok(String::new())
                } else {
                    Err(format!(
                        "{text:?} did not appear on the screen within {ms} ms"
                    ))
                }
            }
            "wait-no-text" => {
                let (ms, text) = (num(&w, 1, "timeout")?, arg(&w, 2, "text")?);
                if ctl.wait_until(ms, || !ctl.sees(text)).await {
                    ok(String::new())
                } else {
                    Err(format!("{text:?} is still on the screen after {ms} ms"))
                }
            }
            "expect-text" | "expect-no-text" => {
                let text = arg(&w, 1, "text")?;
                if ctl.sees(text) == (cmd == "expect-text") {
                    ok(String::new())
                } else if cmd == "expect-text" {
                    Err(format!("{text:?} is not on the screen"))
                } else {
                    Err(format!("{text:?} is on the screen"))
                }
            }
            "find-text" => {
                let hits = ctl.find_text(arg(&w, 1, "text")?);
                // the first place, for commands that look around it (`ink`)
                for (name, value) in [("x", 0), ("y", 1), ("w", 2), ("h", 3)] {
                    match hits.first() {
                        Some(r) => self.set(name, [r.x, r.y, r.w, r.h][value].to_string()),
                        None => drop(self.vars.remove(name)),
                    }
                }
                ok(hits
                    .iter()
                    .map(|r| format!("{},{},{},{}", r.x, r.y, r.w, r.h))
                    .collect::<Vec<_>>()
                    .join(" "))
            }
            "ink" => {
                let glass = ctl.glass();
                let (x, y, w, h) = (
                    num::<usize>(&w, 1, "x")?,
                    num::<usize>(&w, 2, "y")?,
                    num::<usize>(&w, 3, "width")?,
                    num::<usize>(&w, 4, "height")?,
                );
                let (x1, y1) = ((x + w).min(glass.w), (y + h).min(glass.h));
                if x >= x1 || y >= y1 {
                    return Err(format!(
                        "the rectangle is not on the {}x{} glass",
                        glass.w, glass.h
                    ));
                }
                let mut colours: BTreeMap<u16, usize> = BTreeMap::new();
                for row in y..y1 {
                    for px in &glass.px[row * glass.w + x..row * glass.w + x1] {
                        *colours.entry(*px).or_default() += 1;
                    }
                }
                // the most common colour is the background; the rest is drawn on it
                let background = colours.values().max().copied().unwrap_or(0);
                let ink = ((x1 - x) * (y1 - y) - background).to_string();
                self.set("out", ink.clone());
                ok(ink)
            }
            "tap" => {
                ctl.tap(num(&w, 1, "x")?, num(&w, 2, "y")?).await;
                ok(String::new())
            }
            "tap-text" => {
                let text = arg(&w, 1, "text")?;
                if ctl.tap_text(text).await {
                    ok(String::new())
                } else {
                    Err(format!("{text:?} is not on the screen"))
                }
            }
            "choose" => {
                // two buttons (the e-paper frontend): PWR steps the focus until the row or
                // option that says `text` has it, PWR twice chooses it
                let text = arg(&w, 1, "text")?;
                let mut focused = false;
                for _ in 0..40 {
                    ctl.settle(2000).await;
                    focused = stationsim::paper_focused(&ctl.glass(), text);
                    if focused {
                        break;
                    }
                    ctl.single(Key::B).await;
                }
                if focused {
                    ctl.double(Key::B).await;
                    ok(String::new())
                } else {
                    Err(format!("the focus never reached {text:?}"))
                }
            }
            "tap-row" => {
                // the row that carries `text`, at a given x (a stepper button, a switch)
                let (text, x) = (arg(&w, 1, "text")?, num::<i16>(&w, 2, "x")?);
                match ctl.find_text(text).first() {
                    Some(r) => {
                        ctl.tap(x, r.cy() as i16).await;
                        ok(String::new())
                    }
                    None => Err(format!("{text:?} is not on the screen")),
                }
            }
            "swipe" => {
                let ms = if w.len() > 5 {
                    num(&w, 5, "duration")?
                } else {
                    300
                };
                ctl.swipe(
                    (num(&w, 1, "x0")?, num(&w, 2, "y0")?),
                    (num(&w, 3, "x1")?, num(&w, 4, "y1")?),
                    ms,
                )
                .await;
                ok(String::new())
            }
            "scroll-to-text" => {
                let text = arg(&w, 1, "text")?;
                if ctl.scroll_to_text(text).await {
                    ok(String::new())
                } else {
                    Err(format!("{text:?} did not scroll into view"))
                }
            }
            "key" => {
                let key = match arg(&w, 1, "key")? {
                    "A" | "a" => Key::A,
                    "B" | "b" => Key::B,
                    "C" | "c" => Key::C,
                    other => return Err(format!("unknown key {other:?}")),
                };
                let hold = if w.len() > 2 {
                    num(&w, 2, "hold time")?
                } else {
                    80
                };
                ctl.key(key, hold).await;
                ok(String::new())
            }
            "png" => {
                let path = self.path(arg(&w, 1, "file")?);
                ctl.glass()
                    .save_png(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                ok(path.display().to_string())
            }
            "qr" => {
                // with a time: wait for one (looking again after every flush)
                let ms: u64 = if w.len() > 1 {
                    num(&w, 1, "timeout")?
                } else {
                    0
                };
                let (mut seen, mut found) = (None, None);
                ctl.wait_until(ms, || {
                    let n = world.display.borrow().flushes;
                    if seen != Some(n) {
                        seen = Some(n);
                        found = ctl.read_qr();
                    }
                    found.is_some()
                })
                .await;
                match found {
                    Some(url) => {
                        self.set("qr", url.clone());
                        ok(url)
                    }
                    None if ms > 0 => Err(format!("no QR code on the screen within {ms} ms")),
                    None => Err("no QR code on the screen".into()),
                }
            }
            "expect-qr" => {
                let want = arg(&w, 1, "text")?;
                match ctl.read_qr() {
                    Some(got) if got == want => ok(String::new()),
                    Some(got) => Err(format!("the QR code says {got:?}, expected {want:?}")),
                    None => Err("no QR code on the screen".into()),
                }
            }
            "png-equal" => {
                let (a, b) = (
                    self.path(arg(&w, 1, "first file")?),
                    self.path(arg(&w, 2, "second file")?),
                );
                png_equal(&a, &b)?;
                ok(String::new())
            }
            "sha256" => {
                let path = self.path(arg(&w, 1, "file")?);
                let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let hex: String = Sha256::digest(&data)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                self.set("out", hex.clone());
                ok(hex)
            }
            "set" => {
                let name = arg(&w, 1, "name")?;
                if !is_var_name(name) {
                    return Err(format!("bad variable name {name:?}"));
                }
                self.set(name, w[2..].join(" "));
                ok(String::new())
            }
            "expect-out" | "expect-no-out" => {
                let text = arg(&w, 1, "text")?;
                let out = self
                    .vars
                    .get("out")
                    .ok_or("no output remembered yet (`host` and `sha256` remember theirs)")?;
                if out.contains(text) == (cmd == "expect-out") {
                    ok(String::new())
                } else if cmd == "expect-out" {
                    Err(format!("{text:?} is not in the output: {out:?}"))
                } else {
                    Err(format!("{text:?} is in the output: {out:?}"))
                }
            }
            "say" | "say-other-key" => {
                let password = arg(&w, 1, "password")?;
                let url = self
                    .vars
                    .get("qr")
                    .cloned()
                    .ok_or("no QR code read yet (use `qr` first)")?;
                let url = if cmd == "say" {
                    url
                } else {
                    // a frame for another device key: demodulates, but does not decrypt
                    let invite = sonic::url::parse(&url).map_err(|e| format!("{e:?}"))?;
                    sonic::DeviceSession::from_secret_bytes([0x5a; 32], invite.ssid())
                        .map_err(|e| format!("{e:?}"))?
                        .url(sonic::DEFAULT_BASE_URL)
                };
                let gain = if w.len() > 2 {
                    num::<f32>(&w, 2, "gain")?
                } else {
                    0.5
                };
                let pcm = password_sound(&url, password.as_bytes(), [7; 32], 300, gain)
                    .ok_or("cannot encode a password for that URL")?;
                let ms = self.hear(world, pcm);
                ctl.sleep(ms).await;
                ok(format!("{ms} ms"))
            }
            "play-wav" | "mic-wav" => {
                let path = self.path(arg(&w, 1, "file")?);
                let ms = self.hear(world, Wav::read(&path)?.at(audio::RATE));
                // `play-wav` is over when the sound is; `mic-wav` leaves it in the air
                if cmd == "play-wav" {
                    ctl.sleep(ms).await;
                }
                ok(format!("{ms} ms"))
            }
            "mic-clear" => {
                let mut mic = world.mic.borrow_mut();
                let ms = mic.queue.len() as u64 * 1000 / mic.queue_rate.max(1) as u64;
                mic.queue.clear();
                ok(format!("{ms} ms dropped"))
            }
            "make-wav" => {
                let path = self.path(arg(&w, 1, "file")?);
                let wav = audio::synth(num(&w, 2, "sample rate")?, &w[3.min(w.len())..])?;
                wav.write(&path)?;
                ok(format!("{} ms", wav.ms()))
            }
            "clip-wav" => {
                let (clip, path) = (
                    self.path(arg(&w, 1, "clip")?),
                    self.path(arg(&w, 2, "WAV file")?),
                );
                let wav = audio::decode_clip(&clip)?;
                wav.write(&path)?;
                ok(format!("{} ms at {} Hz", wav.ms(), wav.rate))
            }
            "speaker-mark" => {
                self.speaker_from = speaker_end(&world.speaker.borrow().played);
                ok(String::new())
            }
            "speaker-wav" => {
                let path = self.path(arg(&w, 1, "file")?);
                let (wav, playbacks) = {
                    let speaker = world.speaker.borrow();
                    let got = speaker_since(&speaker.played, self.speaker_from)?;
                    self.speaker_from = speaker_end(&speaker.played);
                    got
                };
                wav.write(&path)?;
                let detail = format!(
                    "{} ms at {} Hz in {playbacks} playback(s)",
                    wav.ms(),
                    wav.rate
                );
                self.set("out", detail.clone());
                ok(detail)
            }
            "wav-info" => {
                let wav = Wav::read(&self.path(arg(&w, 1, "file")?))?;
                let sound = audio::sounding(&wav.pcm);
                let facts = [
                    ("wav_rate", wav.rate as u64),
                    ("wav_ms", wav.ms()),
                    ("wav_sound_ms", sound.len() as u64 * 1000 / wav.rate as u64),
                    ("wav_rms", audio::rms(sound).round() as u64),
                    ("wav_peak", audio::peak(sound) as u64),
                    ("wav_hz", audio::dominant_hz(sound, wav.rate).round() as u64),
                ];
                let mut detail = Vec::new();
                for (name, value) in facts {
                    self.set(name, value.to_string());
                    detail.push(format!("{}={value}", &name[4..]));
                }
                let detail = detail.join(" ");
                self.set("out", detail.clone());
                ok(detail)
            }
            "wav-find" => {
                let (hay_path, needle_path) = (
                    self.path(arg(&w, 1, "recording")?),
                    self.path(arg(&w, 2, "sound to look for")?),
                );
                let hay = Wav::read(&hay_path)?.at(audio::RATE);
                let needle = Wav::read(&needle_path)?.at(audio::RATE);
                let mut needle = audio::sounding(&needle);
                if w.len() > 3 {
                    let ms: usize = num(&w, 3, "milliseconds")?;
                    needle = &needle[..needle.len().min(ms * 16)];
                }
                if needle.len() < 160 {
                    return Err(format!(
                        "{}: less than 10 ms of sound to look for",
                        needle_path.display()
                    ));
                }
                let (corr, at) = audio::find_in(&hay, needle).ok_or_else(|| {
                    format!(
                        "{} ({} ms) is silent or shorter than the sound looked for ({} ms)",
                        hay_path.display(),
                        hay.len() / 16,
                        needle.len() / 16
                    )
                })?;
                let (corr, at_ms) = (format!("{:.3}", corr.max(0.0)), (at / 16).to_string());
                let detail = format!("corr={corr} at_ms={at_ms}");
                self.set("corr", corr);
                self.set("at_ms", at_ms);
                self.set("out", detail.clone());
                ok(detail)
            }
            "expect-num" => {
                let (a, op, b) = (
                    num::<f64>(&w, 1, "number")?,
                    arg(&w, 2, "comparison")?,
                    num::<f64>(&w, 3, "number")?,
                );
                let holds = match op {
                    "<" => a < b,
                    "<=" => a <= b,
                    ">" => a > b,
                    ">=" => a >= b,
                    "==" => a == b,
                    "!=" => a != b,
                    other => return Err(format!("unknown comparison {other:?}")),
                };
                if holds {
                    ok(String::new())
                } else {
                    Err(format!("{a} {op} {b} does not hold"))
                }
            }
            "noise" => {
                let ms: u64 = num(&w, 1, "milliseconds")?;
                let amp: i32 = if w.len() > 2 {
                    num(&w, 2, "amplitude")?
                } else {
                    3000
                };
                let mut x = 0x2545_F491u32;
                let pcm: Vec<i16> = (0..ms * 16)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 17;
                        x ^= x << 5;
                        ((x % (2 * amp as u32 + 1)) as i32 - amp) as i16
                    })
                    .collect();
                self.hear(world, pcm);
                ctl.sleep(ms).await;
                ok(String::new())
            }
            "ap" => {
                let ssid = arg(&w, 1, "ssid")?;
                let rssi = if w.len() > 3 {
                    num(&w, 3, "rssi")?
                } else {
                    -50
                };
                let ap = match w.get(2).map(|s| s.as_str()) {
                    None | Some("-") => Ap::open(ssid, rssi),
                    Some(pw) => Ap::new(ssid, pw, rssi),
                };
                world.wifi.borrow_mut().aps.retain(|a| a.ssid != ssid);
                world.add_ap(ap);
                ok(String::new())
            }
            "ap-hide" | "ap-show" => {
                world.set_ap_visible(arg(&w, 1, "ssid")?, cmd == "ap-show");
                ok(String::new())
            }
            "expect-link" => {
                let want = arg(&w, 1, "ssid or `none`")?;
                let wifi = world.wifi.borrow();
                let got = match wifi.status() {
                    LinkStatus::Up(i) => i.ssid.clone(),
                    _ => "none".to_string(),
                };
                if got == want {
                    ok(String::new())
                } else {
                    Err(format!("link is {got:?}, expected {want:?}"))
                }
            }
            "expect-saved" | "expect-not-saved" => {
                let ssid = arg(&w, 1, "ssid")?;
                // the store's `wifi` value holds the SSIDs in clear
                let kv = world.kv.borrow();
                let saved = kv
                    .map
                    .get("wifi")
                    .is_some_and(|v| v.windows(ssid.len()).any(|x| x == ssid.as_bytes()));
                if saved == (cmd == "expect-saved") {
                    ok(String::new())
                } else {
                    Err(format!("{ssid:?} saved: {saved}"))
                }
            }
            "expect-log" | "expect-no-log" => {
                let text = arg(&w, 1, "text")?;
                let lines = stationsim::log_lines();
                let found = lines[self.log_from.min(lines.len())..]
                    .iter()
                    .find(|l| l.contains(text));
                match (found, cmd.as_str()) {
                    (Some(_), "expect-log") | (None, "expect-no-log") => ok(String::new()),
                    (Some(l), _) => Err(format!(
                        "the log since the station started has {text:?}: {l}"
                    )),
                    (None, _) => Err(format!("the log since the station started has no {text:?}")),
                }
            }
            "fw-publish" => {
                // the mock network's update source: these releases and nothing else, of the
                // stable channel or (`fw-publish rc …`) of the candidates
                let (dir, versions) = match w.get(1).map(String::as_str) {
                    Some("rc") => ("rc/", &w[2..]),
                    _ => ("", &w[1..]),
                };
                if versions.is_empty() {
                    return Err("fw-publish wants at least one version".into());
                }
                let board = stationsim::board_id(&world.caps);
                let mut releases = Vec::new();
                for version in versions {
                    if stationsim::fw_version(version).is_none() {
                        return Err(format!(
                            "{version:?} is not a version like 1.5.0 or 1.5.0-rc.1"
                        ));
                    }
                    releases.push((version.as_str(), 1u64));
                }
                let mut net = world.net.borrow_mut();
                for (version, seed) in &releases {
                    net.files.insert(
                        update_site(world, &format!("{dir}{board}-{version}.gbfw")),
                        stationsim::fw_package(&world.caps, version, *seed),
                    );
                }
                net.files.insert(
                    update_site(world, &format!("{dir}manifest.json")),
                    stationsim::fw_manifest(&world.caps, &releases).into_bytes(),
                );
                ok(String::new())
            }
            "expect-fw" => {
                // the last power-on: slot and version, optionally "trial" / "settled"
                let boot = world
                    .fw_running()
                    .ok_or("the station has no firmware flash (run with --fw VERSION)")?;
                let got = format!(
                    "{} {} {}",
                    boot.slot.label(),
                    boot.version,
                    if boot.on_trial() { "trial" } else { "settled" }
                );
                let want = w[1..].join(" ");
                if w.len() >= 3 && got.starts_with(&want) {
                    ok(got)
                } else {
                    Err(format!("the station runs {got:?}, expected {want:?}"))
                }
            }
            "console" => {
                // a line on the owner's console (the firmware's serial port)
                let line = w[1..].join(" ");
                ctl.shared.console.send(line).await;
                ok(String::new())
            }
            "expect-backlight" => {
                let want: u8 = num(&w, 1, "percent")?;
                let got = world.power.borrow().backlight;
                if got == Some(want) {
                    ok(String::new())
                } else {
                    Err(format!("backlight is {got:?}"))
                }
            }
            "status" => {
                let wifi = world.wifi.borrow();
                ok(format!(
                    "link={:?} scans={} mic_open={} flushes={} unix={:?}",
                    wifi.status(),
                    wifi.scans(),
                    world.mic.borrow().active,
                    world.display.borrow().flushes,
                    world.device_unix()
                ))
            }
            "restart" => Ok((Step::Restart, String::new())),
            "quit" => Ok((Step::Quit, String::new())),
            other => Err(format!("unknown command {other:?}")),
        }
    }
}

/// The end of what the speaker played so far, as a position for [`speaker_since`].
fn speaker_end(played: &[(u32, u8, Vec<i16>)]) -> (usize, usize) {
    match played.last() {
        Some((_, _, pcm)) => (played.len() - 1, pcm.len()),
        None => (0, 0),
    }
}

/// What the speaker played from a position on: the samples of every playback since, one after
/// the other (the pauses between two playbacks are not in it), and the number of playbacks.
fn speaker_since(
    played: &[(u32, u8, Vec<i16>)],
    from: (usize, usize),
) -> Result<(Wav, usize), String> {
    let mut wav = Wav {
        rate: 0,
        pcm: Vec::new(),
    };
    let mut playbacks = 0;
    for (i, (rate, _, pcm)) in played.iter().enumerate().skip(from.0) {
        let pcm = if i == from.0 {
            &pcm[from.1.min(pcm.len())..]
        } else {
            &pcm[..]
        };
        if pcm.is_empty() {
            continue;
        }
        if wav.rate != 0 && wav.rate != *rate {
            return Err(format!(
                "the speaker played at {} Hz and at {rate} Hz: take them one by one",
                wav.rate
            ));
        }
        wav.rate = *rate;
        wav.pcm.extend_from_slice(pcm);
        playbacks += 1;
    }
    if playbacks == 0 {
        return Err("the speaker played nothing".into());
    }
    Ok((wav, playbacks))
}

#[cfg(test)]
mod tests {
    use super::{expand, words};

    #[test]
    fn variables_expand() {
        let lookup = |n: &str| match n {
            "a" => Some("1".to_string()),
            "long_name2" => Some("two words".to_string()),
            _ => None,
        };
        assert_eq!(
            expand("x$a-${a}b $long_name2.", lookup).unwrap(),
            "x1-1b two words."
        );
        assert_eq!(
            expand("cost: 5$ $$a $(date) $1", lookup).unwrap(),
            "cost: 5$ $a $(date) $1"
        );
        assert_eq!(
            expand("$nope", lookup).unwrap_err(),
            "unknown variable $nope"
        );
        assert!(expand("${a", lookup).is_err());
        assert!(expand("${a b}", lookup).is_err());
    }

    #[test]
    fn words_split_and_quote() {
        assert_eq!(words("tap 10 20").unwrap(), ["tap", "10", "20"]);
        assert_eq!(
            words(r#"ap "Кафе у дома" "pass word" -60"#).unwrap(),
            ["ap", "Кафе у дома", "pass word", "-60"]
        );
        assert_eq!(
            words(r#"wait-text 100 "a \"b\"""#).unwrap(),
            ["wait-text", "100", "a \"b\""]
        );
        assert_eq!(words("wait 5 # comment").unwrap(), ["wait", "5"]);
        assert_eq!(words(r#"say """#).unwrap(), ["say", ""]);
        assert!(words(r#"say "open"#).is_err());
    }
}
