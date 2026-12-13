//! `grokctl live …`: the write-side checks against the live service, one step per command.
//!
//! These commands **change things in the account** (a chat message, a call, a skill, a served
//! command) and are meant to be run by the person who holds the owner's approval, in the order
//! of `tools/grokctl/README.md`. The limits are in the code, not in the prose:
//!
//! * One target bot per run, chosen by rule in `preflight` (a private bot the user owns, not the
//!   main one, without automation or spend rows, the least recently active) and pinned by a
//!   fingerprint; every later step refuses to act on any other bot.
//! * At most three chat messages, one call (cut after 30 s), one synthesis per run directory.
//! * Any test skill is removed again even if a step in the middle fails.
//! * Every step stops, and marks the run stopped, on two answers with status 401 / 403 or on
//!   one 429.
//!
//! The terminal shows a redacted summary; the detailed trace of each step (request and response
//! heads with credentials as lengths, events with timings, shapes) goes to
//! `<state>/runs/<timestamp>/<step>.log`. Neither holds tokens, ids, names or chat text; the
//! only texts written are the test sentences this tool sends itself and what the service made
//! of them (the recognised dictation, the bot's echo of the test marker as yes / no).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use embassy_time::{Duration, Instant};
use grokclient::chats::{ChatRef, ChatUpdate, Chats, SendOutcome, WatchConfig};
use grokclient::computer::{
    Broker, BrokerConfig, BrokerEvent, BrokerEvents, MachineRecord, NoPrompt, Permission,
};
use grokclient::connect::CallMeta;
use grokclient::grokpb::aiserver::v1 as pb;
use grokclient::grokpb::prost::Message;
use grokclient::session::{sha256_hex, Session};
use grokclient::skills::{skill_content, Ensured, Skills};
use grokclient::transcript::{RowKind, RowLimits};
use grokclient::Error;
use serde_json::{json, Value};

use crate::host::HostStation;
use crate::net::{self, TokioConnector};
use crate::probe::{
    all_bytes, bytes_of, describe, fields, format_shape, shape_of, show, text_of, host_label,
    varint_of,
};
use crate::store::StateDir;

pub(crate) type Sess<'a> = Session<'a, TokioConnector, StateDir>;

/// The most chat messages one run directory may send.
const MAX_MESSAGES: u64 = 3;
/// What the test message asks the bot to run; the first word is the marker looked for.
const TEST_MARKER: &str = "microstation-test";
/// Marks every skill text this tool writes, whatever name the service gives it.
const SKILL_MARK: &str = "microstation-skill";
const SKILL_NAME: &str = "microstation-0000";

const DEFAULT_MESSAGE: &str = "This is an automated protocol test of a new client for my connected computer; nothing else is needed. Please run this exact command on the connected computer, as it is and without wrapping it in anything, and reply with its output in one short line: echo microstation-test && uname -m";

#[derive(Subcommand)]
pub enum Live {
    /// Step 0 (read-only): checks the preconditions, picks the target bot by rule, creates the
    /// run directory with the test audio.
    Preflight {
        /// Where the two test recordings are (`dictation-16k.wav`, `question-16k.wav`).
        #[arg(long, default_value = "tools/grokctl/assets")]
        assets: PathBuf,
        /// A follow-up run: act on the target of this earlier run directory instead of
        /// choosing one (it is the most recently active bot now, so the rule would pick
        /// another and widen the footprint). It must still be a private, owned bot other than
        /// the main one, without automation or spend rows.
        #[arg(long)]
        target_of: Option<PathBuf>,
    },
    /// Steps 1 + 5: serve as the computer from an empty scratch directory, send ONE message to
    /// the target bot, watch the reply and the computer channel, mark the chat read, go offline.
    Chat {
        /// An empty (or new) directory outside any repository; only harmless commands run.
        #[arg(long)]
        root: PathBuf,
        /// The computer's name (default: the host name).
        #[arg(long)]
        label: Option<String>,
        /// The message (default: the test request).
        #[arg(long)]
        text: Option<String>,
        /// Seconds to wait for the reply and the command.
        #[arg(long, default_value_t = 150)]
        wait: u64,
    },
    /// Step 2: dictation. `TranscribeAudio` with the test sentence as WAV.
    Stt {
        /// What the recording says (to score the result).
        #[arg(long, default_value = "The quick brown fox jumps over the lazy dog.")]
        expect: String,
    },
    /// Step 3a: mint a call secret, upgrade the WebSocket, close at once. No audio.
    Mint {
        /// Offer this `Sec-WebSocket-Extensions` value (for instance `permessage-deflate`)
        /// and report whether the server takes it up.
        #[arg(long)]
        offer_extensions: Option<String>,
        /// After the upgrade, send a `session.update` that asks for the bot's audio at this
        /// rate (input stays 24000) and report what the server answers: the event names and
        /// the rates it confirms. No audio is sent.
        #[arg(long)]
        probe_out_rate: Option<u32>,
    },
    /// Step 3b: one call with the target bot: one spoken question, at most 30 s.
    Call {
        /// Interrupt the bot if it is still speaking this long after it began (0: never).
        #[arg(long, default_value_t = 4000)]
        tap_after_ms: u64,
        /// Send the first N ms of the question in one burst as soon as the line is up (speech
        /// buffered during call set-up), then the rest in real time. 0: all in real time.
        #[arg(long, default_value_t = 0)]
        burst_ms: u64,
        /// Hang up this long after the answer ended or was interrupted (what still arrives
        /// after a tap is counted until then).
        #[arg(long, default_value_t = 1500)]
        linger_ms: u64,
        /// Read the call's socket at this many kB/s at most (a reader as slow as a device).
        #[arg(long)]
        read_kbps: Option<u32>,
        /// The socket's receive buffer in bytes (the window the service is offered).
        #[arg(long)]
        rcvbuf: Option<u32>,
        /// The rate of the caller's audio on the wire (`session.update`'s input format):
        /// 24000 (resampled from the 16 kHz recording) or 16000 (as recorded).
        #[arg(long, default_value_t = 24_000)]
        in_rate: u32,
    },
    /// Step 3c: one `TextToSpeech` of a short sentence.
    Tts {
        #[arg(long, default_value = "This is a short test of the speech output.")]
        text: String,
    },
    /// Step 4: add the station skill to the target bot, list, update, list, the error probes,
    /// remove, list. The skill is removed even if a step fails.
    Skills {
        /// The skill text (the firmware's template).
        #[arg(long, default_value = "crates/station/assets/skill.md")]
        skill_file: PathBuf,
    },
    /// Step 9: removes anything a failed step left (test skills, the scratch root), compares
    /// and sums up the traces left.
    Cleanup {
        /// The scratch root of the chat step, to delete.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Research (`say-command.md`): send ONE typed message (for instance "/say Hello.") to the
    /// target bot without serving as a computer, and record every frame of the transcript
    /// watch around it at shape level. With `--look N` nothing is sent: the newest N rows are
    /// reported the same way.
    Say {
        /// The message.
        #[arg(long)]
        text: Option<String>,
        /// Seconds to wait for the reply at most.
        #[arg(long, default_value_t = 120)]
        wait: u64,
        /// Send nothing; report the newest N rows of the target.
        #[arg(long)]
        look: Option<u32>,
        /// Send nothing; report whether the service lists a skill called "say" for the target.
        #[arg(long)]
        skills: bool,
        /// `source` of the send as a number (default 1 DESKTOP; 2 MOBILE, 3 GLASS).
        #[arg(long)]
        surface: Option<i32>,
        /// `send_source` of the send as a number, with `initiator = USER` (default: both
        /// unset, as the desktop's composer; 1 CHAT, 4 ACTION_BUTTON_DICTATION).
        #[arg(long)]
        send_source: Option<i32>,
    },
    /// Research (`say-command.md`): the desktop's request for playing a voice memo,
    /// `TextToSpeech {text, with_timestamps: true, voice_id: <the bot's>}`, measured.
    MemoTts {
        #[arg(long, default_value = "Hello from a protocol test.")]
        text: String,
        /// Leave `voice_id` unset (the service's default voice).
        #[arg(long)]
        no_voice: bool,
        /// Ask without `with_timestamps`.
        #[arg(long)]
        no_timestamps: bool,
        /// Write the clip to this file (for a measurement on this machine; not kept in the
        /// run directory).
        #[arg(long)]
        save: Option<std::path::PathBuf>,
    },
}

// ---------------------------------------------------------------------------------------------
// The run directory
// ---------------------------------------------------------------------------------------------

fn utc_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

fn private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

fn private_write(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(data))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// One run: its directory, the step's trace file, the counters that bound it.
pub struct Run {
    pub dir: PathBuf,
}

impl Run {
    /// A new run directory `<state>/runs/<UTC timestamp>`.
    fn create(state_dir: &Path) -> Result<Run, String> {
        let dir = state_dir.join("runs").join(utc_stamp());
        private_dir(&dir)?;
        Ok(Run { dir })
    }

