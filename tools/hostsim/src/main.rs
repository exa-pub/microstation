//! hostsim — the station core on the host. See README.md.

mod audio;
mod net;
mod script;

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use station::platform::{BoardCaps, Net};
use stationsim::{
    decode_qr, find_text, read_png, run_station_with, Ap, Ctl, FrameBuf, Outcome, SimRng, TimeMode,
    World,
};
use station::{CloudConfig, Config, Exit};
use vfs::{BlockDevice as _, RamNor};

use script::{ControlQueue, Script, Step};

const USAGE: &str = "\
usage:
  hostsim run [options]            run the station (see README.md for the script commands)
      --board ID                   board preset by its id: core2-v13 (default), epaper-1in54-v2
      --script FILE                commands to execute, then exit (0 = all passed)
      --control PORT               accept commands on 127.0.0.1:PORT (implies --realtime)
      --realtime                   follow the wall clock (default: virtual time)
      --var NAME=VALUE             a variable for the script's $NAME (repeatable)
      --kv DIR                     keep settings in DIR (default: in memory)
      --flash FILE                 keep the data partition (the files) in FILE (default: in memory)
      --out DIR                    directory for `png` and other relative paths (default .)
      --frame FILE.png             keep FILE updated with the current picture
      --ap SSID[:PASSWORD[:RSSI]]  add an access point (repeatable; no password = open)
      --net mock|real              connector: a fake time server (default) or real TCP + TLS
                                   (real implies --realtime)
      --ca FILE.pem                with --net real: trust this CA as well
      --time HOST:PORT[/PATH]      where to fetch the time from (HTTP Date)
      --api URL                    backend base URL: turns the cloud side on (sign-in, skill,
                                   remote computer) and implies --net real
      --web URL                    base URL of the sign-in page (default: the --api URL)
      --client-version V           client version to report to the backend
      --build-url URL              the build server for apps (`build` in the bot's shell) when
                                   the setting `build.url` is absent
      --fw VERSION                 the station can update itself: a firmware flash chip with
                                   VERSION (1.4.0) in its first slot
      --update-url URL             the update manifest, whatever the channel (default with --fw:
                                   the mock network's http://update.sim/fw/BOARD/manifest.json and
                                   .../fw/BOARD/rc/manifest.json for candidates, see `fw-publish`)
      --log                        print the station's log to stderr
  hostsim qr FILE.png              print the contents of the QR code in a screenshot
  hostsim find-text FILE.png TEXT  print where TEXT is in a screenshot: x y w h per line
";

struct Opts {
    board: BoardCaps,
    script: Option<PathBuf>,
    control: Option<u16>,
    realtime: bool,
    kv: Option<PathBuf>,
    out: PathBuf,
    frame: Option<PathBuf>,
    aps: Vec<Ap>,
    real_net: bool,
    ca: Option<PathBuf>,
    time: Option<String>,
    api: Option<String>,
    web: Option<String>,
    client_version: Option<String>,
    build_url: Option<String>,
    flash: Option<PathBuf>,
    fw: Option<String>,
    update_url: Option<String>,
    vars: BTreeMap<String, String>,
    log: bool,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        board: stationsim::boards::CORE2_V13,
        script: None,
        control: None,
        realtime: false,
        kv: None,
        out: PathBuf::from("."),
        frame: None,
        aps: Vec::new(),
        real_net: false,
        ca: None,
        time: None,
        api: None,
        web: None,
        client_version: None,
        build_url: None,
        flash: None,
        fw: None,
        update_url: None,
        vars: BTreeMap::new(),
        log: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{a} needs a value"))
        };
        match a.as_str() {
            "--board" => {
                let id = val()?;
                o.board = [stationsim::boards::CORE2_V13, stationsim::boards::EPAPER_1IN54_V2]
                    .into_iter()
                    .find(|b| b.id == id)
                    .ok_or_else(|| format!("unknown board {id:?}"))?;
            }
            "--script" => o.script = Some(val()?.into()),
            "--control" => {
                o.control = Some(val()?.parse().map_err(|_| "bad port")?);
                o.realtime = true;
            }
            "--realtime" => o.realtime = true,
            "--kv" => o.kv = Some(val()?.into()),
            "--out" => o.out = val()?.into(),
            "--frame" => o.frame = Some(val()?.into()),
            "--ap" => {
                let v = val()?;
                let mut p = v.splitn(3, ':');
                let ssid = p.next().unwrap_or_default();
                let pw = p.next();
                let rssi = p
                    .next()
                    .map(|r| r.parse().map_err(|_| "bad rssi"))
                    .transpose()?
                    .unwrap_or(-50);
                o.aps.push(match pw {
                    Some(pw) if !pw.is_empty() => Ap::new(ssid, pw, rssi),
                    _ => Ap::open(ssid, rssi),
                });
            }
            "--net" => {
                o.real_net = match val()?.as_str() {
                    "real" => true,
                    "mock" => false,
                    other => return Err(format!("unknown connector {other:?}")),
                }
            }
            "--ca" => o.ca = Some(val()?.into()),
            "--time" => o.time = Some(val()?),
            "--api" => o.api = Some(base_url("--api", val()?)?),
            "--web" => o.web = Some(base_url("--web", val()?)?),
            "--client-version" => o.client_version = Some(val()?),
            "--build-url" => o.build_url = Some(base_url("--build-url", val()?)?),
            "--flash" => o.flash = Some(val()?.into()),
            "--fw" => o.fw = Some(val()?),
            "--update-url" => o.update_url = Some(base_url("--update-url", val()?)?),
            "--var" => {
                let v = val()?;
                match v.split_once('=') {
                    Some((name, value)) if script::is_var_name(name) => {
                        o.vars.insert(name.to_string(), value.to_string());
                    }
                    _ => return Err(format!("--var wants NAME=VALUE, got {v:?}")),
                }
            }
            "--log" => o.log = true,
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    if o.web.is_some() && o.api.is_none() {
        return Err("--web needs --api (the cloud side is off without a backend)".into());
    }
    if o.client_version.is_some() && o.api.is_none() {
        return Err("--client-version needs --api".into());
    }
    if o.build_url.is_some() && o.api.is_none() {
        return Err("--build-url needs --api (apps belong to the cloud side)".into());
    }
    // the cloud side speaks to a real server ...
    o.real_net |= o.api.is_some();
    // ... and real sockets need real time: a long-poll that the server holds open has no end
    // that virtual time could jump to, and the server's timeouts run on the wall clock
    o.realtime |= o.real_net;
    Ok(o)
}

/// A base URL as the station's configuration wants it: with a scheme, without a trailing slash.
fn base_url(option: &str, url: String) -> Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(format!(
            "{option} wants a URL like https://127.0.0.1:8443, got {url:?}"
        ));
    }
    Ok(url.trim_end_matches('/').to_string())
}

