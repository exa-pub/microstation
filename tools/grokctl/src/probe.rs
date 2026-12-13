//! `grokctl probe …`: read-only checks of the protocol against the live service.
//!
//! Every probe only reads (lists, watches, a GET), and prints **shapes, never content**: field
//! numbers, wire types, lengths, counts, JSON key names, and the values of a few keys that hold
//! protocol constants (`kind`, `type`, `harness`, …). Bots are named by their position in the
//! bot list (`1`, `2`, …); no id, name, text or token is printed. The write RPCs of the client
//! (send, mark read, skills add / update / remove, register, submit) are not reachable from here.

use std::collections::{BTreeMap, BTreeSet};

use clap::Subcommand;
use embassy_time::{with_timeout, Duration, Instant};
use grokclient::chats::{ChatRef, ChatUpdate, Chats, ListLimits, WatchConfig};
use grokclient::computer::MachineRecord;
use grokclient::connect::{self, Auth, CallMeta, CallOpts, Rpc, UserHeaders};
use grokclient::fetch::{FetchOpts, FetchSink};
use grokclient::grokpb::aiserver::v1 as pb;
use grokclient::grokpb::prost::Message;
use grokclient::http::{ConnConfig, ConnRole, HttpConn};
use grokclient::session::{uuid_v4, Session};
use grokclient::transcript::{RowBody, RowLimits};
use grokclient::Error;
use serde_json::Value;

use crate::net::TokioConnector;
use crate::store::{OsRng, StateDir};

type Sess<'a> = Session<'a, TokioConnector, StateDir>;

#[derive(Subcommand)]
pub enum Probe {
    /// `GetMe`: the shape of the answer.
    Me,
    /// The server's clock from an unauthenticated request (`Session::sync_time`).
    Time,
    /// `ListGrokBotAgents`: count, per-bot protocol fields, wire shape; the typed client too.
    Bots,
    /// `ListGrokBotAgentStatuses` and `GetGrokBotUserRuntimeSettings`.
    Statuses,
    /// `ListGrokBotAgentSessions` of one bot.
    Sessions { bot: usize },
    /// `ListGrokBotTranscriptEntries` of one bot: order, paging, row schema.
    Rows {
        bot: usize,
        /// `limit` as sent (the raw request sends exactly this).
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        before: Option<u64>,
        /// Which session (position in the sessions list; default: the main session).
        #[arg(long)]
        session: Option<usize>,
        /// Also read the same page through the typed client (`Chats::list_rows`).
        #[arg(long)]
        typed: bool,
        /// Show the `channel` / `channelSender` members of the newest row with every run of
        /// four or more hex digits masked (they tell a typed message from one a call left).
        #[arg(long)]
        channels: bool,
    },
    /// `WatchGrokBotTranscripts`: frames, heartbeats, the `agent_state` snapshot.
    Watch {
        /// Bots to pass a cursor for (none: the roster watch, as the desktop's first watch).
        #[arg(long)]
        bot: Vec<usize>,
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        #[arg(long, default_value_t = 8192)]
        inline_max: u32,
        /// Replay from the start of the chat instead of from its end.
        #[arg(long)]
        replay: bool,
        /// Use the typed client (`Chats::watch` / `watch_roster`) instead of raw frames.
        #[arg(long)]
        typed: bool,
        /// Leave out `accept_reply_previews`.
        #[arg(long)]
        no_previews: bool,
    },
    /// The skills list RPCs (read only) for the first bots of the account.
    Skills {
        /// Only this bot.
        #[arg(long)]
        bot: Option<usize>,
        #[arg(long, default_value_t = 6)]
        max_bots: usize,
    },
    /// Fetch one bot's avatar picture (plain GET, no credentials off the backend's origin).
    Avatar {
        bot: usize,
        /// Also write the picture to this file (to try a decoder on it; it is account data:
        /// keep it out of the repository).
        #[arg(long)]
        save: Option<std::path::PathBuf>,
    },
    /// Watch + Poll as the imported computer, idle: never registers, issues, submits or acks.
    Computer {
        #[arg(long, default_value_t = 660)]
        seconds: u64,
        /// Close the stream and dial again after this many seconds.
        #[arg(long)]
        reconnect_at: Option<u64>,
        /// `limit` of the polls.
        #[arg(long, default_value_t = 1)]
        limit: u32,
        /// Seconds between safety polls.
        #[arg(long, default_value_t = 30)]
        poll_every: u64,
        /// Label announced in the hello (default: the host name).
        #[arg(long)]
        label: Option<String>,
    },
    /// How long the backend keeps an idle HTTP/1.1 connection: one `GetMe`, then one more after
    /// each idle time on the same connection, noting whether it had to be opened again.
    Keepalive {
        /// Idle times in seconds, in order.
        #[arg(long, value_delimiter = ',', default_value = "50,70,100,150,240")]
        idle: Vec<u64>,
    },
    /// A WebSocket upgrade request to the realtime endpoint without a secret (it is refused;
    /// the refusal shows whether a non-browser client gets through). No audio, no call.
    Ws {
        #[arg(long, default_value = "wss://api.x.ai/v1/realtime")]
        url: String,
        /// Send an `Origin` header (a browser would).
        #[arg(long)]
        origin: Option<String>,
        /// Offer ALPN `http/1.1` instead of none.
        #[arg(long)]
        alpn_http11: bool,
    },
    /// One token refresh (`POST /oauth/token`). ROTATES the refresh token: any other
    /// stored copy of this session stops working and needs a new login afterwards.
    Refresh {
        #[arg(long)]
        yes_rotate: bool,
    },
}

// ---------------------------------------------------------------------------------------------
// Protobuf wire shapes
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(crate) enum Val<'a> {
    Varint(u64),
    Fixed64,
    Fixed32,
    Len(&'a [u8]),
}

pub(crate) fn varint(data: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    for (i, &b) in data.iter().enumerate().take(10) {
        value |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some((value, &data[i + 1..]));
        }
    }
    None
}

/// The fields of a message, or `None` if `data` is not a well-formed one.
pub(crate) fn fields(mut data: &[u8]) -> Option<Vec<(u32, Val<'_>)>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let (tag, rest) = varint(data)?;
        let field = u32::try_from(tag >> 3).ok().filter(|f| *f != 0)?;
        data = rest;
        let val = match tag & 7 {
            0 => {
                let (v, rest) = varint(data)?;
                data = rest;
                Val::Varint(v)
            }
            1 => {
                data = data.get(8..)?;
                Val::Fixed64
            }
            2 => {
                let (len, rest) = varint(data)?;
                let len = usize::try_from(len).ok()?;
                if rest.len() < len {
                    return None;
                }
                let (v, rest) = rest.split_at(len);
                data = rest;
                Val::Len(v)
            }
            5 => {
                data = data.get(4..)?;
                Val::Fixed32
            }
            _ => return None,
        };
        out.push((field, val));
    }
    Some(out)
}

pub(crate) fn text_of<'a>(fields: &[(u32, Val<'a>)], number: u32) -> Option<&'a str> {
    fields.iter().find_map(|(n, v)| match v {
        Val::Len(b) if *n == number => std::str::from_utf8(b).ok(),
        _ => None,
    })
}

pub(crate) fn bytes_of<'a>(fields: &[(u32, Val<'a>)], number: u32) -> Option<&'a [u8]> {
    fields.iter().find_map(|(n, v)| match v {
        Val::Len(b) if *n == number => Some(*b),
        _ => None,
    })
}

pub(crate) fn all_bytes<'a>(fields: &[(u32, Val<'a>)], number: u32) -> Vec<&'a [u8]> {
    fields
        .iter()
        .filter_map(|(n, v)| match v {
            Val::Len(b) if *n == number => Some(*b),
            _ => None,
        })
        .collect()
}