    /// The run directory given, or the newest one.
    fn latest(state_dir: &Path, given: Option<&Path>) -> Result<Run, String> {
        let dir = match given {
            Some(dir) => dir.to_owned(),
            None => {
                let mut runs: Vec<PathBuf> = std::fs::read_dir(state_dir.join("runs"))
                    .map_err(|_| "no run directory yet: run `grokctl live preflight` first")?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.is_dir())
                    .collect();
                runs.sort();
                runs.pop()
                    .ok_or("no run directory yet: run `grokctl live preflight` first")?
            }
        };
        if let Ok(why) = std::fs::read_to_string(dir.join("STOP")) {
            return Err(format!(
                "the run in {} is stopped: {why}. Nothing more is sent; report and wait",
                dir.display()
            ));
        }
        if !dir.join("target.json").is_file() {
            return Err(format!(
                "{} is not a prepared run directory (no target.json): run `grokctl live preflight`",
                dir.display()
            ));
        }
        Ok(Run { dir })
    }

    /// Starts the trace of a step: `<step>.log`, appended to if the step is repeated.
    pub fn begin(&self, step: &str) -> Result<(), String> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.dir.join(format!("{step}.log"));
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        net::trace_to(file);
        net::trace_note(&format!("=== step {step} begins, {} UTC", utc_stamp()));
        println!("run directory: {}", self.dir.display());
        println!("trace: {}", path.display());
        Ok(())
    }

    /// A line for the terminal and the trace.
    pub fn say(&self, text: &str) {
        println!("{text}");
        net::trace_note(text);
    }

    /// A line for the trace only.
    pub fn note(&self, text: &str) {
        net::trace_note(text);
    }

    fn json(&self, name: &str) -> Value {
        std::fs::read(self.dir.join(name))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_else(|| json!({}))
    }

    fn put_json(&self, name: &str, value: &Value) -> Result<(), String> {
        private_write(&self.dir.join(name), value.to_string().as_bytes())
    }

    pub fn used(&self, what: &str) -> u64 {
        self.json("limits.json")[what].as_u64().unwrap_or(0)
    }

    /// Counts one more use of `what`, refusing beyond `max`. Counted *before* the action, so a
    /// crash can never make a run exceed its bounds.
    pub fn spend(&self, what: &str, max: u64) -> Result<u64, String> {
        let mut limits = self.json("limits.json");
        let used = limits[what].as_u64().unwrap_or(0);
        if used >= max {
            return Err(format!(
                "this run has used its {max} {what}; start a new run with `grokctl live preflight` if more are approved"
            ));
        }
        limits[what] = json!(used + 1);
        self.put_json("limits.json", &limits)?;
        Ok(used + 1)
    }

    /// Fails if the run was stopped, or stops it if the service has started to refuse us.
    pub fn guard(&self) -> Result<(), String> {
        if let Some(why) = net::alarm() {
            let _ = private_write(&self.dir.join("STOP"), why.as_bytes());
        }
        match std::fs::read_to_string(self.dir.join("STOP")) {
            Ok(why) => Err(format!(
                "this run is stopped: {why}. Nothing more is sent from this run directory; report and wait"
            )),
            Err(_) => Ok(()),
        }
    }
}

/// Reports an error of a call into the trace and returns its redacted description.
fn failed(run: &Run, what: &str, error: &Error) -> String {
    let text = format!("{what}: {}", describe(error));
    run.say(&text);
    text
}

// ---------------------------------------------------------------------------------------------
// The target bot
// ---------------------------------------------------------------------------------------------

/// The one bot a run acts on.
pub struct Target {
    pub agent_id: String,
    /// Sent to the service where the desktop sends it (the call's harness session); never
    /// printed.
    pub name: String,
    /// Position in the bot list, from 1: how the reports name it.
    pub position: usize,
    /// The bot's voice settings, for the call.
    pub voice_id: Option<String>,
    pub voice_language: Option<String>,
}

struct ListedBot {
    agent_id: String,
    name: String,
    position: usize,
    voice_id: Option<String>,
    voice_language: Option<String>,
    /// `temporal`, a bot (not a room), private, owned by the viewer.
    own_private: bool,
}

struct Survey {
    bots: Vec<ListedBot>,
    main: Option<String>,
    /// Last activity per agent id, Unix milliseconds (0: never).
    activity: BTreeMap<String, u64>,
}