/// The directory of a script file, absolute (`host` commands run elsewhere).
fn script_dir(script: &Path) -> Option<String> {
    let dir = script.canonicalize().ok()?.parent()?.to_path_buf();
    Some(dir.to_str()?.to_string())
}

/// The configuration wants `'static` strings; a simulator may leak a few.
fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

/// Load the data partition from a file of exactly its size; a missing file is an empty flash.
fn load_flash(world: &World, path: &Path) -> Result<(), String> {
    let image = match std::fs::read(path) {
        Ok(image) => image,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut flash = world.flash.borrow_mut();
    let (block, want) = (
        flash.block_size(),
        flash.block_size() as usize * flash.block_count() as usize,
    );
    if image.len() != want {
        return Err(format!(
            "{}: {} bytes, but the data partition has {want}",
            path.display(),
            image.len()
        ));
    }
    *flash = RamNor::from_image(block, image).ok_or("bad flash geometry")?;
    Ok(())
}

/// Write the data partition to its file if it changed since `saved` (a count of flash
/// operations); aside and rename, so the file is never half written.
fn save_flash(world: &World, path: &Path, saved: &std::cell::Cell<u64>) {
    let flash = world.flash.borrow();
    if flash.mutations() == saved.get() {
        return;
    }
    let tmp = path.with_extension("tmp");
    match std::fs::write(&tmp, flash.image()).and_then(|()| std::fs::rename(&tmp, path)) {
        Ok(()) => saved.set(flash.mutations()),
        Err(e) => eprintln!("hostsim: cannot save the flash to {}: {e}", path.display()),
    }
}

fn load_png(path: &str) -> Result<FrameBuf, String> {
    let (w, h, rgb) = read_png(std::path::Path::new(path))
        .ok_or_else(|| format!("{path}: not a readable PNG"))?;
    let mut fb = FrameBuf::new(w, h);
    for (p, c) in fb.px.iter_mut().zip(rgb.as_chunks::<3>().0) {
        *p = uikit::Color::rgb(c[0], c[1], c[2]).0;
    }
    Ok(fb)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(|s| s.as_str()) {
        Some("run") => parse(&args[1..]).and_then(run),
        Some("qr") if args.len() == 2 => load_png(&args[1]).and_then(|fb| {
            let text = decode_qr(&fb).ok_or_else(|| format!("{}: no QR code found", args[1]))?;
            println!("{text}");
            Ok(0)
        }),
        Some("find-text") if args.len() == 3 => load_png(&args[1]).map(|fb| {
            let hits = find_text(&fb, &args[2]);
            for r in &hits {
                println!("{} {} {} {}", r.x, r.y, r.w, r.h);
            }
            if hits.is_empty() {
                1
            } else {
                0
            }
        }),
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match r {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("hostsim: {e}");
            ExitCode::from(1)
        }
    }
}

/// Accept control connections; every line they send is queued with the connection to answer on.
fn control_listener(port: u16) -> Result<ControlQueue, String> {
    let listener =
        TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("port {port}: {e}"))?;
    let queue: ControlQueue = Arc::new(Mutex::new(VecDeque::new()));
    let q = queue.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let q = q.clone();
            std::thread::spawn(move || {
                let Ok(reader) = conn.try_clone() else { return };
                for line in BufReader::new(reader).lines().map_while(Result::ok) {
                    if let Ok(c) = conn.try_clone() {
                        q.lock().unwrap().push_back((line, c));
                    }
                }
            });
        }
    });
    Ok(queue)
}