pub(crate) fn varint_of(fields: &[(u32, Val<'_>)], number: u32) -> Option<u64> {
    fields.iter().find_map(|(n, v)| match v {
        Val::Varint(x) if *n == number => Some(*x),
        _ => None,
    })
}

#[derive(Default)]
pub(crate) struct Stat {
    n: u64,
    kinds: BTreeSet<&'static str>,
    min: usize,
    max: usize,
    small: BTreeSet<u64>,
    large: bool,
}

pub(crate) type Shape = BTreeMap<Vec<u32>, Stat>;

/// Adds the fields of `data` (a message) to `out`, descending into anything that parses as a
/// nested message. A string that happens to be a well-formed message is reported as one; the
/// reader has to compare with the schema.
pub(crate) fn shape_into(data: &[u8], prefix: &[u32], out: &mut Shape, depth: u8) {
    let Some(list) = fields(data) else { return };
    for (number, val) in list {
        let mut path = prefix.to_vec();
        path.push(number);
        let mut nested = None;
        {
            let stat = out.entry(path.clone()).or_default();
            stat.n += 1;
            match val {
                Val::Varint(v) => {
                    stat.kinds.insert("varint");
                    if v < 64 {
                        stat.small.insert(v);
                    } else {
                        stat.large = true;
                    }
                }
                Val::Fixed64 => {
                    stat.kinds.insert("fixed64");
                }
                Val::Fixed32 => {
                    stat.kinds.insert("fixed32");
                }
                Val::Len(b) => {
                    if stat
                        .kinds
                        .iter()
                        .all(|k| !matches!(*k, "msg" | "text" | "bytes"))
                    {
                        stat.min = b.len();
                    }
                    stat.min = stat.min.min(b.len());
                    stat.max = stat.max.max(b.len());
                    let plausible = depth < 8
                        && !b.is_empty()
                        && fields(b).is_some_and(|f| f.iter().all(|(n, _)| *n <= 1000));
                    if b.is_empty() {
                        stat.kinds.insert("empty");
                    } else if plausible {
                        stat.kinds.insert("msg");
                        nested = Some(b);
                    } else if std::str::from_utf8(b).is_ok() {
                        stat.kinds.insert("text");
                    } else {
                        stat.kinds.insert("bytes");
                    }
                }
            }
        }
        if let Some(b) = nested {
            shape_into(b, &path, out, depth + 1);
        }
    }
}

pub(crate) fn print_shape(title: &str, shape: &Shape) {
    print!("{}", format_shape(title, shape));
}

/// The fields of a shape, one per line, under `title`.
pub(crate) fn format_shape(title: &str, shape: &Shape) -> String {
    let mut text = format!("{title}\n");
    for (path, stat) in shape {
        let name = path
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(".");
        let kinds = stat.kinds.iter().copied().collect::<Vec<_>>().join("|");
        let mut extra = String::new();
        if stat
            .kinds
            .iter()
            .any(|k| matches!(*k, "msg" | "text" | "bytes"))
        {
            extra.push_str(&format!(" len {}..{}", stat.min, stat.max));
        }
        if stat.kinds.contains("varint") {
            if stat.large {
                extra.push_str(" (large values)");
            } else {
                extra.push_str(&format!(" values {:?}", stat.small));
            }
        }
        text.push_str(&format!("    {name:<14} x{:<5} {kinds}{extra}\n", stat.n));
    }
    text
}

pub(crate) fn shape_of(data: &[u8]) -> Shape {
    let mut shape = Shape::new();
    shape_into(data, &[], &mut shape, 0);
    shape
}

// ---------------------------------------------------------------------------------------------
// What may be printed
// ---------------------------------------------------------------------------------------------

/// A protocol constant: one short lower-case-ish token.
pub(crate) fn token(value: &str) -> Option<&str> {
    let ok = !value.is_empty()
        && value.len() <= 40
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
        && !looks_like_id(value);
    ok.then_some(value)
}

pub(crate) fn looks_like_id(word: &str) -> bool {
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    let hex = word.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    word.contains('@') || digits >= 4 || (hex && word.len() >= 12)
}

pub(crate) fn show(value: Option<&str>) -> String {
    match value {
        None => "-".into(),
        Some("") => "\"\"".into(),
        Some(v) => token(v).map_or_else(|| format!("<text, {} bytes>", v.len()), String::from),
    }
}

/// A server message with anything that could be an id or an address removed.
pub(crate) fn sanitize(message: &str) -> String {
    let words: Vec<String> = message
        .split_whitespace()
        .take(40)
        .map(|w| {
            if looks_like_id(w) || w.len() > 32 {
                "<redacted>".to_owned()
            } else {
                w.to_owned()
            }
        })
        .collect();
    words.join(" ")
}

pub(crate) fn describe(error: &Error) -> String {
    match error {
        Error::Rpc(e) => {
            let details: Vec<&str> = e.details.iter().map(|d| d.type_name.as_str()).collect();
            format!(
                "rpc error {:?}: \"{}\"; details {:?}; ErrorDetails.error {}",
                e.code,
                sanitize(&e.message),
                details,
                e.error_details_code()
            )
        }
        other => other.to_string(),
    }
}

/// JSON keys whose values are protocol constants.
const ENUM_KEYS: &[&str] = &[
    "kind",
    "type",
    "role",
    "status",
    "state",
    "phase",
    "outcome",
    "ending",
    "variant",
    "surface",
    "level",
    "tool",
    "toolName",
    "mimeType",
    "mime_type",
    "source",
    "decision",
    "scope",
    "channel",
    "channelSender",
];

fn safe_key(key: &str) -> String {
    let ok = !key.is_empty()
        && key.len() <= 40
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'$'))
        && !looks_like_id(key);
    if ok {
        key.to_owned()
    } else {
        "<key>".to_owned()
    }
}

/// Key paths and value types of a JSON document; values only for [`ENUM_KEYS`].
pub(crate) fn json_shape(value: &Value, path: &str, out: &mut BTreeMap<String, BTreeSet<String>>) {
    let kind = match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => format!("bool={b}"),
        Value::Number(_) => "number".to_owned(),
        Value::String(s) => {
            let key = path.rsplit('.').next().unwrap_or("");
            match token(s).filter(|_| ENUM_KEYS.contains(&key)) {
                Some(t) => format!("string={t}"),
                None if s.is_empty() => "string(empty)".to_owned(),
                None => "string".to_owned(),
            }
        }
        Value::Array(items) => {
            for item in items {
                json_shape(item, &format!("{path}[]"), out);
            }
            if items.is_empty() {
                "array(empty)".to_owned()
            } else {
                "array".to_owned()
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                json_shape(item, &format!("{path}.{}", safe_key(key)), out);
            }
            "object".to_owned()
        }
    };
    out.entry(path.to_owned()).or_default().insert(kind);
}

// ---------------------------------------------------------------------------------------------
// Calls
// ---------------------------------------------------------------------------------------------

fn big() -> CallOpts<'static> {
    CallOpts {
        timeout: Some(Duration::from_secs(30)),
        max_response: 16 * 1024 * 1024,
        ..CallOpts::default()
    }
}

async fn raw(session: &Sess<'_>, path: &str, body: &[u8]) -> Result<Vec<u8>, Error> {
    let mut body = body;
    let started = Instant::now();
    let result = session
        .unary_raw(path, &mut body, &big(), &mut CallMeta::default())
        .await;
    let method = path.rsplit('/').next().unwrap_or(path);
    match &result {
        Ok(answer) => println!(
            "{method}: ok, {} bytes, {} ms",
            answer.len(),
            started.elapsed().as_millis()
        ),
        Err(e) => println!(
            "{method}: {}, {} ms",
            describe(e),
            started.elapsed().as_millis()
        ),
    }
    // A polite client: never back to back.
    embassy_time::Timer::after(Duration::from_millis(300)).await;
    result
}

pub(crate) fn field_text(number: u32, value: &str) -> Vec<u8> {
    let mut out = Vec::new();
    grokclient::grokpb::prost::encoding::string::encode(number, &value.to_owned(), &mut out);
    out
}

struct BotInfo {
    agent_id: String,
    harness: String,
    avatar_url: Option<String>,
}

/// The bots in the server's order (the positions the probes take).
async fn bot_list(session: &Sess<'_>, quiet: bool) -> Result<(Vec<BotInfo>, Vec<u8>), String> {
    let req = pb::ListGrokBotAgentsRequest {
        include_team_agents: Some(true),
        ..Default::default()
    };
    let answer = session
        .unary_raw(
            pb::grok_bot_service::LIST_GROK_BOT_AGENTS,
            &mut req.encode_to_vec().as_slice(),
            &big(),
            &mut CallMeta::default(),
        )
        .await
        .map_err(|e| format!("ListGrokBotAgents: {}", describe(&e)))?;
    let top = fields(&answer).ok_or("ListGrokBotAgents: the answer is not a message")?;
    let bots = all_bytes(&top, 1)
        .into_iter()
        .filter_map(|raw| {
            let f = fields(raw)?;
            Some(BotInfo {
                agent_id: text_of(&f, 12)?.to_owned(),
                harness: text_of(&f, 13).unwrap_or("").to_owned(),
                avatar_url: text_of(&f, 9).filter(|u| !u.is_empty()).map(String::from),
            })
        })
        .collect::<Vec<_>>();
    if !quiet {
        println!(
            "ListGrokBotAgents: ok, {} bytes, {} bots",
            answer.len(),
            bots.len()
        );
    }
    embassy_time::Timer::after(Duration::from_millis(300)).await;
    Ok((bots, answer))
}