async fn survey(session: &Sess<'_>) -> Result<Survey, String> {
    let call = |path: &'static str, body: Vec<u8>| async move {
        let answer = session
            .unary_raw(
                path,
                &mut body.as_slice(),
                &grokclient::connect::CallOpts {
                    timeout: Some(Duration::from_secs(30)),
                    max_response: 16 * 1024 * 1024,
                    ..Default::default()
                },
                &mut CallMeta::default(),
            )
            .await
            .map_err(|e| {
                format!(
                    "{}: {}",
                    path.rsplit('/').next().unwrap_or(path),
                    describe(&e)
                )
            });
        embassy_time::Timer::after(Duration::from_millis(250)).await;
        answer
    };
    let list = call(
        pb::grok_bot_service::LIST_GROK_BOT_AGENTS,
        pb::ListGrokBotAgentsRequest {
            include_team_agents: Some(true),
            ..Default::default()
        }
        .encode_to_vec(),
    )
    .await?;
    let bots = all_bytes(&fields(&list).ok_or("the bot list is not a message")?, 1)
        .into_iter()
        .enumerate()
        .filter_map(|(i, raw)| {
            let f = fields(raw)?;
            Some(ListedBot {
                agent_id: text_of(&f, 12)?.to_owned(),
                name: text_of(&f, 3).unwrap_or("").to_owned(),
                position: i + 1,
                voice_id: text_of(&f, 25).filter(|v| !v.is_empty()).map(String::from),
                voice_language: text_of(&f, 27)
                    .filter(|l| !l.is_empty() && *l != "auto")
                    .map(String::from),
                own_private: text_of(&f, 13) == Some("temporal")
                    && varint_of(&f, 19).unwrap_or(1) == 1
                    && varint_of(&f, 15) == Some(1)
                    && varint_of(&f, 17) == Some(1),
            })
        })
        .collect();
    let settings = call(
        pb::grok_bot_service::GET_GROK_BOT_USER_RUNTIME_SETTINGS,
        Vec::new(),
    )
    .await?;
    let main = fields(&settings)
        .and_then(|f| bytes_of(&f, 1).and_then(fields))
        .and_then(|f| text_of(&f, 9).map(String::from))
        .filter(|id| !id.is_empty());
    let statuses = call(
        pb::grok_bot_service::LIST_GROK_BOT_AGENT_STATUSES,
        Vec::new(),
    )
    .await?;
    let activity = fields(&statuses)
        .unwrap_or_default()
        .iter()
        .filter_map(|(_, v)| match v {
            crate::probe::Val::Len(status) => fields(status),
            _ => None,
        })
        .filter_map(|status| {
            let id = text_of(&status, 1)?.to_owned();
            let client = bytes_of(&status, 3).and_then(fields);
            Some((id, client.and_then(|c| varint_of(&c, 4)).unwrap_or(0)))
        })
        .collect();
    Ok(Survey {
        bots,
        main,
        activity,
    })
}

/// Whether a bot's whole transcript is free of automation and spend rows; also its row count.
async fn plain_transcript(session: &Sess<'_>, agent_id: &str) -> Result<(bool, usize), String> {
    let chats = Chats::new(session);
    let chat = ChatRef::main(agent_id);
    let (mut before, mut rows, mut plain) = (None, 0usize, true);
    for _page in 0..20 {
        let page = chats
            .list_rows(&chat, before, 200, &RowLimits { max_text: 64 })
            .await
            .map_err(|e| format!("reading the transcript: {}", describe(&e)))?;
        rows += page.rows.len();
        plain &= page.rows.iter().all(|row| {
            row.entry_kind != "spend-initiation"
                && !(row.kind == RowKind::Event && row.detail == "automation-changed")
        });
        embassy_time::Timer::after(Duration::from_millis(250)).await;
        match page.next_before_seq {
            Some(next) if plain && !page.rows.is_empty() => before = Some(next),
            _ => return Ok((plain, rows)),
        }
    }
    // Too long to read to its beginning: not taken as a target.
    Ok((false, rows))
}

/// Picks the target by rule, or says why there is none.
async fn select(session: &Sess<'_>, run: &Run) -> Result<Target, String> {
    let survey = survey(session).await?;
    if survey.main.is_none() {
        return Err(
            "the account names no main bot, so \"not the main one\" cannot be checked".into(),
        );
    }
    let mut candidates = Vec::new();
    for bot in &survey.bots {
        let verdict = if Some(&bot.agent_id) == survey.main.as_ref() {
            "excluded: the main bot".to_owned()
        } else if !bot.own_private {
            "excluded: not a private server-run bot owned by the user".to_owned()
        } else {
            let (plain, rows) = plain_transcript(session, &bot.agent_id).await?;
            if plain {
                let at = survey.activity.get(&bot.agent_id).copied().unwrap_or(0);
                candidates.push((at, bot));
                format!("candidate ({rows} rows, none of them automation or spend rows)")
            } else {
                format!("excluded: automation or spend rows in its transcript ({rows} rows read)")
            }
        };
        run.say(&format!("bot #{}: {verdict}", bot.position));
    }
    candidates.sort_by_key(|(at, _)| *at);
    let now = session.time().now_ms_or_zero();
    for (at, bot) in &candidates {
        run.note(&format!(
            "candidate bot #{}: last active {:.1} days ago",
            bot.position,
            now.saturating_sub(*at) as f64 / 86_400_000.0
        ));
    }
    match candidates.as_slice() {
        [] => Err("no bot qualifies as the target (only the main bot is left, or none): nothing is selected; stop and report".into()),
        [(first, _), (second, _), ..] if first == second => Err(
            "the selection is ambiguous (two candidates with the same last activity): nothing is selected; stop and report".into(),
        ),
        [(_, bot), ..] => Ok(Target {
            agent_id: bot.agent_id.clone(),
            name: bot.name.clone(),
            position: bot.position,
            voice_id: bot.voice_id.clone(),
            voice_language: bot.voice_language.clone(),
        }),
    }
}

/// The target this run was prepared for, checked again against the account as it is now.
pub async fn target(session: &Sess<'_>, run: &Run) -> Result<Target, String> {
    let pinned = run.json("target.json");
    let fingerprint = pinned["fingerprint"]
        .as_str()
        .ok_or("the run directory names no target")?;
    let survey = survey(session).await?;
    let bot = survey
        .bots
        .iter()
        .find(|b| sha256_hex(b.agent_id.as_bytes()) == fingerprint)
        .ok_or("the target bot of this run is no longer in the bot list; stop and report")?;
    if Some(&bot.agent_id) == survey.main.as_ref() || survey.main.is_none() {
        return Err("the target of this run is (now) the main bot: refusing".into());
    }
    if !bot.own_private {
        return Err(
            "the target of this run is no longer a private bot owned by the user: refusing".into(),
        );
    }
    run.say(&format!("target: bot #{}", bot.position));
    Ok(Target {
        agent_id: bot.agent_id.clone(),
        name: bot.name.clone(),
        position: bot.position,
        voice_id: bot.voice_id.clone(),
        voice_language: bot.voice_language.clone(),
    })
}

// ---------------------------------------------------------------------------------------------
// Step 0 and step 9
// ---------------------------------------------------------------------------------------------