fn run(o: Opts) -> Result<u8, String> {
    stationsim::init_logger(o.log);
    let world = World::new(o.board);
    for ap in &o.aps {
        world.add_ap(ap.clone());
    }
    if let Some(dir) = &o.kv {
        world
            .kv_dir(dir.clone())
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if let Some(file) = &o.flash {
        load_flash(&world, file)?;
    }
    // `png`, `host` and friends work in this directory
    std::fs::create_dir_all(&o.out).map_err(|e| format!("{}: {e}", o.out.display()))?;
    let mut cfg = stationsim::config();
    if let Some(t) = &o.time {
        let (hostport, path) = match t.find('/') {
            Some(i) => (&t[..i], &t[i..]),
            None => (t.as_str(), "/"),
        };
        let (host, port) = hostport
            .rsplit_once(':')
            .ok_or("--time wants HOST:PORT[/PATH]")?;
        cfg.time_host = leak(host);
        cfg.time_port = port.parse().map_err(|_| "bad port in --time")?;
        cfg.time_path = leak(path);
    }
    // firmware self-update: a flash chip with A/B slots and an update source
    if let Some(version) = &o.fw {
        if stationsim::fw_version(version).is_none() {
            return Err(format!("--fw wants a version like 1.4.0, got {version:?}"));
        }
        world.fw_install(version);
        let board = stationsim::board_id(&world.caps);
        match &o.update_url {
            Some(url) => cfg.update.url = leak(url),
            // (the mock network serves what `fw-publish` put there)
            None => {
                cfg.update.url = leak(&format!("http://update.sim/fw/{board}/manifest.json"));
                cfg.update.candidates_url =
                    leak(&format!("http://update.sim/fw/{board}/rc/manifest.json"));
            }
        }
    } else if o.update_url.is_some() {
        return Err("--update-url needs --fw (a station that can update itself)".into());
    }
    if let Some(api) = &o.api {
        cfg.cloud = Some(CloudConfig {
            api_base: leak(api),
            website_base: leak(o.web.as_deref().unwrap_or(api)),
            client_version: o.client_version.as_deref().map(leak),
            build_url: o.build_url.as_deref().map(leak),
            ..CloudConfig::default()
        });
    }
    let text = match &o.script {
        Some(p) => std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?,
        None => String::new(),
    };
    let control = o.control.map(control_listener).transpose()?;
    let forever = o.script.is_none() && control.is_none();
    let mut vars = o.vars.clone();
    // a script finds the files that came with it (a seed, a sound) next to itself
    if let Some(dir) = o.script.as_deref().and_then(script_dir) {
        vars.entry("SCRIPT_DIR".to_string()).or_insert(dir);
    }
    let script = RefCell::new(Script::new(&text, o.out.clone(), control, o.log, vars));
    let mode = if o.realtime {
        TimeMode::Real
    } else {
        TimeMode::Virtual
    };
    if forever && !o.realtime {
        return Err("nothing to do: give --script, --control or --realtime".into());
    }
    let mut host_net = net::HostNet::new();
    if let Some(ca) = &o.ca {
        let n = host_net
            .trust(ca)
            .map_err(|e| format!("{}: {e}", ca.display()))?;
        log::info!("hostsim: {n} extra trust root(s) from {}", ca.display());
    }
    let side = Side {
        frame: o.frame.clone(),
        flash: o.flash.clone(),
        flash_saved: std::cell::Cell::new(world.flash.borrow().mutations()),
        forever,
    };
    loop {
        script.borrow_mut().booting();
        let outcome = if o.real_net {
            run_once(&world, &cfg, mode, host_net.clone(), &script, &side)
        } else {
            run_once(&world, &cfg, mode, world.net_dev(), &script, &side)
        };
        // whatever happens next (a restart, the end, a failure): the files are on disk first
        if let Some(file) = &side.flash {
            save_flash(&world, file, &side.flash_saved);
        }
        match outcome {
            Outcome::Exit(Exit::Reboot) | Outcome::Script(Ok(Step::Restart)) => {
                log::info!("hostsim: station restarts");
            }
            Outcome::Script(Ok(_)) => return Ok(0),
            Outcome::Script(Err(e)) => {
                // what the screen looked like when it went wrong
                let shot = o.out.join("failure.png");
                let _ = world.glass().save_png(&shot);
                return Err(format!("{e} (screen saved to {})", shot.display()));
            }
        }
    }
}

/// What runs next to the script: the picture file, the flash file.
struct Side {
    frame: Option<PathBuf>,
    flash: Option<PathBuf>,
    /// The flash's operation count when its file was written last.
    flash_saved: std::cell::Cell<u64>,
    /// No script and no control socket: run until killed.
    forever: bool,
}

/// Random bytes from the OS (key material for the sonic session and the sign-in keys, not the
/// test RNG), as a non-zero seed.
fn os_seed() -> u64 {
    let mut seed = [0u8; 8];
    match std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut seed))
    {
        Ok(()) => u64::from_le_bytes(seed) | 1,
        Err(_) => 0x9E37_79B9_7F4A_7C15,
    }
}

