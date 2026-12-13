//! The control API: HTTP+JSON on its own (localhost) port. Every route is a thin wrapper
//! around a method of [`crate::Api`], so in-process tests and shell scripts drive the emulator
//! the same way. See the README for the reference.

use std::time::Duration;

use bytes::Bytes;
use http::{Method, Response};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::LoginSelector;
use crate::chats::ReplyScript;
use crate::computer::{EnqueueSpec, WatchEnd};
use crate::http::{bytes_response, json_response, Body, Ctx};
use crate::speech::SttScript;
use crate::state::{FaultRule, NetFaultsConfig};
use crate::voice::{CallCommand, TaskScript, VoiceScript};
use crate::Api;

type Reply = Result<Response<Body>, (u16, String)>;

fn ok(value: Value) -> Reply {
    Ok(json_response(200, &value))
}

fn bad(message: impl Into<String>) -> (u16, String) {
    (400, message.into())
}

fn missing(message: impl Into<String>) -> (u16, String) {
    (404, message.into())
}

fn parse<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, (u16, String)> {
    let text = if body.iter().all(u8::is_ascii_whitespace) { b"{}".as_slice() } else { body.as_ref() };
    serde_json::from_slice(text).map_err(|e| bad(format!("bad JSON body: {e}")))
}

fn to_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DropWatch {
    machine: Option<String>,
    how: Option<WatchEnd>,
}

#[derive(Deserialize)]
struct Permission {
    mode: String,
}

#[derive(Deserialize)]
struct ScriptReply {
    agent_id: String,
    #[serde(default)]
    replies: Vec<ReplyScript>,
    #[serde(flatten)]
    one: Option<ReplyScript>,
}