async fn preflight(
    session: &Sess<'_>,
    run: &Run,
    machine: &MachineRecord,
    assets: &Path,
    target_of: Option<&Path>,
) -> Result<(), String> {
    run.begin("0-preflight")?;
    let me = session
        .get_me()
        .await
        .map_err(|e| failed(run, "GetMe", &e))?;
    let left = session
        .access_expires_at_ms()
        .map(|at| (at as f64 - session.time().now_ms_or_zero() as f64) / 3_600_000.0);
    run.say(&format!(
        "session: accepted (account id {} bytes); access token good for {:.1} h",
        me.auth_id.len(),
        left.unwrap_or(f64::NAN)
    ));
    match &machine.credential {
        Some(c) => run.say(&format!(
            "computer credential: cached, good for {:.1} days",
            (c.expires_at_ms as f64 - session.time().now_ms_or_zero() as f64) / 86_400_000.0
        )),
        None => run.say("computer credential: none cached (the chat step will have one issued)"),
    }
    for name in ["dictation-16k.wav", "question-16k.wav"] {
        let data = std::fs::read(assets.join(name))
            .map_err(|e| format!("cannot read {}: {e}", assets.join(name).display()))?;
        private_write(&run.dir.join(name), &data)?;
        run.say(&format!(
            "test audio {name}: {} bytes, in the run directory",
            data.len()
        ));
    }
    let target = match target_of {
        None => select(session, run).await?,
        Some(earlier) => {
            // The same bot as an earlier run, checked against every rule but recency.
            let pinned: Value = std::fs::read(earlier.join("target.json"))
                .ok()
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .ok_or_else(|| format!("{} has no target.json", earlier.display()))?;
            run.put_json("target.json", &pinned)?;
            let again = target(session, run).await.inspect_err(|_| {
                let _ = std::fs::remove_file(run.dir.join("target.json"));
            })?;
            let (plain, rows) = plain_transcript(session, &again.agent_id).await?;
            if !plain {
                let _ = std::fs::remove_file(run.dir.join("target.json"));
                return Err(format!(
                    "the earlier target has automation or spend rows now ({rows} rows read): refusing"
                ));
            }
            run.say(&format!(
                "follow-up run: the target of {} is kept ({rows} rows, none of them automation or spend rows)",
                earlier.display()
            ));
            again
        }
    };
    run.put_json(
        "target.json",
        &json!({"position": target.position, "fingerprint": sha256_hex(target.agent_id.as_bytes())}),
    )?;
    run.put_json("limits.json", &json!({}))?;
    run.say(&format!(
        "TARGET: bot #{} (position in the bot list). Every step of this run acts on this bot only.",
        target.position
    ));
    run.guard()?;
    run.say("preflight: ok");
    Ok(())
}

async fn cleanup(session: &Sess<'_>, run: &Run, root: Option<&Path>) -> Result<(), String> {
    run.begin("9-cleanup")?;
    let mut clean = true;
    // Skills first: the one thing that must not stay behind.
    match target(session, run).await {
        Ok(target) if run.guard().is_ok() => {
            let left = remove_test_skills(session, run, &target.agent_id).await;
            clean &= left == Some(0);
            run.say(&format!(
                "test skills on bot #{} after cleanup: {}",
                target.position,
                left.map_or("UNKNOWN (the listing failed)".to_owned(), |n| n.to_string())
            ));
        }
        Ok(_) => {
            clean = false;
            run.say("skills: not checked, the run is stopped (see STOP in the run directory)");
        }
        Err(e) => {
            clean = false;
            run.say(&format!("skills: not checked ({e})"));
        }
    }
    if let Some(root) = root {
        let gone = match std::fs::remove_dir_all(root) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        clean &= gone;
        run.say(&format!(
            "scratch root: {}",
            if gone {
                "deleted"
            } else {
                "COULD NOT BE DELETED"
            }
        ));
    }
    run.say(&format!(
        "traces left in the account by this run: {} chat message(s), {} call(s), {} synthesis request(s), {} dictation(s); skills removed as above",
        run.used("messages"),
        run.used("calls"),
        run.used("syntheses"),
        run.used("dictations"),
    ));
    if let Ok(why) = std::fs::read_to_string(run.dir.join("STOP")) {
        run.say(&format!("the run was STOPPED: {why}"));
    }
    run.say(if clean {
        "cleanup: ok"
    } else {
        "cleanup: NOT CLEAN, see above"
    });
    if clean {
        Ok(())
    } else {
        Err("cleanup found something left behind".into())
    }
}

// ---------------------------------------------------------------------------------------------
// Step 4: skills
// ---------------------------------------------------------------------------------------------

/// The typed and the raw view of a bot's skills.
async fn list_skills(
    session: &Sess<'_>,
    run: &Run,
    agent_id: &str,
    label: &str,
) -> Result<pb::ListGrokBotAgentBotSkillsResponse, String> {
    let request = pb::ListGrokBotAgentBotSkillsRequest {
        agent_id: agent_id.into(),
    };
    let started = Instant::now();
    let raw = session
        .unary_raw(
            pb::grok_bot_service::LIST_GROK_BOT_AGENT_BOT_SKILLS,
            &mut request.encode_to_vec().as_slice(),
            &grokclient::connect::CallOpts {
                timeout: Some(Duration::from_secs(30)),
                max_response: 8 * 1024 * 1024,
                ..Default::default()
            },
            &mut CallMeta::default(),
        )
        .await
        .map_err(|e| failed(run, &format!("{label}: listing"), &e))?;
    let typed = pb::ListGrokBotAgentBotSkillsResponse::decode(raw.as_slice())
        .map_err(|_| format!("{label}: the listing does not decode"))?;
    let ours = typed.skills.iter().filter(|s| is_test_skill(s)).count();
    run.say(&format!(
        "{label}: {} skill(s), {ours} of them this test's; {} bytes in {} ms",
        typed.skills.len(),
        raw.len(),
        started.elapsed().as_millis()
    ));
    // Field numbers of our own skill entries only (other skills are the owner's business).
    for entry in all_bytes(&fields(&raw).unwrap_or_default(), 1) {
        let mine = fields(entry).is_some_and(|f| {
            text_of(&f, 5).is_some_and(|c| c.contains(SKILL_MARK))
                || text_of(&f, 1).is_some_and(|n| n.starts_with("m5-"))
        });
        if mine {
            run.note(&format_shape(
                &format!("{label}: fields of the test skill entry:"),
                &shape_of(entry),
            ));
        }
    }
    embassy_time::Timer::after(Duration::from_millis(300)).await;
    Ok(typed)
}

fn is_test_skill(skill: &pb::GrokBotAgentPluginSkill) -> bool {
    skill
        .content
        .as_deref()
        .is_some_and(|c| c.contains(SKILL_MARK))
        || skill.name.to_lowercase().starts_with("microstation-")
        || skill.name.to_lowercase().starts_with("m5 test skill")
        || skill.name.to_lowercase().starts_with("m5-test-skill")
}