fn pick(bots: &[BotInfo], position: usize) -> Result<&BotInfo, String> {
    position
        .checked_sub(1)
        .and_then(|i| bots.get(i))
        .ok_or_else(|| format!("no bot {position}: the account has {}", bots.len()))
}

fn url_parts(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let path = rest[host.len()..].split('?').next().unwrap_or("");
    let ext = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map_or("none", |(_, ext)| if ext.len() <= 5 { ext } else { "?" });
    let segments = path.split('/').filter(|s| !s.is_empty()).count();
    format!(
        "{scheme}://{host}/<{segments} path segments, {} bytes>, extension {ext}, query {}",
        path.len(),
        if rest.contains('?') {
            "present"
        } else {
            "none"
        }
    )
}

// ---------------------------------------------------------------------------------------------
// The probes
// ---------------------------------------------------------------------------------------------

pub async fn run(
    probe: Probe,
    session: &Sess<'_>,
    machine: &MachineRecord,
) -> Result<(), String> {
    match probe {
        Probe::Me => {
            let answer = raw(session, pb::dashboard_service::GET_ME, &[])
                .await
                .map_err(|e| describe(&e))?;
            print_shape("GetMeResponse fields:", &shape_of(&answer));
            let exp = session.access_expires_at_ms();
            let now = session.time().now_ms_or_zero();
            if let Some(exp) = exp {
                println!(
                    "access token: expires in {:.1} h",
                    (exp as f64 - now as f64) / 3_600_000.0
                );
            }
        }
        Probe::Time => {
            let local = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            session.sync_time().await.map_err(|e| describe(&e))?;
            let server = session.time().now_ms_or_zero() as i64;
            println!(
                "sync_time: ok; server clock minus local clock = {} ms (the Date header has one-second resolution)",
                server - local
            );
        }
        Probe::Bots => bots(session).await?,
        Probe::Statuses => statuses(session).await?,
        Probe::Sessions { bot } => {
            let (bots, _) = bot_list(session, true).await?;
            let bot = pick(&bots, bot)?;
            let req = pb::ListGrokBotAgentSessionsRequest {
                agent_id: bot.agent_id.clone(),
            };
            let answer = raw(
                session,
                pb::grok_bot_service::LIST_GROK_BOT_AGENT_SESSIONS,
                &req.encode_to_vec(),
            )
            .await
            .map_err(|e| describe(&e))?;
            let typed = pb::ListGrokBotAgentSessionsResponse::decode(answer.as_slice())
                .map_err(|_| "the typed decode failed")?;
            let kinds: Vec<i32> = typed.sessions.iter().map(|s| s.kind).collect();
            let main = typed
                .sessions
                .iter()
                .filter(|s| s.session_id.is_empty())
                .count();
            println!(
                "sessions: {}; kinds {:?}; with an empty session_id: {main}",
                typed.sessions.len(),
                kinds
            );
            print_shape(
                "ListGrokBotAgentSessionsResponse fields:",
                &shape_of(&answer),
            );
        }
        Probe::Rows {
            bot,
            limit,
            before,
            session: which,
            typed,
            channels,
        } => rows(session, bot, limit, before, which, typed, channels).await?,
        Probe::Watch {
            bot,
            seconds,
            inline_max,
            replay,
            typed,
            no_previews,
        } => {
            if typed {
                watch_typed(session, &bot, seconds, inline_max).await?
            } else {
                watch_raw(session, &bot, seconds, inline_max, replay, !no_previews).await?
            }
        }
        Probe::Skills { bot, max_bots } => skills(session, bot, max_bots).await?,
        Probe::Avatar { bot, save } => avatar(session, bot, save.as_deref()).await?,
        Probe::Computer {
            seconds,
            reconnect_at,
            limit,
            poll_every,
            label,
        } => {
            computer(
                session,
                machine,
                seconds,
                reconnect_at,
                limit,
                poll_every,
                label,
            )
            .await?
        }
        Probe::Keepalive { idle } => {
            let pool = session.pool();
            let mut conn = HttpConn::new(
                pool.connector(),
                pool.origin().clone(),
                ConnRole::Unary,
                ConnConfig {
                    // Never give the connection up on our side.
                    max_idle: Duration::from_secs(24 * 3600),
                    ..ConnConfig::default()
                },
            );
            let rpc = Rpc {
                info: session.client_info(),
                time: session.time(),
            };
            let mut waits = vec![0u64];
            waits.extend(idle);
            for wait in waits {
                embassy_time::Timer::after(Duration::from_secs(wait)).await;
                let headers = user_headers(session).await?;
                let before = conn.stats().connects;
                let started = Instant::now();
                let result = rpc
                    .unary_bytes(
                        &mut conn,
                        &Auth::User(&headers),
                        pb::dashboard_service::GET_ME,
                        &mut [].as_slice(),
                        &CallOpts::default(),
                        &mut CallMeta::default(),
                    )
                    .await;
                println!(
                    "after {wait:>3} s idle: {}; connection {}; {} ms",
                    match &result {
                        Ok(_) => "ok".to_owned(),
                        Err(e) => describe(e),
                    },
                    if conn.stats().connects > before {
                        "opened anew"
                    } else {
                        "reused"
                    },
                    started.elapsed().as_millis()
                );
            }
        }
        Probe::Ws {
            url,
            origin,
            alpn_http11,
        } => crate::probe_voice::ws(&url, origin.as_deref(), alpn_http11).await?,
        Probe::Refresh { yes_rotate } => {
            if !yes_rotate {
                return Err("a refresh rotates the refresh token (other copies of this session then need a new login); pass --yes-rotate".into());
            }
            let before = session.access_expires_at_ms();
            let started = Instant::now();
            session.refresh_now().await.map_err(|e| describe(&e))?;
            let after = session.access_expires_at_ms();
            let now = session.time().now_ms_or_zero();
            println!(
                "refresh: ok in {} ms; access token lifetime now {:.2} h (expiry moved by {:.2} h)",
                started.elapsed().as_millis(),
                after.map_or(f64::NAN, |a| (a as f64 - now as f64) / 3_600_000.0),
                match (before, after) {
                    (Some(b), Some(a)) => (a as f64 - b as f64) / 3_600_000.0,
                    _ => f64::NAN,
                }
            );
            let me = session.get_me().await.map_err(|e| describe(&e))?;
            println!(
                "GetMe with the new token: ok (auth id {} bytes)",
                me.auth_id.len()
            );
        }
    }
    Ok(())
}

async fn bots(session: &Sess<'_>) -> Result<(), String> {
    let (list, answer) = bot_list(session, false).await?;
    let top = fields(&answer).ok_or("not a message")?;
    let mut top_fields: BTreeMap<u32, usize> = BTreeMap::new();
    for (n, _) in &top {
        *top_fields.entry(*n).or_default() += 1;
    }
    println!("top-level fields (number: count): {top_fields:?}");
    println!("truncated (field 3): {:?}", varint_of(&top, 3));
    let mut shape = Shape::new();
    for (position, raw) in all_bytes(&top, 1).into_iter().enumerate() {
        shape_into(raw, &[], &mut shape, 0);
        let Some(f) = fields(raw) else { continue };
        let version = f.iter().find(|(n, _)| *n == 8).map(|(_, v)| match v {
            Val::Varint(_) => "varint",
            Val::Len(_) => "text",
            _ => "fixed",
        });
        println!(
            "bot {}: {} bytes; harness {}; kind {:?}; role {}; visibility {:?}; viewer_is_owner {:?}; team {}; avatar shape {} colour {} version {:?} url {}; voice {} language {}",
            position + 1,
            raw.len(),
            show(text_of(&f, 13)),
            varint_of(&f, 19),
            show(text_of(&f, 14)),
            varint_of(&f, 15),
            varint_of(&f, 17),
            if varint_of(&f, 16).is_some() { "set" } else { "-" },
            show(text_of(&f, 6)),
            show(text_of(&f, 7)),
            version,
            text_of(&f, 9).map_or("-".to_owned(), url_parts),
            if text_of(&f, 25).is_some() { "set" } else { "-" },
            show(text_of(&f, 27)),
        );
    }
    print_shape("GrokBotAgent fields over all bots:", &shape);
    // The same through the typed client, as the device reads it (stream-parsed).
    let chats = Chats::new(session);
    let typed = chats
        .list_bots(&ListLimits::default())
        .await
        .map_err(|e| format!("typed list_bots: {}", describe(&e)))?;
    let same = typed.len() == list.len().min(ListLimits::default().max_items)
        && typed
            .iter()
            .zip(&list)
            .all(|(a, b)| a.agent_id == b.agent_id && a.harness == b.harness);
    println!(
        "typed Chats::list_bots: {} bots, server-run {}, with picture {}; agrees with the raw answer: {same}",
        typed.len(),
        typed.iter().filter(|b| b.is_server_run()).count(),
        typed.iter().filter(|b| b.avatar_url.is_some()).count(),
    );
    // The desktop's other form of the request.
    embassy_time::Timer::after(Duration::from_millis(300)).await;
    let plain = raw(session, pb::grok_bot_service::LIST_GROK_BOT_AGENTS, &[]).await;
    if let Ok(plain) = plain {
        let n = fields(&plain).map_or(0, |f| all_bytes(&f, 1).len());
        println!("with an empty request: {n} bots");
    }
    Ok(())
}