#[derive(Deserialize)]
struct Say {
    agent_id: String,
    #[serde(default)]
    session_id: String,
    #[serde(flatten)]
    script: ReplyScript,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Scripts<T> {
    results: Vec<T>,
    turns: Vec<T>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Refusals {
    mint: Vec<String>,
    dial: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DropTranscripts {
    graceful: bool,
}

/// Entry point of the control listener.
pub async fn handle(ctx: &Ctx, body: Bytes) -> Response<Body> {
    let api = Api { inner: ctx.inner.clone() };
    match route(ctx, &api, &body).await {
        Ok(resp) => resp,
        Err((status, message)) => json_response(status, &json!({"error": message})),
    }
}

async fn route(ctx: &Ctx, api: &Api, body: &Bytes) -> Reply {
    let path = ctx.path.trim_start_matches("/control").trim_matches('/');
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let get = ctx.method == Method::GET;
    let post = ctx.method == Method::POST;
    let delete = ctx.method == Method::DELETE;
    let wait = Duration::from_millis(ctx.query_param("wait_ms").and_then(|v| v.parse().ok()).unwrap_or(0));

    match seg.as_slice() {
        [] | ["info"] if get => ok(api.info()),
        ["ca.pem"] if get => match std::fs::read(api.urls().ca_pem) {
            Ok(pem) => Ok(bytes_response("application/x-pem-file", pem)),
            Err(_) => Err(missing("TLS is off: there is no CA")),
        },
        ["ca.der"] if get => match std::fs::read(api.urls().ca_der) {
            Ok(der) => Ok(bytes_response("application/pkix-cert", der)),
            Err(_) => Err(missing("TLS is off: there is no CA")),
        },
        ["config"] if get => ok(to_json(&api.config())),
        ["config"] if ctx.method == Method::PATCH || post => ok(to_json(&api.update_config(parse(body)?).map_err(bad)?)),

        // --- auth ---
        ["logins"] if get => {
            if !wait.is_zero() {
                api.wait_pending_login(wait).await;
            }
            ok(to_json(&api.logins()))
        }
        ["logins", "approve"] if post => {
            let selector: LoginSelector = parse(body)?;
            let hit = api.decide_login(&selector, true);
            if hit.is_empty() && !selector.all {
                return Err(missing("no pending login matches"));
            }
            ok(json!({"approved": hit}))
        }
        ["logins", "deny"] if post => {
            let hit = api.decide_login(&parse(body)?, false);
            if hit.is_empty() {
                return Err(missing("no pending login matches"));
            }
            ok(json!({"denied": hit}))
        }
        ["sessions"] if get => ok(to_json(&api.sessions())),
        ["sessions", "revoke"] if post => ok(json!({"revoked": api.revoke_sessions()})),
        ["sessions", "expire-access"] if post => ok(json!({"sessions": api.expire_access_tokens()})),

        // --- computers ---
        ["computers"] if get => {
            if !wait.is_zero() {
                let _ = api.wait_online("first", wait).await;
            }
            ok(api.computers())
        }
        ["computers", machine] if get => {
            if !wait.is_zero() {
                api.wait_online(machine, wait).await.map_err(|e| (408, e))?;
            }
            ok(api.computer(machine).map_err(missing)?)
        }
        ["computers", machine, "requests"] if post => {
            let spec: EnqueueSpec = parse(body)?;
            let request_id = api.enqueue(machine, spec).map_err(bad)?;
            ok(json!({"request_id": request_id}))
        }
        ["computers", machine, "permission"] if post => {
            let p: Permission = parse(body)?;
            api.set_permission(machine, &p.mode).map_err(bad)?;
            ok(json!({"permission": p.mode}))
        }
        ["computers", machine, "revoke-credential"] if post => ok(json!({"revoked": api.revoke_credentials(machine).map_err(missing)?})),
        ["computers", machine, "remove"] if post => {
            api.remove_computer(machine).map_err(missing)?;
            ok(json!({"removed": true}))
        }
        ["watch", "drop"] if post => {
            let d: DropWatch = parse(body)?;
            ok(json!({"streams": api.drop_watch(d.machine.as_deref(), d.how.unwrap_or(WatchEnd::Unavailable))}))
        }
        ["requests"] if get => {
            let list: Vec<Value> = api
                .requests()
                .iter()
                .map(|r| json!({"request_id": r.request_id, "machine_id": r.machine_id, "kind": r.kind, "state": r.state, "outcome": r.outcome, "error": r.error}))
                .collect();
            ok(Value::Array(list))
        }
        ["requests", id] if get => {
            let record = if wait.is_zero() { api.request(id) } else { api.wait_request(id, wait).await.or_else(|| api.request(id)) };
            let record = record.ok_or_else(|| missing(format!("no request {id:?}")))?;
            let mut value = to_json(&record);
            if ctx.query_param("events").as_deref() == Some("0") {
                value.as_object_mut().map(|o| o.remove("events"));
            }
            ok(value)
        }
        ["requests", id, "file"] if get => {
            let record = api.request(id).ok_or_else(|| missing(format!("no request {id:?}")))?;
            Ok(bytes_response("application/octet-stream", record.file))
        }

        // --- faults and inspection ---
        ["faults"] if get => ok(json!({"rules": api.faults(), "net": api.inner.net.get()})),
        ["faults"] if post => {
            let rule: FaultRule = parse(body)?;
            ok(json!({"id": api.add_fault(rule)}))
        }
        ["faults"] if delete => {
            api.clear_faults();
            ok(json!({"cleared": true}))
        }
        ["faults", "net"] if post => {
            let net: NetFaultsConfig = parse(body)?;
            api.set_net_faults(net);
            ok(to_json(&net))
        }
        ["violations"] if get => ok(to_json(&api.violations())),
        ["violations"] if delete => {
            api.clear_violations();
            ok(json!({"cleared": true}))
        }
        ["log"] if get => {
            let since = ctx.query_param("since").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            let needle = ctx.query_param("path").unwrap_or_default();
            let limit = ctx.query_param("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(usize::MAX);
            let headers = ctx.query_param("headers").as_deref() != Some("0");
            let mut entries: Vec<Value> = api
                .log()
                .iter()
                // The control API's own requests are not interesting.
                .filter(|e| e.id > since && e.listener != "control" && e.path.contains(&needle))
                .map(|e| {
                    let mut v = to_json(e);
                    if !headers {
                        v.as_object_mut().map(|o| o.remove("headers"));
                    }
                    v
                })
                .collect();
            if entries.len() > limit {
                entries.drain(..entries.len() - limit);
            }
            ok(Value::Array(entries))
        }
        ["log"] if delete => {
            api.clear_log();
            ok(json!({"cleared": true}))
        }
        ["tls-failures"] if get => ok(to_json(&api.tls_failures())),

        // --- chats ---
        ["chats", "agents"] if get => ok(api.agents()),
        ["skills"] if get => ok(api.skills_json(ctx.query_param("agent_id").as_deref())),
        ["skills", "mode"] if post => {
            let v: Value = parse(body)?;
            let agent = v["agent_id"].as_str().ok_or_else(|| bad("agent_id is required"))?;
            let mode = serde_json::from_value(v["mode"].clone()).map_err(|e| bad(e.to_string()))?;
            api.set_skills_mode(agent, mode);
            ok(json!({"agent_id": agent, "mode": v["mode"]}))
        }
        ["skills", "switches"] if post => ok(to_json(&api.set_skills_switches(parse(body)?).map_err(bad)?)),
        ["chats", "script"] if post => {
            let s: ScriptReply = parse(body)?;
            let mut n = 0;
            let singles = if s.replies.is_empty() { s.one.into_iter().collect() } else { s.replies };
            for reply in singles {
                api.script_reply(&s.agent_id, reply);
                n += 1;
            }
            ok(json!({"scripted": n}))
        }
        ["chats", "say"] if post => {
            let s: Say = parse(body)?;
            api.say(&s.agent_id, &s.session_id, s.script).map_err(missing)?;
            ok(json!({"started": true}))
        }
        ["chats", "transcript"] if get => {
            let agent = ctx.query_param("agent_id").ok_or_else(|| bad("agent_id is required"))?;
            ok(api.transcript(&agent, &ctx.query_param("session_id").unwrap_or_default()))
        }
        ["chats", "sent"] if get => {
            if !wait.is_zero() {
                api.inner.wait_for(wait, |st| (!st.chats.sent.is_empty()).then_some(())).await;
            }
            ok(Value::Array(api.sent_messages()))
        }
        ["chats", "seed"] if post => {
            let n = api.seed_chats(parse(body)?).map_err(bad)?;
            ok(json!({"seeded": n}))
        }
        ["chats", "live"] if post => {
            api.set_live_state(parse(body)?).map_err(missing)?;
            ok(json!({"set": true}))
        }
        ["chats", "presence"] if get => ok(Value::Array(api.inner.st().chats.presence.clone())),
        ["chats", "resolutions"] if get => ok(Value::Array(api.inner.st().chats.resolutions.clone())),
        ["chats", "watch", "drop"] if post => {
            let d: DropTranscripts = parse(body)?;
            api.drop_transcript_watch(d.graceful);
            ok(json!({"dropped": true}))
        }

        // --- speech ---
        ["stt", "script"] if post => {
            let s: Scripts<SttScript> = parse(body)?;
            let n = s.results.len();
            for script in s.results {
                api.script_stt(script);
            }
            ok(json!({"scripted": n}))
        }
        ["audio"] if get => {
            if !wait.is_zero() {
                api.inner.wait_for(wait, |st| (!st.speech.recordings.is_empty()).then_some(())).await;
            }
            ok(to_json(&api.recordings()))
        }
        ["audio", file] if get => {
            let (id, ext) = file.rsplit_once('.').unwrap_or((file, "wav"));
            let recording = match id {
                "last" => api.recordings().pop(),
                id => id.parse().ok().and_then(|id| api.recording(id)),
            }
            .ok_or_else(|| missing(format!("no recording {id:?}")))?;
            match ext {
                "wav" if !recording.pcm.is_empty() => Ok(bytes_response("audio/wav", recording.wav())),
                "pcm" => Ok(bytes_response("application/octet-stream", recording.pcm)),
                "raw" => Ok(bytes_response(if recording.mime_type.is_empty() { "application/octet-stream" } else { &recording.mime_type }, recording.raw)),
                "wav" => Err(missing("this recording is not PCM; fetch it as .raw")),
                other => Err(bad(format!("unknown format {other:?}; use .wav, .pcm or .raw"))),
            }
        }
        ["tts", "requests"] if get => ok(Value::Array(api.inner.st().speech.tts_requests.clone())),
        ["tts", "clip"] if post => {
            // {"audio_b64": "...", "mime_type": "audio/mpeg"}: the clip of the next TextToSpeech answer.
            let v: Value = parse(body)?;
            let audio = v["audio_b64"].as_str().and_then(grokpb::b64::decode).ok_or_else(|| bad("audio_b64 (base64 of the clip) is required".to_owned()))?;
            let mime = v["mime_type"].as_str().unwrap_or("audio/mpeg");
            let bytes = audio.len();
            api.script_tts_clip(audio, mime);
            ok(json!({"scripted": 1, "bytes": bytes}))
        }

        // --- voice ---
        ["voice", "script"] if post => {
            let s: Scripts<VoiceScript> = parse(body)?;
            let n = s.turns.len();
            for script in s.turns {
                api.script_voice(script);
            }
            ok(json!({"scripted": n}))
        }
        ["voice", "refuse"] if post => {
            let r: Refusals = parse(body)?;
            let mut st = api.inner.st();
            st.voice.mint_refusals.extend(r.mint);
            st.voice.dial_refusals.extend(r.dial);
            ok(json!({"mint": st.voice.mint_refusals.len(), "dial": st.voice.dial_refusals.len()}))
        }
        ["voice", "task"] if post => {
            let script: TaskScript = parse(body)?;
            api.script_task(script);
            ok(json!({"scripted": api.inner.st().voice.tasks.len()}))
        }
        ["voice", "async-updates"] if get => ok(Value::Array(api.inner.st().voice.async_updates.clone())),
        ["voice", "calls"] if get => ok(to_json(&api.calls())),
        ["voice", "mints"] if get => ok(Value::Array(api.inner.st().voice.mints.clone())),
        ["voice", "tool-calls"] if get => ok(Value::Array(api.inner.st().voice.tool_calls.clone())),
        ["voice", "records"] if get => ok(Value::Array(api.voice_records())),
        ["voice", "calls", call, "command"] if post => {
            let id = match *call {
                "last" => None,
                n => Some(n.parse::<u64>().map_err(|_| bad("call must be a number or \"last\""))?),
            };
            let cmd: CallCommand = parse(body)?;
            ok(json!({"call": api.call_command(id, cmd).map_err(missing)?}))
        }

        _ => Err((404, format!("no control route {} /{}", ctx.method, path))),
    }
}