/// Removes every skill this tool may have written. Returns how many of them are left
/// (`None`: unknown).
async fn remove_test_skills(session: &Sess<'_>, run: &Run, agent_id: &str) -> Option<usize> {
    let skills = Skills::new(session);
    let listed = list_skills(session, run, agent_id, "cleanup: before")
        .await
        .ok()?;
    for skill in listed.skills.iter().filter(|s| is_test_skill(s)) {
        match skills.remove_skill(agent_id, &skill.name).await {
            Ok(removed) => run.say(&format!(
                "cleanup: removed a test skill (name {} bytes): {removed}",
                skill.name.len()
            )),
            Err(e) => {
                failed(run, "cleanup: RemoveGrokBotAgentSkill", &e);
            }
        }
        embassy_time::Timer::after(Duration::from_millis(300)).await;
    }
    let after = list_skills(session, run, agent_id, "cleanup: after")
        .await
        .ok()?;
    Some(after.skills.iter().filter(|s| is_test_skill(s)).count())
}

/// The firmware's template with its placeholders filled for a test, without the generated
/// command list's marker lines.
fn render_skill(template: &str) -> String {
    let mut body = String::new();
    for line in template.lines() {
        if line.trim_start().starts_with("<!-- commands:") {
            continue;
        }
        let mut line = line.replace("{{board}}", "M5Stack Core2 v1.3").replace(
            "{{label}}",
            "MicroStation 0000 (protocol test, not connected)",
        );
        // Any placeholder this tool does not know.
        while let (Some(a), Some(b)) = (line.find("{{"), line.find("}}")) {
            if b < a {
                break;
            }
            line.replace_range(a..b + 2, "test");
        }
        body.push_str(&line);
        body.push('\n');
    }
    body
}

async fn skills_step(session: &Sess<'_>, run: &Run, skill_file: &Path) -> Result<(), String> {
    run.begin("4-skills")?;
    run.guard()?;
    let template = std::fs::read_to_string(skill_file)
        .map_err(|e| format!("cannot read {}: {e}", skill_file.display()))?;
    let body = render_skill(&template);
    let description = "TEST ENTRY of an automated protocol check, removed right away. How to use the computer labelled \"MicroStation 0000\" (a microcontroller, not Linux).";
    let (v1, v2) = (
        format!("<!-- {SKILL_MARK} v3 -->"),
        format!("<!-- {SKILL_MARK} v4 -->"),
    );
    let target = target(session, run).await?;
    run.say(&format!(
        "skill text: {} bytes of body from {}, name {SKILL_NAME:?}",
        body.len(),
        skill_file.display()
    ));
    let api = Skills::new(session);
    let agent = target.agent_id.as_str();
    // The steps; whatever happens, the removal below runs.
    let outcome: Result<(), String> = async {
        let before = list_skills(session, run, agent, "list before").await?;
        if before.skills.iter().any(is_test_skill) {
            run.say("a test skill from an earlier run is present; it is replaced and removed");
        }
        let ensure = |marker: String, label: &'static str| {
            let (api, body) = (&api, &body);
            async move {
                let started = Instant::now();
                let result = api
                    .ensure_skill(agent, SKILL_NAME, description, body, &marker)
                    .await;
                let text = match &result {
                    Ok(Ensured::Added { name }) => format!("Added (stored name equals ours: {})", name == SKILL_NAME),
                    Ok(Ensured::Updated { name }) => format!("Updated (stored name equals ours: {})", name == SKILL_NAME),
                    Ok(Ensured::Unchanged { .. }) => "Unchanged (nothing written)".to_owned(),
                    Ok(Ensured::Refused { refusal, message }) => {
                        format!("REFUSED: {refusal:?}, message {} bytes: {:?}", message.len(), crate::probe::sanitize(message))
                    }
                    Err(e) => describe(e),
                };
                run.say(&format!("{label}: {text}; {} ms", started.elapsed().as_millis()));
                embassy_time::Timer::after(Duration::from_millis(300)).await;
                result.map_err(|e| describe(&e))
            }
        };
        let first = ensure(v1.clone(), "ensure_skill, first time").await?;
        if matches!(first, Ensured::Refused { .. }) {
            return Err("the bot's skills cannot be managed by RPC from this client (the chat route is the fallback)".into());
        }
        run.guard()?;
        let listed = list_skills(session, run, agent, "list after add").await?;
        let sent = skill_content(SKILL_NAME, description, &body, &v1);
        match listed.skills.iter().find(|s| is_test_skill(s)) {
            Some(stored) => {
                let content = stored.content.as_deref().unwrap_or("");
                run.say(&format!(
                    "stored skill: name as sent {}; description {} bytes (as sent: {}); content {} bytes vs {} sent, byte-identical {}; ends with the marker line {}; source_path {} bytes; source_url set {}; updated_at set {}; environments {}; added/changed author set {}/{}",
                    stored.name == SKILL_NAME,
                    stored.description.len(),
                    stored.description == description,
                    content.len(),
                    sent.len(),
                    content == sent,
                    content.trim_end().ends_with(&v1),
                    stored.source_path.len(),
                    stored.source_url.is_some(),
                    stored.updated_at_ms.is_some(),
                    stored.environments.len(),
                    stored.added.is_some(),
                    stored.changed.is_some(),
                ));
                if content != sent {
                    let common = content.bytes().zip(sent.bytes()).take_while(|(a, b)| a == b).count();
                    run.say(&format!(
                        "content differs from byte {common}; stored starts with the front matter {}; trailing newline stored/sent {}/{}",
                        content.starts_with("---\n"),
                        content.ends_with('\n'),
                        sent.ends_with('\n')
                    ));
                }
            }
            None => run.say("the listing does NOT show the skill that was just added"),
        }
        ensure(v1.clone(), "ensure_skill, again with the same version").await?;
        ensure(v2.clone(), "ensure_skill, next version").await?;
        let listed = list_skills(session, run, agent, "list after update").await?;
        let updated = listed
            .skills
            .iter()
            .filter(|s| is_test_skill(s))
            .filter(|s| s.content.as_deref().is_some_and(|c| c.contains(&v2)))
            .count();
        let ours = listed.skills.iter().filter(|s| is_test_skill(s)).count();
        run.say(&format!("after the update: {ours} test skill(s), {updated} with the new version marker"));
        run.guard()?;

        // The three error probes of the research (T2).
        let probe = skill_content("microstation-none", description, "probe\n", &v1);
        let r = api.update(agent, "microstation-none", &probe, None).await;
        run.say(&format!(
            "probe: update of a missing name -> {}",
            match &r {
                Ok(name) => format!("ACCEPTED (stored name {} bytes): the server upserts", name.len()),
                Err(e) => describe(e),
            }
        ));
        embassy_time::Timer::after(Duration::from_millis(300)).await;
        let r = api.add(agent, SKILL_NAME, &sent).await;
        run.say(&format!(
            "probe: add of an existing name -> {}",
            match &r {
                Ok(name) => format!("ACCEPTED, stored name {} (equals ours: {})", if name == SKILL_NAME { "unchanged" } else { "different" }, name == SKILL_NAME),
                Err(e) => describe(e),
            }
        ));
        embassy_time::Timer::after(Duration::from_millis(300)).await;
        let r = api.remove_skill(agent, "microstation-absent").await;
        run.say(&format!(
            "probe: remove of a missing name -> {}",
            match &r {
                Ok(removed) => format!("ok, removed = {removed}"),
                Err(e) => describe(e),
            }
        ));
        embassy_time::Timer::after(Duration::from_millis(300)).await;
        run.guard()?;
        // What the service does with a name that is not in key form (T3).
        let r = api.add(agent, "M5 Test Skill 0000", &skill_content("M5 Test Skill 0000", description, "probe\n", &v1)).await;
        run.say(&format!(
            "probe: add with a mixed-case name with spaces -> {}",
            match &r {
                Ok(name) => format!(
                    "stored name {} bytes; as sent {}; lower-case {}; has spaces {}; equals the key form {}",
                    name.len(),
                    name == "M5 Test Skill 0000",
                    *name == name.to_lowercase(),
                    name.contains(' '),
                    name == "m5-test-skill-0000"
                ),
                Err(e) => describe(e),
            }
        ));
        embassy_time::Timer::after(Duration::from_millis(300)).await;
        list_skills(session, run, agent, "list after the probes").await?;
        Ok(())
    }
    .await;
    if let Err(e) = &outcome {
        run.say(&format!("the skills step did not complete: {e}"));
    }
    // The "finally": leave the bot without anything of ours.
    let left = remove_test_skills(session, run, agent).await;
    run.say(&format!(
        "bot #{} is left with {} test skill(s)",
        target.position,
        left.map_or("an UNKNOWN number of".to_owned(), |n| n.to_string())
    ));
    run.guard()?;
    match (outcome, left) {
        (Ok(()), Some(0)) => {
            run.say("skills: ok");
            Ok(())
        }
        (Err(e), Some(0)) => Err(format!("{e} (the bot is clean)")),
        (_, _) => Err("a test skill may still be on the bot: run `grokctl live cleanup`".into()),
    }
}