async fn statuses(session: &Sess<'_>) -> Result<(), String> {
    let (bots, _) = bot_list(session, false).await?;
    let settings = raw(
        session,
        pb::grok_bot_service::GET_GROK_BOT_USER_RUNTIME_SETTINGS,
        &[],
    )
    .await;
    if let Ok(answer) = &settings {
        print_shape(
            "GetGrokBotUserRuntimeSettingsResponse fields:",
            &shape_of(answer),
        );
        let main = fields(answer)
            .and_then(|f| bytes_of(&f, 1).and_then(fields))
            .and_then(|f| text_of(&f, 9).map(String::from));
        let position = main
            .as_ref()
            .and_then(|id| bots.iter().position(|b| &b.agent_id == id));
        println!(
            "main_agent_id: {}; it is bot {:?} of the list",
            if main.is_some() { "set" } else { "unset" },
            position.map(|p| p + 1)
        );
    }
    // Which bots were active most recently (positions only), from the per-user state.
    if let Ok(answer) = session
        .unary_raw(
            pb::grok_bot_service::LIST_GROK_BOT_AGENT_STATUSES,
            &mut [].as_slice(),
            &big(),
            &mut CallMeta::default(),
        )
        .await
    {
        let now = session.time().now_ms_or_zero();
        let mut order: Vec<(u64, usize)> = fields(&answer)
            .unwrap_or_default()
            .iter()
            .filter_map(|(_, v)| match v {
                Val::Len(status) => fields(status),
                _ => None,
            })
            .filter_map(|status| {
                let id = text_of(&status, 1)?;
                let position = bots.iter().position(|b| b.agent_id == id)? + 1;
                let client = bytes_of(&status, 3).and_then(fields)?;
                Some((varint_of(&client, 4).unwrap_or(0), position))
            })
            .collect();
        order.sort_unstable_by(|a, b| b.cmp(a));
        let listing: Vec<String> = order
            .iter()
            .map(|(at, position)| {
                format!(
                    "bot {position} ({:.1} days ago)",
                    now.saturating_sub(*at) as f64 / 86_400_000.0
                )
            })
            .collect();
        println!("last activity, most recent first: {}", listing.join(", "));
        embassy_time::Timer::after(Duration::from_millis(300)).await;
    }
    for (label, ids) in [
        ("all (empty list)", Vec::new()),
        (
            "the first bot",
            bots.first()
                .map(|b| b.agent_id.clone())
                .into_iter()
                .collect(),
        ),
    ] {
        let req = pb::ListGrokBotAgentStatusesRequest { agent_ids: ids };
        println!("ListGrokBotAgentStatuses for {label}:");
        if let Ok(answer) = raw(
            session,
            pb::grok_bot_service::LIST_GROK_BOT_AGENT_STATUSES,
            &req.encode_to_vec(),
        )
        .await
        {
            let n = fields(&answer).map_or(0, |f| all_bytes(&f, 1).len());
            println!("  statuses: {n}");
            print_shape("  GrokBotAgentStatus fields:", &shape_of(&answer));
        }
    }
    Ok(())
}

/// The default label of this computer: the host name, without a `.local` or `.localdomain`
/// suffix.
pub(crate) fn host_label() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| {
            h.trim()
                .trim_end_matches(".localdomain")
                .trim_end_matches(".local")
                .to_owned()
        })
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "this computer".into())
}

/// What a page of rows looks like, without their content.
fn report_entries(entries: &[&[u8]]) {
    let mut seqs = Vec::new();
    let mut shape = Shape::new();
    // (entry_kind, body kind, message type) -> (count, min body, max body, key paths)
    type Group = (u64, usize, usize, BTreeMap<String, BTreeSet<String>>);
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    let (mut inline, mut blob, mut omitted, mut bad_json) = (0, 0, 0, 0);
    for raw in entries {
        shape_into(raw, &[], &mut shape, 0);
        let Some(f) = fields(raw) else { continue };
        seqs.push((varint_of(&f, 1).unwrap_or(0), varint_of(&f, 5).unwrap_or(0)));
        let entry_kind = show(text_of(&f, 2));
        if text_of(&f, 4).is_some_and(|h| !h.is_empty()) {
            blob += 1;
        }
        if varint_of(&f, 7) == Some(1) {
            omitted += 1;
        }
        let Some(body) = bytes_of(&f, 3) else {
            groups
                .entry(format!("{entry_kind} (no body)"))
                .or_default()
                .0 += 1;
            continue;
        };
        inline += 1;
        let Ok(doc) = serde_json::from_slice::<Value>(body) else {
            bad_json += 1;
            continue;
        };
        let inner = |path: &[&str]| {
            let mut v = &doc;
            for key in path {
                v = v.get(key)?;
            }
            v.as_str().and_then(token).map(String::from)
        };
        let mut name = format!(
            "{entry_kind} / kind={}",
            inner(&["kind"]).unwrap_or_else(|| "?".into())
        );
        for sub in [["message", "type"], ["event", "type"]] {
            if let Some(t) = inner(&sub) {
                name.push_str(&format!(" / {}.{}={t}", sub[0], sub[1]));
            }
        }
        if let Some(role) = inner(&["role"]) {
            name.push_str(&format!(" / role={role}"));
        }
        let group = groups
            .entry(name)
            .or_insert((0, usize::MAX, 0, BTreeMap::new()));
        group.0 += 1;
        group.1 = group.1.min(body.len());
        group.2 = group.2.max(body.len());
        json_shape(&doc, "$", &mut group.3);
    }
    let descending = seqs.windows(2).all(|w| w[0].0 > w[1].0);
    let ascending = seqs.windows(2).all(|w| w[0].0 < w[1].0);
    let dense = seqs.windows(2).all(|w| w[0].0.abs_diff(w[1].0) == 1);
    println!(
        "rows: {}; seq first {:?} last {:?}; order {}; consecutive seq: {dense}; updated_seq range {:?}..{:?}",
        seqs.len(),
        seqs.first().map(|s| s.0),
        seqs.last().map(|s| s.0),
        match (descending, ascending, seqs.len()) {
            (_, _, 0 | 1) => "n/a",
            (true, _, _) => "newest first",
            (_, true, _) => "oldest first",
            _ => "MIXED",
        },
        seqs.iter().map(|s| s.1).min(),
        seqs.iter().map(|s| s.1).max(),
    );
    println!("bodies: inline {inline}, blob {blob}, omitted {omitted}, not JSON {bad_json}");
    print_shape("GrokBotTranscriptEntry fields:", &shape);
    for (name, (count, min, max, paths)) in &groups {
        if paths.is_empty() {
            println!("  {name}: x{count}");
            continue;
        }
        println!("  {name}: x{count}, body {min}..{max} bytes");
        for (path, kinds) in paths {
            let kinds = kinds.iter().cloned().collect::<Vec<_>>().join(" | ");
            println!("      {path}: {kinds}");
        }
    }
}

