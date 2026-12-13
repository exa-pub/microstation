//! Host tool for the acoustic WiFi-password link.
//!
//! ```text
//! sonic_cli keygen [--ssid NAME] [--base URL]
//!     Create a device key pair; prints `secret=<hex>` and `url=<QR contents>`.
//!
//! sonic_cli encode <url-or-fragment-or-pubkey-hex> <password> <out.wav>
//!           [--ssid NAME]      only with a bare pubkey: SSID bound into the frame
//!           [--rate HZ]        output sample rate (default 16000)
//!           [--lead-ms N] [--tail-ms N]   silence around the signal (default 500 / 500)
//!           [--level DB]       peak level in dBFS (default -6)
//!           [--snr DB]         add white noise at this SNR
//!           [--room]           pass through the "typical room" channel model
//!           [--seed HEX64]     fixed ephemeral secret (default: /dev/urandom)
//!           [--classic]        the classic sound (default: what the link's station plays by
//!                              default: the chime for `?v=2`, else the classic modem)
//!     Encrypt + modulate exactly like the web page does.
//!
//! sonic_cli decode <in.wav> --secret <hex> [--ssid NAME]
//!     Demodulate + decrypt like the firmware does; prints the password.
//!     Exit status 1 if nothing was received. Any sample rate / channel count.
//!
//! sonic_cli demod <in.wav>
//!     Modem only: print every frame found as hex.
//! ```
use sonic::sim::{resample, Channel, NoiseKind, SimRng};
use sonic::{crypto, url, DeviceKey, DeviceSession, Modem, Receiver, DEFAULT_BASE_URL};
use std::process::ExitCode;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn hex_decode(s: &str) -> Res<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    (0..s.len()).step_by(2).map(|i| Ok(u8::from_str_radix(&s[i..i + 2], 16)?)).collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn key32(s: &str) -> Res<[u8; 32]> {
    hex_decode(s)?.try_into().map_err(|_| "expected 64 hex characters".into())
}

fn os_random() -> Res<[u8; 32]> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