// ---------------------------------------------------------------------------------------------
// Steps 1 + 5: one message, the computer channel
// ---------------------------------------------------------------------------------------------

/// The broker's events, as counters and trace lines (never the command or path texts).
#[derive(Default)]
struct Events {
    online: Cell<bool>,
    started: Cell<u32>,
    finished: Cell<u32>,
    failed: Cell<u32>,
    kinds: RefCell<Vec<String>>,
    reconnects: Cell<u32>,
    stopped: Cell<bool>,
}

impl BrokerEvents for Events {
    fn event(&self, event: BrokerEvent) {
        match event {
            BrokerEvent::Connecting => net::trace_note("broker: connecting"),
            BrokerEvent::Connected => {
                self.online.set(true);
                net::trace_note("broker: connected (the computer shows online)");
            }
            BrokerEvent::Reconnecting { delay_ms, reason } => {
                self.reconnects.set(self.reconnects.get() + 1);
                net::trace_note(&format!("broker: reconnecting in {delay_ms} ms ({reason})"));
            }
            BrokerEvent::RequestStarted {
                id,
                kind,
                description,
            } => {
                self.started.set(self.started.get() + 1);
                self.kinds.borrow_mut().push(format!("{kind:?}"));
                net::trace_note(&format!(
                    "broker: request #{id} started, kind {kind:?}, description {} bytes",
                    description.len()
                ));
            }
            BrokerEvent::RequestFinished { id, ok } => {
                self.finished.set(self.finished.get() + 1);
                if !ok {
                    self.failed.set(self.failed.get() + 1);
                }
                net::trace_note(&format!("broker: request #{id} finished, ok {ok}"));
            }
            BrokerEvent::UploadProgress {
                path,
                received,
                total,
            } => net::trace_note(&format!(
                "broker: upload {received}/{total} bytes (path {} bytes)",
                path.len()
            )),
            BrokerEvent::DownloadProgress { id, sent, total } => net::trace_note(&format!(
                "broker: download of request #{id}: {sent}/{total:?} bytes"
            )),
            BrokerEvent::PermissionChanged(p) => {
                net::trace_note(&format!("broker: permission is now {}", p.as_str()))
            }
            BrokerEvent::Stopped => {
                self.stopped.set(true);
                net::trace_note("broker: stopped");
            }
        }
    }
}

/// What the chat step serves the computer with. It has to exist before the session does (the
/// broker borrows both for the same time), so `main` builds it first.
pub struct Rig {
    station: HostStation,
    events: Events,
    prompt: NoPrompt,
}

impl Rig {
    /// The rig of a `live chat` command; `None` for every other command. Checks the scratch
    /// root (empty or new, nowhere inside a source tree) before anything is created.
    pub fn for_step(step: &Live) -> Result<Option<Rig>, String> {
        let Live::Chat { root, .. } = step else {
            return Ok(None);
        };
        if root.exists() && std::fs::read_dir(root).is_ok_and(|mut d| d.next().is_some()) {
            return Err(format!(
                "{} is not empty: give an empty or new directory",
                root.display()
            ));
        }
        let absolute = std::path::absolute(root).map_err(|e| format!("{}: {e}", root.display()))?;
        let mut up = Some(absolute.as_path());
        while let Some(dir) = up {
            if dir.join(".git").exists() || dir.join("Cargo.toml").exists() {
                return Err(format!(
                    "{} is inside a source tree ({}): give a scratch directory elsewhere",
                    root.display(),
                    dir.display()
                ));
            }
            up = dir.parent();
        }
        Ok(Some(Rig {
            station: HostStation::new(root)?.guarded(),
            events: Events::default(),
            prompt: NoPrompt,
        }))
    }
}