// The script state lives in a `RefCell` outside the run and is borrowed for the whole run;
// nothing else touches it meanwhile.
#[allow(clippy::await_holding_refcell_ref)]
fn run_once<N: Net + 'static>(
    world: &World,
    cfg: &Config,
    mode: TimeMode,
    net: N,
    script: &RefCell<Script>,
    side: &Side,
) -> Outcome<Result<Step, String>> {
    let parts = world.parts_with(net, SimRng(os_seed()));
    run_station_with(world, cfg, mode, parts, async |ctl: &Ctl<'_>| {
        let commands = async {
            if side.forever {
                core::future::pending::<Result<Step, String>>().await
            } else {
                // the script state lives outside the run: it continues after a restart; nothing
                // else borrows it while the station runs
                let r = script.borrow_mut().run(ctl).await;
                r
            }
        };
        let side = async {
            let mut seen = u32::MAX;
            let mut ticks = 0u32;
            loop {
                ticks += 1;
                if ticks.is_multiple_of(10) {
                    let n = ctl.world.display.borrow().flushes;
                    if let (Some(path), true) = (&side.frame, n != seen) {
                        seen = n;
                        // write aside and rename: a viewer never sees half a file
                        let tmp = path.with_extension("tmp.png");
                        if ctl.glass().save_png(&tmp).is_ok() {
                            let _ = std::fs::rename(&tmp, path);
                        }
                    }
                }
                // the flash file follows within a second, so that killing the simulator
                // (Ctrl-C is the only way out of an interactive run) loses nothing older
                if let (Some(path), true) = (&side.flash, ticks.is_multiple_of(100)) {
                    save_flash(ctl.world, path, &side.flash_saved);
                }
                ctl.sleep(10).await;
            }
        };
        match embassy_futures_select(commands, side).await {
            Some(r) => r,
            None => Ok(Step::Quit),
        }
    })
}

/// A two-way select without another dependency: the first future's output, or `None` if the
/// second finished (it never does).
async fn embassy_futures_select<A, B>(
    a: impl core::future::Future<Output = A>,
    b: impl core::future::Future<Output = B>,
) -> Option<A> {
    let mut a = std::pin::pin!(a);
    let mut b = std::pin::pin!(b);
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(v) = a.as_mut().poll(cx) {
            return std::task::Poll::Ready(Some(v));
        }
        if b.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(None);
        }
        std::task::Poll::Pending
    })
    .await
}