fn write_wav(path: &str, rate: u32, pcm: &[i16]) -> Res<()> {
    let mut out = Vec::with_capacity(44 + pcm.len() * 2);
    let data_len = (pcm.len() * 2) as u32;
    out.extend(b"RIFF");
    out.extend((36 + data_len).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes()); // PCM
    out.extend(1u16.to_le_bytes()); // mono
    out.extend(rate.to_le_bytes());
    out.extend((rate * 2).to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(data_len.to_le_bytes());
    for s in pcm {
        out.extend(s.to_le_bytes());
    }
    std::fs::write(path, out)?;
    Ok(())
}

/// Minimal WAV reader: PCM 8/16/24/32-bit or 32-bit float, any channel count
/// (mixed down to mono). Returns samples in ±1.0 and the sample rate.
fn read_wav(path: &str) -> Res<(Vec<f32>, u32)> {
    let b = std::fs::read(path)?;
    if b.len() < 12 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let (mut fmt, mut data) = (None, None);
    let mut i = 12;
    while i + 8 <= b.len() {
        let len = u32::from_le_bytes(b[i + 4..i + 8].try_into()?) as usize;
        let body = &b[i + 8..(i + 8 + len).min(b.len())];
        match &b[i..i + 4] {
            b"fmt " => fmt = Some(body),
            b"data" => data = Some(body),
            _ => {}
        }
        i += 8 + len + (len & 1);
    }
    let (fmt, data) = (fmt.ok_or("no fmt chunk")?, data.ok_or("no data chunk")?);
    let mut tag = u16::from_le_bytes(fmt[0..2].try_into()?);
    let ch = u16::from_le_bytes(fmt[2..4].try_into()?) as usize;
    let rate = u32::from_le_bytes(fmt[4..8].try_into()?);
    let bits = u16::from_le_bytes(fmt[14..16].try_into()?) as usize;
    if tag == 0xfffe && fmt.len() >= 26 {
        tag = u16::from_le_bytes(fmt[24..26].try_into()?); // WAVE_FORMAT_EXTENSIBLE
    }
    let bytes = bits / 8;
    if ch == 0 || bytes == 0 {
        return Err("bad WAV header".into());
    }
    let mut out = Vec::with_capacity(data.len() / (bytes * ch));
    for frame in data.chunks_exact(bytes * ch) {
        let mut acc = 0.0f32;
        for s in frame.chunks_exact(bytes) {
            acc += match (tag, bits) {
                (1, 8) => (s[0] as f32 - 128.0) / 128.0,
                (1, 16) => i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0,
                (1, 24) => (i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8) as f32 / 8_388_608.0,
                (1, 32) => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0,
                (3, 32) => f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
                _ => return Err(format!("unsupported WAV format (tag {tag}, {bits} bit)").into()),
            };
        }
        out.push(acc / ch as f32);
    }
    Ok((out, rate))
}

fn read_wav_16k(path: &str) -> Res<Vec<i16>> {
    let (x, rate) = read_wav(path)?;
    let x = if rate == 16_000 { x } else { resample(&x, 16_000.0 / rate as f64) };
    Ok(x.iter().map(|v| (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16).collect())
}

struct Args {
    pos: Vec<String>,
    opts: Vec<(String, String)>,
    flags: Vec<String>,
}

impl Args {
    fn parse(raw: &[String], flags: &[&str]) -> Self {
        let mut a = Args { pos: vec![], opts: vec![], flags: vec![] };
        let mut i = 0;
        while i < raw.len() {
            if let Some(name) = raw[i].strip_prefix("--") {
                if flags.contains(&name) {
                    a.flags.push(name.into());
                } else if i + 1 < raw.len() {
                    a.opts.push((name.into(), raw[i + 1].clone()));
                    i += 1;
                }
            } else {
                a.pos.push(raw[i].clone());
            }
            i += 1;
        }
        a
    }
    fn opt(&self, name: &str) -> Option<&str> {
        self.opts.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
    fn num<T: std::str::FromStr>(&self, name: &str, default: T) -> Res<T> {
        match self.opt(name) {
            Some(v) => v.parse().map_err(|_| format!("bad value for --{name}").into()),
            None => Ok(default),
        }
    }
}

fn run() -> Res<ExitCode> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let cmd = raw.first().map(String::as_str).unwrap_or("");
    let a = Args::parse(raw.get(1..).unwrap_or(&[]), &["room", "classic"]);
    match cmd {
        "keygen" => {
            let key = DeviceKey::from_secret_bytes(os_random()?);
            let ssid = a.opt("ssid").unwrap_or("");
            println!("secret={}", hex(&key.secret_bytes()));
            println!("public={}", hex(key.public_key()));
            println!("url={}", url::build_url(a.opt("base").unwrap_or(DEFAULT_BASE_URL), key.public_key(), ssid.as_bytes()));
        }
        "encode" => {
            let [target, password, out] = a.pos.as_slice() else {
                return Err("usage: encode <url-or-fragment-or-pubkey-hex> <password> <out.wav> [options]".into());
            };
            let invite = if target.len() == 64 && target.bytes().all(|c| c.is_ascii_hexdigit()) {
                url::Invite::new(key32(target)?, a.opt("ssid").unwrap_or("").as_bytes())?
            } else {
                url::parse(target)?
            };
            let seed = match a.opt("seed") {
                Some(s) => key32(s)?,
                None => os_random()?,
            };
            let frame = crypto::seal(&invite.device_pk, invite.ssid(), password.as_bytes(), seed)?;
            let rate: u32 = a.num("rate", 16_000)?;
            let lead_ms: f32 = a.num("lead-ms", 500.0)?;
            let tail_ms: f32 = a.num("tail-ms", 500.0)?;
            let level: f32 = a.num("level", -6.0)?;
            let modem = if a.flags.iter().any(|f| f == "classic") { Modem::Classic } else { invite.modems()[0] };
            let tx: Vec<f32> = modem.modulator(&frame, rate)?.collect();
            let plain = !a.flags.iter().any(|f| f == "room") && a.opt("snr").is_none();
            let pcm: Vec<i16> = if plain {
                // bit-exact modulator output, no channel model
                let g = 10f32.powf(level / 20.0) / 0.9;
                let pad = |ms: f32| std::iter::repeat_n(0i16, (ms * rate as f32 / 1000.0) as usize);
                pad(lead_ms).chain(tx.iter().map(|v| (v * g * 32767.0).round() as i16)).chain(pad(tail_ms)).collect()
            } else {
                if rate != 16_000 {
                    eprintln!("note: channel simulation always outputs 16 kHz (the phone side runs at {rate} Hz)");
                }
                let mut ch = if a.flags.iter().any(|f| f == "room") { sonic::sim::typical_room() } else { Channel::default() };
                ch.tx_rate = rate;
                ch.level_dbfs = level;
                ch.lead_s = (lead_ms / 1000.0, lead_ms / 1000.0 + 1e-3);
                ch.tail_s = tail_ms / 1000.0;
                if let Some(snr) = a.opt("snr") {
                    ch.noise = Some((NoiseKind::White, snr.parse()?));
                }
                ch.apply(&tx, &mut SimRng::new(u64::from_le_bytes(seed[..8].try_into()?)))
            };
            let out_rate = if plain { rate } else { 16_000 };
            write_wav(out, out_rate, &pcm)?;
            eprintln!(
                "{}: {} byte frame, {:?}, {:.2} s of signal, {} Hz, {} samples",
                out,
                frame.len(),
                modem,
                tx.len() as f32 / rate as f32,
                out_rate,
                pcm.len()
            );
        }
        "decode" => {
            let [input] = a.pos.as_slice() else {
                return Err("usage: decode <in.wav> --secret <hex> [--ssid NAME]".into());
            };
            let secret = key32(a.opt("secret").ok_or("--secret is required")?)?;
            let mut session = DeviceSession::from_secret_bytes(secret, a.opt("ssid").unwrap_or("").as_bytes())?;
            let pcm = read_wav_16k(input)?;
            let mut found = None;
            for chunk in pcm.chunks(320) {
                if let Some(pw) = session.push(chunk) {
                    found = Some(pw);
                }
            }
            let st = session.status();
            eprintln!(
                "syncs={} frames_ok={} frames_failed={} auth_failures={} info={:?}",
                st.syncs,
                st.frames_ok,
                st.frames_failed,
                session.auth_failures(),
                session.receiver().last_frame_info()
            );
            match found {
                Some(pw) => println!("{}", String::from_utf8_lossy(pw.as_bytes())),
                None => return Ok(ExitCode::from(1)),
            }
        }
        "demod" => {
            let [input] = a.pos.as_slice() else {
                return Err("usage: demod <in.wav>".into());
            };
            let pcm = read_wav_16k(input)?;
            let mut rx = Receiver::new();
            let mut n = 0;
            for chunk in pcm.chunks(320) {
                if let Some(f) = rx.push(chunk) {
                    println!("{}", hex(&f));
                    eprintln!("{:?}", rx.last_frame_info());
                    n += 1;
                }
            }
            if n == 0 {
                eprintln!("no frame found: {:?}", rx.status());
                return Ok(ExitCode::from(1));
            }
        }
        _ => {
            eprintln!("usage: sonic_cli <keygen|encode|decode|demod> ...   (see the header of examples/sonic_cli.rs)");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}