async fn chat_step<'a>(
    session: &'a Sess<'a>,
    state: &'a StateDir,
    rig: &'a Rig,
    run: &Run,
    label: Option<String>,
    text: Option<String>,
    wait: u64,
) -> Result<(), String> {
    run.begin("1-chat")?;
    run.guard()?;
    if run.used("messages") >= MAX_MESSAGES {
        return Err(format!("this run has sent its {MAX_MESSAGES} messages"));
    }
    let target = target(session, run).await?;
    let text = text.unwrap_or_else(|| DEFAULT_MESSAGE.to_owned());
    let (station, events, prompt) = (&rig.station, &rig.events, &rig.prompt);
    let label = label.unwrap_or_else(host_label);
    let config = BrokerConfig {
        label,
        local_root: station.root().display().to_string(),
        permission: Permission::Always,
        // Everything else as the device will have it (one-request polls, 16 kB chunks).
        ..BrokerConfig::default()
    };
    run.say(&format!(
        "computer: label {} bytes, permission always, root {}, guarded (only echo, uname, pwd, ls, date run); poll limit {}, download chunk {} bytes",
        config.label.len(),
        station.root().display(),
        config.poll_limit,
        config.download_chunk
    ));
    let broker = Broker::new(session, state, station, prompt, events, config);
    let begun = Instant::now();
    let secs = |since: Instant| since.elapsed().as_millis() as f64 / 1000.0;
    let machine_arch = std::process::Command::new("uname")
        .arg("-m")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|a| !a.is_empty());

    let script = async {
        // 1. Online.
        while !events.online.get() {
            if begun.elapsed() > Duration::from_secs(60) {
                return Err("the computer did not come online within 60 s".to_owned());
            }
            run.guard()?;
            embassy_time::Timer::after(Duration::from_millis(100)).await;
        }
        run.say(&format!("computer online after {:.1} s", secs(begun)));
        // 2. The chat as it is, and a watch on it.
        let chats = Chats::new(session);
        let chat = ChatRef::main(&target.agent_id);
        let limits = RowLimits { max_text: 4096 };
        let page = chats
            .list_rows(&chat, None, 5, &limits)
            .await
            .map_err(|e| failed(run, "reading the chat", &e))?;
        let last_seq = page.rows.last().map_or(0, |r| r.seq);
        let mut watch = chats.watch(
            chat.clone(),
            Some(&page),
            WatchConfig {
                rows: limits,
                ..WatchConfig::default()
            },
        );
        // The watch is driven by one future that is never dropped before the step ends: a
        // call of `next` that is abandoned while it dials cannot be resumed, and production
        // takes up to 16 s to answer a watch at all.
        let inbox: RefCell<Vec<ChatUpdate>> = RefCell::new(Vec::new());
        let pump = async {
            loop {
                if let Err(e) = watch.next(|u| inbox.borrow_mut().push(u)).await {
                    break e;
                }
            }
        };
        let rest = async {
            let mut updates: Vec<ChatUpdate> = Vec::new();
            let opened = Instant::now();
            let mut connected = false;
            while !connected && opened.elapsed() < Duration::from_secs(60) {
                run.guard()?;
                embassy_time::Timer::after(Duration::from_millis(100)).await;
                connected = inbox
                    .borrow()
                    .iter()
                    .any(|u| matches!(u, ChatUpdate::Connected));
            }
            if !connected {
                return Err(
                    "the transcript watch did not connect within 60 s; nothing was sent".to_owned(),
                );
            }
            run.say(&format!("transcript watch open ({:.1} s)", secs(opened)));
            // What the stream said before the message (the snapshot) is not about it.
            inbox.borrow_mut().clear();
            // 3. The one message.
            let nth = run.spend("messages", MAX_MESSAGES)?;
            let sent_at = Instant::now();
            let outcome = chats
                .send(&chat, &text)
                .await
                .map_err(|e| failed(run, "SendGrokBotUserMessage", &e))?;
            let message_id = match outcome {
                SendOutcome::Accepted {
                    message_id,
                    duplicate,
                } => {
                    run.say(&format!(
                    "message {nth} of at most {MAX_MESSAGES} sent ({} bytes): accepted in {} ms, duplicate {duplicate}",
                    text.len(),
                    sent_at.elapsed().as_millis()
                ));
                    message_id
                }
                SendOutcome::Refused { message, .. } => {
                    return Err(format!(
                        "the bot refused the message: {:?}",
                        crate::probe::sanitize(&message)
                    ));
                }
            };
            // 4. What comes back.
            let (mut echo, mut previews, mut preview_bytes, mut first_preview) =
                (None, 0u32, 0usize, None);
            let (mut final_reply, mut reply_has_marker, mut reply_has_arch) = (None, false, false);
            let (mut bot_rows, mut tool_rows, mut other_rows) = (0u32, 0u32, 0u32);
            let (mut live_states, mut quiet_since) = (Vec::<String>::new(), Instant::now());
            let deadline = Duration::from_secs(wait);
            loop {
                run.guard()?;
                embassy_time::Timer::after(Duration::from_millis(100)).await;
                updates.append(&mut inbox.borrow_mut());
                for update in updates.drain(..) {
                    quiet_since = Instant::now();
                    let at = secs(sent_at);
                    match update {
                        ChatUpdate::Row(row) => {
                            let mine = row.kind == RowKind::User && row.client_nonce == message_id;
                            if mine && echo.is_none() {
                                echo = Some(at);
                            }
                            match row.kind {
                                RowKind::Bot if !row.streaming && row.seq > last_seq => {
                                    bot_rows += 1;
                                    final_reply.get_or_insert(at);
                                    reply_has_marker |= row.text.contains(TEST_MARKER);
                                    reply_has_arch |= machine_arch
                                        .as_deref()
                                        .is_some_and(|a| row.text.contains(a));
                                }
                                RowKind::Tool => tool_rows += 1,
                                RowKind::User | RowKind::Bot => {}
                                _ => other_rows += 1,
                            }
                            run.note(&format!(
                            "+{at:7.2}s row seq {} kind {:?} entry_kind {} detail {} status {} streaming {} text {} bytes truncated {} body {:?}{}",
                            row.seq,
                            row.kind,
                            show(Some(&row.entry_kind)),
                            show(Some(&row.detail)),
                            show(Some(&row.status)),
                            row.streaming,
                            row.text.len(),
                            row.truncated,
                            row.body,
                            if mine { " (the echo of our message)" } else { "" }
                        ));
                        }
                        ChatUpdate::Preview {
                            text,
                            withdrawn,
                            truncated,
                            ..
                        } => {
                            previews += 1;
                            preview_bytes = preview_bytes.max(text.len());
                            first_preview.get_or_insert(at);
                            run.note(&format!(
                            "+{at:7.2}s reply_preview text {} bytes withdrawn {withdrawn} truncated {truncated}",
                            text.len()
                        ));
                        }
                        ChatUpdate::Agent(agent) if agent.agent_id == target.agent_id => {
                            if let Some(live) = &agent.live {
                                let state = format!(
                                    "running {} composing {} activity {} tool {}",
                                    live.is_running,
                                    live.is_composing,
                                    show(Some(&live.activity_kind)),
                                    show(Some(&live.activity_tool))
                                );
                                run.note(&format!("+{at:7.2}s agent_state live: {state}"));
                                if live_states.last() != Some(&state) {
                                    live_states.push(state);
                                }
                            }
                            if let Some(client) = &agent.client {
                                run.note(&format!(
                                    "+{at:7.2}s agent_state client: unread {} preview {} bytes",
                                    client.unread_count,
                                    client.last_message_preview.len()
                                ));
                            }
                        }
                        ChatUpdate::Agent(_) => {}
                        ChatUpdate::BotState { running, composing } => run.note(&format!(
                            "+{at:7.2}s bot state: running {running} composing {composing}"
                        )),
                        ChatUpdate::TurnFailed { code, summary } => run.say(&format!(
                            "+{at:7.2}s the bot's turn FAILED: code {code}, summary {} bytes",
                            summary.len()
                        )),
                        ChatUpdate::Reconnecting { delay_ms } => run.note(&format!(
                            "+{at:7.2}s transcript watch lost; redial in {delay_ms} ms"
                        )),
                        other => run.note(&format!(
                            "+{at:7.2}s {}",
                            match other {
                                ChatUpdate::Connected => "transcript watch connected",
                                ChatUpdate::RowDeleted { .. } => "row deleted",
                                ChatUpdate::Cleared { .. } => "conversation cleared",
                                ChatUpdate::Resync => "resync asked",
                                _ => "update",
                            }
                        )),
                    }
                }
                let serving = events.started.get() > events.finished.get();
                let settled = final_reply.is_some()
                    && !serving
                    && quiet_since.elapsed() > Duration::from_secs(8);
                if settled || sent_at.elapsed() > deadline {
                    break;
                }
            }
            // 5. Mark read.
            let marked = chats.mark_read(&target.agent_id).await;
            run.say(&format!(
                "mark read: {}",
                match &marked {
                    Ok(()) => "ok".to_owned(),
                    Err(e) => describe(e),
                }
            ));
            run.say(&format!(
            "echo of our message after {echo:?} s; reply_preview frames {previews} (first after {first_preview:?} s, longest {preview_bytes} bytes); final reply after {final_reply:?} s; new bot rows {bot_rows}, tool rows {tool_rows}, other rows {other_rows}"
        ));
            run.say(&format!(
            "the reply carries the test marker: {reply_has_marker}; carries this machine's `uname -m`: {reply_has_arch}"
        ));
            run.say(&format!("live states seen: {live_states:?}"));
            run.say(&format!(
            "computer requests: {} started, {} finished, {} not ok; kinds {:?}; watch reconnects {}",
            events.started.get(),
            events.finished.get(),
            events.failed.get(),
            events.kinds.borrow(),
            events.reconnects.get()
        ));
            if events.started.get() == 0 {
                run.say("the bot did not use the computer. One follow-up is allowed: run this step again with --text (it counts towards the three messages).");
            }
            Ok(final_reply.is_some())
        };
        match embassy_futures::select::select(pump, rest).await {
            embassy_futures::select::Either::First(gone) => {
                Err(format!("the transcript watch ended: {}", describe(&gone)))
            }
            embassy_futures::select::Either::Second(done) => done,
        }
    };

    let serve = broker.run();
    tokio::pin!(serve);
    let mut served_out = false;
    let result = tokio::select! {
        ended = &mut serve => {
            served_out = true;
            Err(format!("the computer channel stopped by itself: {}", match ended {
                Ok(()) => "ended".to_owned(),
                Err(e) => describe(&e),
            }))
        }
        gone = session.maintain() => Err(format!("the session ended: {}", describe(&gone))),
        done = script => done,
    };
    // Go offline the normal way (withdraw, last acknowledgements, last answers).
    if !served_out {
        broker.shutdown();
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(12), &mut serve).await;
        run.say(&format!(
            "computer offline: {}",
            match stopped {
                Ok(Ok(())) => "clean shutdown".to_owned(),
                Ok(Err(e)) => describe(&e),
                Err(_) => "the shutdown did not finish within 12 s".to_owned(),
            }
        ));
    }
    let left: Vec<String> = std::fs::read_dir(station.root())
        .map(|d| {
            d.filter_map(Result::ok)
                .map(|e| format!("{} bytes", e.metadata().map_or(0, |m| m.len())))
                .collect()
        })
        .unwrap_or_default();
    run.say(&format!(
        "files in the scratch root afterwards: {} ({left:?})",
        left.len()
    ));
    run.guard()?;
    match result {
        Ok(true) => {
            run.say("chat: ok");
            Ok(())
        }
        Ok(false) => Err("no final reply arrived within the wait".into()),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub async fn run<'a>(
    live: Live,
    session: &'a Sess<'a>,
    state: &'a StateDir,
    rig: Option<&'a Rig>,
    state_dir: &Path,
    machine: &MachineRecord,
    run_dir: Option<&Path>,
    ca: Option<&[u8]>,
) -> Result<(), String> {
    let run = match &live {
        Live::Preflight { .. } => Run::create(state_dir)?,
        _ => Run::latest(state_dir, run_dir)?,
    };
    let result = step(live, session, state, rig, &run, machine, ca).await;
    // However the step ended: if the service has started to refuse us, the run is closed.
    if let Err(why) = run.guard() {
        net::trace_note(&why);
        if result.is_ok() {
            return Err(why);
        }
    }
    if let Err(e) = &result {
        net::trace_note(&format!("the step failed: {e}"));
    }
    result
}