async fn rows(
    session: &Sess<'_>,
    bot: usize,
    limit: u32,
    before: Option<u64>,
    which: Option<usize>,
    typed: bool,
    channels: bool,
) -> Result<(), String> {
    let (bots, _) = bot_list(session, true).await?;
    let bot = pick(&bots, bot)?;
    println!("bot harness: {}", show(Some(&bot.harness)));
    let session_id = match which {
        None => String::new(),
        Some(position) => {
            let chats = Chats::new(session);
            let sessions = chats
                .list_sessions(&bot.agent_id)
                .await
                .map_err(|e| describe(&e))?;
            position
                .checked_sub(1)
                .and_then(|i| sessions.get(i))
                .map(|s| s.session_id.clone())
                .ok_or("no such session")?
        }
    };
    let req = pb::ListGrokBotTranscriptEntriesRequest {
        agent_id: bot.agent_id.clone(),
        before_seq: before,
        limit,
        session_id: session_id.clone(),
        ..Default::default()
    };
    let answer = raw(
        session,
        pb::grok_bot_service::LIST_GROK_BOT_TRANSCRIPT_ENTRIES,
        &req.encode_to_vec(),
    )
    .await
    .map_err(|e| describe(&e))?;
    let top = fields(&answer).ok_or("not a message")?;
    let mut top_shape = Shape::new();
    for (n, v) in &top {
        if *n != 1 {
            let mut one = Vec::new();
            // Re-encode the single field to reuse the shape printer.
            match v {
                Val::Varint(x) => {
                    grokclient::grokpb::prost::encoding::uint64::encode(*n, x, &mut one)
                }
                Val::Len(b) => {
                    grokclient::grokpb::prost::encoding::bytes::encode(*n, &b.to_vec(), &mut one)
                }
                _ => {}
            }
            shape_into(&one, &[], &mut top_shape, 0);
        }
    }
    println!(
        "asked for limit {limit}, before_seq {}; generation {:?}; next_before_seq (8) {}",
        if before.is_some() { "set" } else { "unset" },
        varint_of(&top, 2),
        match varint_of(&top, 8) {
            Some(v) => format!("{v}"),
            None => "absent".into(),
        }
    );
    print_shape("response fields other than entries:", &top_shape);
    report_entries(&all_bytes(&top, 1));
    if channels {
        let mask = |text: &str| {
            let mut out = String::new();
            let mut run = String::new();
            for c in text.chars().chain(std::iter::once(' ')) {
                if c.is_ascii_hexdigit() {
                    run.push(c);
                } else {
                    out.push_str(if run.len() >= 4 { "#" } else { run.as_str() });
                    run.clear();
                    out.push(c);
                }
            }
            out.trim_end().chars().take(60).collect::<String>()
        };
        if let Some(doc) = all_bytes(&top, 1)
            .first()
            .and_then(|e| fields(e))
            .and_then(|f| bytes_of(&f, 3).and_then(|b| serde_json::from_slice::<Value>(b).ok()))
        {
            let keys: Vec<String> = doc
                .as_object()
                .map_or(Vec::new(), |o| o.keys().map(|k| safe_key(k)).collect());
            println!(
                "newest row: members {keys:?}; channel {:?}; channelSender {:?}; author.kind {:?}",
                doc["channel"].as_str().map(mask),
                doc["channelSender"].as_str().map(mask),
                doc["author"]["kind"].as_str().and_then(token)
            );
        }
    }
    if typed {
        let chats = Chats::new(session);
        let chat = ChatRef {
            agent_id: bot.agent_id.clone(),
            session_id,
        };
        let page = chats
            .list_rows(&chat, before, limit, &RowLimits { max_text: 2048 })
            .await
            .map_err(|e| format!("typed list_rows: {}", describe(&e)))?;
        let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
        for row in &page.rows {
            *kinds
                .entry(format!(
                    "{:?}{}{}",
                    row.kind,
                    if row.detail.is_empty() {
                        String::new()
                    } else {
                        format!("({})", show(Some(&row.detail)))
                    },
                    match row.body {
                        RowBody::Inline => "",
                        RowBody::Omitted => " [omitted]",
                        RowBody::Blob => " [blob]",
                    }
                ))
                .or_default() += 1;
        }
        let empty_text = page.rows.iter().filter(|r| r.text.is_empty()).count();
        println!(
            "typed Chats::list_rows(limit {limit}): {} rows, generation {}, next_before_seq {:?}, seq {:?}..{:?}; rows without text: {empty_text}; with timestamp: {}; truncated: {}",
            page.rows.len(),
            page.generation,
            page.next_before_seq,
            page.rows.first().map(|r| r.seq),
            page.rows.last().map(|r| r.seq),
            page.rows.iter().filter(|r| r.timestamp_ms > 0).count(),
            page.rows.iter().filter(|r| r.truncated).count(),
        );
        println!("typed row kinds: {kinds:?}");
        // The desktop's farewell after a call reaches the bot as a task: does it show as a row?
        let farewells: Vec<u64> = page
            .rows
            .iter()
            .filter(|r| r.text.trim() == grokvoice::harness::FAREWELL)
            .map(|r| r.seq)
            .collect();
        println!(
            "rows whose text is the call farewell (\"The call ended. …\"): {} (seq {farewells:?}); their kinds {:?}",
            farewells.len(),
            page.rows
                .iter()
                .filter(|r| farewells.contains(&r.seq))
                .map(|r| format!("{:?}", r.kind))
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

pub(crate) const FRAME_NAMES: &[&str] = &[
    "?",
    "connected",
    "rows",
    "cleared",
    "cursor_too_old",
    "heartbeat",
    "agent_state",
    "computer_actions",
    "agent_state_changed",
    "turn_failed",
    "roster_changed",
    "box_state",
    "page_title_changed",
    "client_event",
    "reply_preview",
];

pub(crate) async fn user_headers(session: &Sess<'_>) -> Result<UserHeaders, String> {
    let pairs = session
        .user_headers("application/connect+proto")
        .await
        .map_err(|e| describe(&e))?;
    let get = |name: &str| {
        pairs
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    Ok(UserHeaders {
        token: get("authorization")
            .trim_start_matches("Bearer ")
            .to_owned(),
        team_id: get("x-cursor-team-id").parse().ok(),
        checksum: get("x-cursor-checksum"),
        ghost_mode: get("x-ghost-mode") != "false",
        request_id: get("x-request-id"),
    })
}

async fn watch_raw(
    session: &Sess<'_>,
    positions: &[usize],
    seconds: u64,
    inline_max: u32,
    replay: bool,
    previews: bool,
) -> Result<(), String> {
    let (bots, _) = bot_list(session, true).await?;
    let mut cursors = Vec::new();
    for position in positions {
        let bot = pick(&bots, *position)?;
        // Where the chat ends now: generation and the highest updated_seq of its newest rows.
        let req = pb::ListGrokBotTranscriptEntriesRequest {
            agent_id: bot.agent_id.clone(),
            limit: 5,
            ..Default::default()
        };
        let page: pb::ListGrokBotTranscriptEntriesResponse = session
            .unary(
                pb::grok_bot_service::LIST_GROK_BOT_TRANSCRIPT_ENTRIES,
                &req,
                Duration::from_secs(15),
            )
            .await
            .map_err(|e| describe(&e))?;
        let after = page
            .entries
            .iter()
            .map(|e| e.updated_seq)
            .max()
            .unwrap_or(0);
        cursors.push(pb::GrokBotTranscriptCursor {
            agent_id: bot.agent_id.clone(),
            generation: page.generation,
            after_updated_seq: if replay { 0 } else { after },
            session_id: String::new(),
        });
    }
    let req = pb::WatchGrokBotTranscriptsRequest {
        cursors,
        include_unlisted_agents: Some(true),
        inline_body_max_bytes: inline_max,
        accept_reply_previews: previews.then_some(true),
    };
    println!(
        "WatchGrokBotTranscripts: {} cursor(s), include_unlisted_agents, inline_body_max_bytes {inline_max}, previews {previews}",
        req.cursors.len()
    );
    let pool = session.pool();
    let mut conn = HttpConn::new(
        pool.connector(),
        pool.origin().clone(),
        ConnRole::ChatWatch,
        WatchConfig::default().conn,
    );
    let headers = user_headers(session).await?;
    let rpc = Rpc {
        info: session.client_info(),
        time: session.time(),
    };
    let started = Instant::now();
    rpc.open_stream(
        &mut conn,
        &Auth::User(&headers),
        pb::grok_bot_service::WATCH_GROK_BOT_TRANSCRIPTS,
        &req,
        Duration::from_secs(20),
    )
    .await
    .map_err(|e| format!("the stream was refused: {}", describe(&e)))?;
    println!("stream open after {} ms", started.elapsed().as_millis());
    let mut last = Instant::now();
    let mut longest_gap = 0u64;
    let mut heartbeat_gaps = Vec::new();
    let mut last_heartbeat: Option<Instant> = None;
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    let ids: Vec<&str> = bots.iter().map(|b| b.agent_id.as_str()).collect();
    let position_of = |id: Option<&str>| {
        id.and_then(|id| ids.iter().position(|x| *x == id))
            .map_or("?".to_owned(), |p| (p + 1).to_string())
    };
    loop {
        let left = Duration::from_secs(seconds).checked_sub(started.elapsed());
        let Some(left) = left else { break };
        let head = match with_timeout(left, connect::next_envelope(&mut conn)).await {
            Err(_) => break,
            Ok(Err(e)) => {
                println!(
                    "+{:>6.1}s stream failed: {}",
                    started.elapsed().as_millis() as f64 / 1000.0,
                    describe(&e)
                );
                break;
            }
            Ok(Ok(head)) => head,
        };
        let at = started.elapsed().as_millis() as f64 / 1000.0;
        let gap = last.elapsed().as_millis();
        longest_gap = longest_gap.max(gap);
        last = Instant::now();
        if head.is_end() {
            let end = connect::read_end(&mut conn, head.len).await;
            println!(
                "+{at:>6.1}s end of stream ({} byte trailer): {}",
                head.len,
                match end {
                    Ok(()) => "clean".to_owned(),
                    Err(e) => describe(&e),
                }
            );
            break;
        }
        // Read the payload raw (frames with rows can be large).
        let mut payload = Vec::new();
        let mut remaining = head.len as usize;
        while remaining > 0 {
            let piece = conn.fill().await.map_err(|e| describe(&e))?;
            if piece.is_empty() {
                return Err("the stream was cut inside a frame".into());
            }
            let n = piece.len().min(remaining);
            payload.extend_from_slice(&piece[..n]);
            conn.consume(n);
            remaining -= n;
        }
        let Some(frame) = fields(&payload) else {
            println!(
                "+{at:>6.1}s a frame that is not a message ({} bytes)",
                payload.len()
            );
            continue;
        };
        let Some((number, Val::Len(inner))) = frame.first().copied() else {
            println!("+{at:>6.1}s an empty frame");
            continue;
        };
        let name = FRAME_NAMES
            .get(number as usize)
            .copied()
            .unwrap_or("unknown");
        *counts.entry(name).or_default() += 1;
        let f = fields(inner).unwrap_or_default();
        let detail = match number {
            1 => format!(
                "stream_id {} bytes; server time minus ours {} ms; absolute_lifetime_ms {:?}",
                text_of(&f, 1).map_or(0, str::len),
                varint_of(&f, 2).map_or(0, |t| t as i64 - session.time().now_ms_or_zero() as i64),
                varint_of(&f, 3)
            ),
            5 => {
                let gap = last_heartbeat.map(|t| t.elapsed().as_millis());
                last_heartbeat = Some(Instant::now());
                if let Some(gap) = gap {
                    heartbeat_gaps.push(gap);
                }
                if heartbeat_gaps.len() > 3 {
                    // Not every heartbeat needs a line.
                    continue;
                }
                format!("since the previous heartbeat: {gap:?} ms")
            }
            6 => {
                let live = all_bytes(&f, 1);
                let client = all_bytes(&f, 3);
                let mut shape = Shape::new();
                shape_into(inner, &[], &mut shape, 0);
                let running = live
                    .iter()
                    .filter(|l| fields(l).is_some_and(|x| varint_of(&x, 2) == Some(1)))
                    .count();
                let unread = client
                    .iter()
                    .filter(|c| fields(c).is_some_and(|x| varint_of(&x, 3).unwrap_or(0) > 0))
                    .count();
                let preview = client
                    .iter()
                    .filter(|c| {
                        fields(c).is_some_and(|x| text_of(&x, 8).is_some_and(|p| !p.is_empty()))
                    })
                    .count();
                let activity: BTreeSet<String> = live
                    .iter()
                    .filter_map(|l| fields(l))
                    .filter_map(|x| bytes_of(&x, 5).and_then(fields))
                    .map(|a| {
                        format!(
                            "kind={} tool={}",
                            show(text_of(&a, 1)),
                            show(text_of(&a, 2))
                        )
                    })
                    .collect();
                let which: Vec<String> = live
                    .iter()
                    .chain(client.iter())
                    .filter_map(|x| fields(x))
                    .map(|x| position_of(text_of(&x, 1)))
                    .collect();
                print_shape(
                    &format!(
                        "+{at:>6.1}s agent_state: snapshot {:?}; live x{} (running {running}); client x{} (unread>0: {unread}, with preview: {preview}); activities {activity:?}; bots {which:?}",
                        varint_of(&f, 2),
                        live.len(),
                        client.len()
                    ),
                    &shape,
                );
                continue;
            }
            2 => {
                let entries = all_bytes(&f, 3);
                println!(
                    "+{at:>6.1}s rows: bot {}; generation {:?}; entries {}; deletes {}; replay {:?}; session_id {} bytes; {} bytes",
                    position_of(text_of(&f, 1)),
                    varint_of(&f, 2),
                    entries.len(),
                    all_bytes(&f, 4).len(),
                    varint_of(&f, 5),
                    text_of(&f, 6).map_or(0, str::len),
                    payload.len()
                );
                report_entries(&entries);
                continue;
            }
            14 => format!(
                "bot {}; seq {:?}; text {} bytes; withdrawn {:?}",
                position_of(text_of(&f, 1)),
                varint_of(&f, 4),
                text_of(&f, 5).map_or(0, str::len),
                varint_of(&f, 6)
            ),
            _ => {
                print_shape(
                    &format!(
                        "+{at:>6.1}s {name} (frame field {number}), {} bytes:",
                        payload.len()
                    ),
                    &shape_of(inner),
                );
                continue;
            }
        };
        println!("+{at:>6.1}s {name}: {detail}");
    }
    heartbeat_gaps.sort_unstable();
    println!(
        "watched {:.0} s; frames {counts:?}; longest silence {longest_gap} ms; heartbeat period min/median/max {:?}/{:?}/{:?} ms",
        started.elapsed().as_millis() as f64 / 1000.0,
        heartbeat_gaps.first(),
        heartbeat_gaps.get(heartbeat_gaps.len() / 2),
        heartbeat_gaps.last()
    );
    conn.close();
    Ok(())
}

async fn watch_typed(
    session: &Sess<'_>,
    positions: &[usize],
    seconds: u64,
    inline_max: u32,
) -> Result<(), String> {
    let (bots, _) = bot_list(session, true).await?;
    let chats = Chats::new(session);
    let config = WatchConfig {
        inline_body_max_bytes: inline_max,
        ..WatchConfig::default()
    };
    let mut watch = match positions.first() {
        None => chats.watch_roster(config),
        Some(position) => {
            let bot = pick(&bots, *position)?;
            let chat = ChatRef::main(&bot.agent_id);
            let page = chats
                .list_rows(&chat, None, 5, &RowLimits { max_text: 2048 })
                .await
                .map_err(|e| describe(&e))?;
            chats.watch(chat, Some(&page), config)
        }
    };
    let started = Instant::now();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let (mut with_live, mut with_client, mut unread, mut previews) = (0, 0, 0, 0);
    let mut first_agent_at = None;
    while let Some(left) = Duration::from_secs(seconds).checked_sub(started.elapsed()) {
        let mut updates = Vec::new();
        match with_timeout(left, watch.next(|u| updates.push(u))).await {
            Err(_) => break,
            Ok(Err(e)) => return Err(describe(&e)),
            Ok(Ok(())) => {}
        }
        for update in updates {
            let name = match &update {
                ChatUpdate::Connected => "Connected".to_owned(),
                ChatUpdate::Row(row) => format!("Row({:?})", row.kind),
                ChatUpdate::RowDeleted { .. } => "RowDeleted".to_owned(),
                ChatUpdate::Preview { .. } => "Preview".to_owned(),
                ChatUpdate::Cleared { .. } => "Cleared".to_owned(),
                ChatUpdate::Resync => "Resync".to_owned(),
                ChatUpdate::BotState { .. } => "BotState".to_owned(),
                ChatUpdate::Agent(agent) => {
                    first_agent_at.get_or_insert(started.elapsed().as_millis());
                    seen.insert(agent.agent_id.clone());
                    if agent.live.is_some() {
                        with_live += 1;
                    }
                    if let Some(client) = &agent.client {
                        with_client += 1;
                        if client.unread_count > 0 {
                            unread += 1;
                        }
                        if !client.last_message_preview.is_empty() {
                            previews += 1;
                        }
                    }
                    "Agent".to_owned()
                }
                ChatUpdate::TurnFailed { .. } => "TurnFailed".to_owned(),
                ChatUpdate::Reconnecting { delay_ms } => {
                    println!(
                        "+{:.1}s Reconnecting in {delay_ms} ms",
                        started.elapsed().as_millis() as f64 / 1000.0
                    );
                    "Reconnecting".to_owned()
                }
            };
            *counts.entry(name).or_default() += 1;
        }
    }
    let known = seen
        .iter()
        .filter(|id| bots.iter().any(|b| &b.agent_id == *id))
        .count();
    println!(
        "typed watch, {:.0} s: updates {counts:?}",
        started.elapsed().as_millis() as f64 / 1000.0
    );
    println!(
        "Agent updates: first after {first_agent_at:?} ms; with live state {with_live}, with client state {with_client} (unread>0: {unread}, with preview: {previews}); distinct bots {} of which in the bot list {known} (the list has {})",
        seen.len(),
        bots.len()
    );
    Ok(())
}

async fn skills(session: &Sess<'_>, only: Option<usize>, max_bots: usize) -> Result<(), String> {
    let (bots, _) = bot_list(session, false).await?;
    let user = raw(
        session,
        "/aiserver.v1.GrokBotService/ListGrokBotUserSkills",
        &[],
    )
    .await;
    if let Ok(answer) = &user {
        let f = fields(answer).unwrap_or_default();
        println!(
            "  user skills: {}; held_on_box {:?}",
            all_bytes(&f, 1).len(),
            varint_of(&f, 2)
        );
        print_shape("  ListGrokBotUserSkillsResponse fields:", &shape_of(answer));
    }
    let chosen: Vec<usize> = match only {
        Some(position) => vec![position],
        None => (1..=bots.len().min(max_bots)).collect(),
    };
    for position in chosen {
        let bot = pick(&bots, position)?;
        println!("bot {position} (harness {}):", show(Some(&bot.harness)));
        let by_id = field_text(1, &bot.agent_id);
        if let Ok(answer) = raw(
            session,
            pb::grok_bot_service::LIST_GROK_BOT_AGENT_BOT_SKILLS,
            &by_id,
        )
        .await
        {
            let f = fields(&answer).unwrap_or_default();
            println!(
                "  bot skills: {}; marks_reference_removals {:?}",
                all_bytes(&f, 1).len(),
                varint_of(&f, 2)
            );
            let typed = pb::ListGrokBotAgentBotSkillsResponse::decode(answer.as_slice());
            println!(
                "  typed decode: {}",
                match typed {
                    Ok(t) => format!(
                        "ok, {} skills, with content {}",
                        t.skills.len(),
                        t.skills.iter().filter(|s| s.content.is_some()).count()
                    ),
                    Err(_) => "FAILED".to_owned(),
                }
            );
            print_shape(
                "  ListGrokBotAgentBotSkillsResponse fields:",
                &shape_of(&answer),
            );
        }
        if let Ok(answer) = raw(
            session,
            "/aiserver.v1.GrokBotService/ListGrokBotAgentSkills",
            &by_id,
        )
        .await
        {
            let f = fields(&answer).unwrap_or_default();
            let sources: BTreeSet<String> = all_bytes(&f, 1)
                .into_iter()
                .filter_map(fields)
                .map(|s| show(text_of(&s, 5)))
                .collect();
            println!(
                "  agent skills: {}; sources {sources:?}",
                all_bytes(&f, 1).len()
            );
        }
        // listing_only = 5
        let mut plugins = by_id.clone();
        grokclient::grokpb::prost::encoding::bool::encode(5, &true, &mut plugins);
        if let Ok(answer) = raw(
            session,
            "/aiserver.v1.GrokBotService/GetGrokBotAgentPlugins",
            &plugins,
        )
        .await
        {
            let f = fields(&answer).unwrap_or_default();
            let list = all_bytes(&f, 2);
            let holder = list
                .iter()
                .filter_map(|p| fields(p))
                .filter(|p| varint_of(p, 13) == Some(1))
                .count();
            let mut top: BTreeMap<u32, usize> = BTreeMap::new();
            for (n, _) in &f {
                *top.entry(*n).or_default() += 1;
            }
            println!(
                "  plugins: {}; with is_bot_skills: {holder}; top-level fields {top:?}",
                list.len()
            );
        }
    }
    Ok(())
}

/// Counts a body and keeps its first bytes.
#[derive(Default)]
struct Sniff {
    head: Vec<u8>,
    bytes: u64,
    /// The whole body, if it is wanted.
    keep: Option<Vec<u8>>,
}

impl FetchSink for Sniff {
    async fn data(&mut self, chunk: &[u8]) -> grokclient::Result<()> {
        let room = 32usize.saturating_sub(self.head.len());
        self.head.extend_from_slice(&chunk[..chunk.len().min(room)]);
        self.bytes += chunk.len() as u64;
        if let Some(all) = &mut self.keep {
            all.extend_from_slice(chunk);
        }
        Ok(())
    }
}

async fn avatar(
    session: &Sess<'_>,
    bot: usize,
    save: Option<&std::path::Path>,
) -> Result<(), String> {
    let (bots, _) = bot_list(session, true).await?;
    let with_url: Vec<usize> = bots
        .iter()
        .enumerate()
        .filter(|(_, b)| b.avatar_url.is_some())
        .map(|(i, _)| i + 1)
        .collect();
    println!("bots with an avatar_url: {with_url:?}");
    let bot = pick(&bots, bot)?;
    let Some(url) = &bot.avatar_url else {
        return Err("this bot has no avatar_url".into());
    };
    println!("avatar_url: {}", url_parts(url));
    // How long a signed URL is good for, and what of it is stable between two listings.
    let param = |name: &str| {
        url.split_once('?').and_then(|(_, q)| {
            q.split('&')
                .find_map(|kv| kv.strip_prefix(name).and_then(|v| v.strip_prefix('=')))
        })
    };
    println!(
        "signature parameters: X-Amz-Expires {:?} s; X-Amz-Date present {}; query parameter names {:?}",
        param("X-Amz-Expires").and_then(|v| v.parse::<u64>().ok()),
        param("X-Amz-Date").is_some(),
        url.split_once('?').map_or(Vec::new(), |(_, q)| q
            .split('&')
            .map(|kv| kv.split('=').next().unwrap_or("").to_owned())
            .filter(|k| k.len() <= 32)
            .collect::<Vec<_>>())
    );
    let position = bots
        .iter()
        .position(|b| b.agent_id == bot.agent_id)
        .unwrap_or(0);
    let (again, _) = bot_list(session, true).await?;
    if let Some(second) = again.get(position).and_then(|b| b.avatar_url.as_deref()) {
        let path = |u: &str| u.split('?').next().unwrap_or("").to_owned();
        println!(
            "a second listing: whole URL equal {}; URL without query equal {}",
            second == url,
            path(second) == path(url)
        );
    }
    let same_origin = url.starts_with(&session.origin().base());
    println!("on the backend's own origin (bearer token would be sent): {same_origin}");
    let mut sink = Sniff {
        keep: save.map(|_| Vec::new()),
        ..Sniff::default()
    };
    let opts = FetchOpts {
        max_bytes: 4 * 1024 * 1024,
        ..FetchOpts::default()
    };
    let started = Instant::now();
    let info = session
        .http_get(url, &opts, &mut sink)
        .await
        .map_err(|e| format!("GET failed: {}", describe(&e)))?;
    let format = match sink.head.as_slice() {
        [0x89, b'P', b'N', b'G', ..] => {
            let dim = |at: usize| {
                sink.head
                    .get(at..at + 4)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            };
            format!(
                "PNG {:?}x{:?}, bit depth {:?}, colour type {:?}, interlace {:?}",
                dim(16),
                dim(20),
                sink.head.get(24),
                sink.head.get(25),
                sink.head.get(28)
            )
        }
        [0xff, 0xd8, ..] => "JPEG".to_owned(),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "WebP".to_owned(),
        [b'G', b'I', b'F', ..] => "GIF".to_owned(),
        [b'<', ..] => "markup (SVG or HTML)".to_owned(),
        _ => "unknown".to_owned(),
    };
    println!(
        "GET: status {}, content-type {:?}, content-length {:?}, received {} bytes, redirects {}, {} ms; format by magic: {format}",
        info.status,
        info.content_type,
        info.content_length,
        info.received,
        info.redirects,
        started.elapsed().as_millis()
    );
    if let (Some(path), Some(all)) = (save, &sink.keep) {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut f| f.write_all(all))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        println!("saved {} bytes", all.len());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn computer(
    session: &Sess<'_>,
    machine: &MachineRecord,
    seconds: u64,
    reconnect_at: Option<u64>,
    limit: u32,
    poll_every: u64,
    label: Option<String>,
) -> Result<(), String> {
    let cred = machine
        .credential
        .as_ref()
        .ok_or("no cached computer credential was imported; this probe never issues one")?;
    let now = session.time().now_ms_or_zero();
    if cred.expires_at_ms <= now + 5 * 60 * 1000 {
        return Err(
            "the cached computer credential has expired; this probe never issues one".into(),
        );
    }
    if !cred.backend.is_empty() && cred.backend.trim_end_matches('/') != session.origin().base() {
        return Err("the cached credential belongs to another backend".into());
    }
    println!(
        "credential: valid for {:.1} more days; server_authoritative {}",
        (cred.expires_at_ms - now) as f64 / 86_400_000.0,
        cred.server_authoritative
    );
    let home = std::env::var("HOME").map_err(|_| "HOME is not set")?;
    let label = label.unwrap_or_else(host_label);
    let hello = pb::GrokBotUserComputerHello {
        label,
        local_root: home.clone(),
        terminals_folder: format!("{home}/terminals"),
        standing: if cred.server_authoritative {
            String::new()
        } else {
            "always".into()
        },
        supervised: false,
        variant: "sand".into(),
        server_authoritative: cred.server_authoritative,
        capabilities: Some(pb::GrokBotUserComputerCapabilities {
            messages_op_generation: Some(4),
            ai_tool_setup: Some(true),
            ..Default::default()
        }),
        kind: String::new(),
    };
    let watch_req = pb::WatchGrokBotUserComputerRequestsRequest {
        machine_id: machine.machine_id.clone(),
        credential: cred.credential.clone(),
        hello: Some(hello),
        presence_token: uuid_v4(&OsRng),
    };
    println!(
        "Watch request: {} bytes; hello (label {} bytes, capabilities messages_op_generation 4 + ai_tool_setup)",
        watch_req.encoded_len(),
        watch_req.hello.as_ref().map_or(0, |h| h.label.len())
    );
    let pool = session.pool();
    let rpc = Rpc {
        info: session.client_info(),
        time: session.time(),
    };
    let started = Instant::now();
    let at = |t: Instant| t.elapsed().as_millis() as f64 / 1000.0;
    let mut dials = 0;
    let mut reconnect_at = reconnect_at;
    let mut next_poll: Option<Instant> = None;
    let mut polls = 0u32;
    let mut gaps = Vec::new();
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    'dial: loop {
        dials += 1;
        let mut conn = HttpConn::new(
            pool.connector(),
            pool.origin().clone(),
            ConnRole::Watch,
            ConnConfig {
                rx_buf: 2048,
                tx_buf: 2048,
                ..ConnConfig::default()
            },
        );
        let dialled = Instant::now();
        if let Err(e) = rpc
            .open_stream(
                &mut conn,
                &Auth::Computer,
                pb::grok_bot_service::WATCH_GROK_BOT_USER_COMPUTER_REQUESTS,
                &watch_req,
                Duration::from_secs(35),
            )
            .await
        {
            return Err(format!(
                "+{:.1}s the Watch stream was refused: {} (not retried: this probe never issues a credential)",
                at(started),
                describe(&e)
            ));
        }
        println!(
            "+{:>6.1}s Watch stream {dials} open after {} ms",
            at(started),
            dialled.elapsed().as_millis()
        );
        let mut last = Instant::now();
        loop {
            let elapsed = started.elapsed();
            if elapsed >= Duration::from_secs(seconds) {
                break 'dial;
            }
            if reconnect_at.is_some_and(|s| elapsed >= Duration::from_secs(s)) {
                reconnect_at = None;
                println!("+{:>6.1}s closing the stream to dial again", at(started));
                conn.close();
                drop(conn);
                embassy_time::Timer::after(Duration::from_secs(1)).await;
                continue 'dial;
            }
            // A poll is due: on the unary connection, while the stream stays open.
            if next_poll.is_some_and(|t| Instant::now() >= t) {
                polls += 1;
                next_poll = Some(Instant::now() + Duration::from_secs(poll_every));
                let req = pb::PollGrokBotUserComputerRequestsRequest {
                    machine_id: machine.machine_id.clone(),
                    credential: cred.credential.clone(),
                    ack_ids: Vec::new(),
                    limit,
                };
                let body = req.encode_to_vec();
                let poll_started = Instant::now();
                let mut lease = pool.acquire().await;
                let result = rpc
                    .unary_bytes(
                        &mut lease,
                        &Auth::Computer,
                        pb::grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS,
                        &mut body.as_slice(),
                        &CallOpts {
                            timeout: Some(Duration::from_secs(10)),
                            max_response: 1024 * 1024,
                            ..CallOpts::default()
                        },
                        &mut CallMeta::default(),
                    )
                    .await;
                drop(lease);
                match result {
                    Ok(answer) => {
                        let queued = fields(&answer).map_or(0, |f| all_bytes(&f, 1).len());
                        if polls <= 3 || queued > 0 {
                            println!(
                                "+{:>6.1}s Poll {polls} (limit {limit}, no acks): {} bytes, {queued} queued request(s), {} ms",
                                at(started),
                                answer.len(),
                                poll_started.elapsed().as_millis()
                            );
                        }
                        if queued > 0 {
                            // Kinds only; nothing is run, answered or acknowledged, so the
                            // server delivers the request again to the next real client.
                            let kinds: Vec<u32> = fields(&answer)
                                .unwrap_or_default()
                                .iter()
                                .filter_map(|(_, v)| match v {
                                    Val::Len(q) => fields(q),
                                    _ => None,
                                })
                                .filter_map(|q| bytes_of(&q, 2).and_then(fields))
                                .flat_map(|frame| {
                                    frame
                                        .into_iter()
                                        .map(|(n, _)| n)
                                        .filter(|n| *n != 1)
                                        .collect::<Vec<_>>()
                                })
                                .collect();
                            println!(
                                "         a request arrived (frame kinds {kinds:?}); leaving it unacknowledged and going offline"
                            );
                            break 'dial;
                        }
                    }
                    Err(e) => println!(
                        "+{:>6.1}s Poll {polls}: {}, {} ms",
                        at(started),
                        describe(&e),
                        poll_started.elapsed().as_millis()
                    ),
                }
                continue;
            }
            let mut wait = Duration::from_secs(seconds) - elapsed;
            if let Some(t) = next_poll {
                wait = wait.min(t.saturating_duration_since(Instant::now()));
            }
            if let Some(s) = reconnect_at {
                wait = wait.min(
                    Duration::from_secs(s)
                        .checked_sub(elapsed)
                        .unwrap_or(Duration::from_ticks(0)),
                );
            }
            let next = async {
                let head = connect::next_envelope(&mut conn).await?;
                if head.is_end() {
                    connect::read_end(&mut conn, head.len).await?;
                    return Ok(None);
                }
                connect::read_message::<_, pb::WatchGrokBotUserComputerRequestsEvent>(
                    &mut conn, head.len, 4096,
                )
                .await
                .map(Some)
            };
            let event: Result<Option<pb::WatchGrokBotUserComputerRequestsEvent>, Error> =
                match with_timeout(wait.max(Duration::from_millis(1)), next).await {
                    Err(_) => continue,
                    Ok(r) => r,
                };
            let gap = last.elapsed().as_millis();
            last = Instant::now();
            use pb::watch_grok_bot_user_computer_requests_event::Event;
            match event {
                Err(e) => {
                    println!("+{:>6.1}s the stream failed: {}", at(started), describe(&e));
                    break 'dial;
                }
                Ok(None) => {
                    println!(
                        "+{:>6.1}s the server ended the stream cleanly after {:.1} s",
                        at(started),
                        at(dialled)
                    );
                    *counts.entry("clean end").or_default() += 1;
                    if started.elapsed() + Duration::from_secs(5) >= Duration::from_secs(seconds) {
                        break 'dial;
                    }
                    embassy_time::Timer::after(Duration::from_secs(1)).await;
                    continue 'dial;
                }
                Ok(Some(event)) => match event.event {
                    Some(Event::Connected(c)) => {
                        *counts.entry("connected").or_default() += 1;
                        println!(
                            "+{:>6.1}s connected: pending_request_count {}",
                            at(started),
                            c.pending_request_count
                        );
                        next_poll = Some(Instant::now());
                    }
                    Some(Event::Notify(_)) => {
                        *counts.entry("notify").or_default() += 1;
                        println!("+{:>6.1}s notify", at(started));
                        next_poll = Some(Instant::now());
                    }
                    Some(Event::Heartbeat(h)) => {
                        let n = counts.entry("heartbeat").or_default();
                        *n += 1;
                        gaps.push(gap);
                        if *n <= 3 || h.pending_request_count > 0 {
                            println!(
                                "+{:>6.1}s heartbeat: pending_request_count {}; {gap} ms after the previous event",
                                at(started),
                                h.pending_request_count
                            );
                        }
                        if h.pending_request_count > 0 {
                            next_poll = Some(Instant::now());
                        }
                    }
                    None => {
                        *counts.entry("unknown event").or_default() += 1;
                        println!("+{:>6.1}s an event of an unknown kind", at(started));
                    }
                },
            }
        }
    }
    gaps.sort_unstable();
    println!(
        "observed {:.0} s; streams {dials}; events {counts:?}; polls {polls}; heartbeat gap min/median/max {:?}/{:?}/{:?} ms",
        at(started),
        gaps.first(),
        gaps.get(gaps.len() / 2),
        gaps.last()
    );
    println!("left without Withdraw: presence ends with the stream");
    Ok(())
}