async fn step<'a>(
    live: Live,
    session: &'a Sess<'a>,
    state: &'a StateDir,
    rig: Option<&'a Rig>,
    run: &Run,
    machine: &MachineRecord,
    ca: Option<&[u8]>,
) -> Result<(), String> {
    match live {
        Live::Preflight { assets, target_of } => {
            preflight(session, run, machine, &assets, target_of.as_deref()).await
        }
        Live::Chat {
            label, text, wait, ..
        } => {
            let rig = rig.ok_or("the chat step was not prepared")?;
            chat_step(session, state, rig, run, label, text, wait).await
        }
        Live::Skills { skill_file } => skills_step(session, run, &skill_file).await,
        Live::Cleanup { root } => cleanup(session, run, root.as_deref()).await,
        Live::Stt { expect } => crate::live_voice::stt(session, run, &expect).await,
        Live::Mint {
            offer_extensions,
            probe_out_rate,
        } => {
            crate::live_voice::mint(
                session,
                run,
                ca,
                offer_extensions.as_deref(),
                probe_out_rate,
            )
            .await
        }
        Live::Call {
            tap_after_ms,
            burst_ms,
            linger_ms,
            read_kbps,
            rcvbuf,
            in_rate,
        } => {
            crate::live_voice::call(
                session,
                run,
                ca,
                tap_after_ms,
                burst_ms,
                linger_ms,
                read_kbps,
                rcvbuf,
                in_rate,
            )
            .await
        }
        Live::Tts { text } => crate::live_voice::tts(session, run, &text).await,
        Live::Say {
            text,
            wait,
            look,
            skills,
            surface,
            send_source,
        } => {
            crate::live_say::say(
                session,
                run,
                text,
                wait,
                look,
                skills,
                (surface, send_source),
            )
            .await
        }
        Live::MemoTts {
            text,
            no_voice,
            no_timestamps,
            save,
        } => {
            crate::live_say::memo_tts(
                session,
                run,
                &text,
                !no_voice,
                !no_timestamps,
                save.as_deref(),
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_sort_and_look_like_dates() {
        let stamp = utc_stamp();
        assert_eq!(stamp.len(), 15);
        assert!(stamp.starts_with("20") && stamp.as_bytes()[8] == b'-');
    }

    #[test]
    fn the_skill_template_is_rendered_without_placeholders() {
        let body = render_skill("# Station ({{board}})\n<!-- commands:begin -->\nls\n<!-- commands:end -->\nLabel \"{{label}}\" and {{other}}.\n");
        assert!(!body.contains("{{") && !body.contains("commands:"));
        assert!(
            body.contains("M5Stack Core2 v1.3")
                && body.contains("\nls\n")
                && body.contains("and test.")
        );
    }
}
