//! `fakegrok ctl ...`: a command-line client of the control API, for shell-script tests.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Subcommand};
use serde_json::{json, Value};

use crate::sim::Transport;

#[derive(Args, Debug)]
pub struct CtlArgs {
    /// Base URL of the control API.
    #[arg(long, env = "FAKEGROK_CONTROL", default_value = "http://127.0.0.1:8090", global = true)]
    pub control: String,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Debug)]
pub struct MachineArg {
    /// Machine id; default: the one registered computer.
    #[arg(long, short, default_value = "first")]
    pub machine: String,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// URLs and configuration of the running emulator.
    Info,
    /// Raw GET of a control path, e.g. `get /control/computers`.
    Get { path: String },
    /// Raw POST of a control path with an optional JSON body.
    Post { path: String, body: Option<String> },
    /// Raw DELETE of a control path.
    Delete { path: String },
    /// Print the CA certificate (PEM), or write it (PEM or DER by extension) to a file.
    Ca {
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Show the configuration, or set fields: `config access_ttl_secs=5 checksum=strict`.
    Config { settings: Vec<String> },
    /// List logins.
    Logins,
    /// Approve a pending login by short code or uuid, or `all`. Waits for it to appear.
    Approve {
        which: String,
        /// How long to wait for a matching pending login.
        #[arg(long, default_value_t = 30_000)]
        wait_ms: u64,
    },
    /// Refuse a pending login (the device sees a policy violation).
    Deny { which: String },
    /// Invalidate all access tokens (forces a refresh).
    ExpireAccess,
    /// Revoke all sessions (the next refresh says shouldLogout).
    RevokeSessions,
    /// List computers and their state.
    Computers,
    /// Wait until a computer is online; prints its machine id.
    WaitOnline {
        #[command(flatten)]
        machine: MachineArg,
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u64,
    },
    /// Run a shell command on the computer; prints its output and exits with its exit code.
    Exec {
        #[command(flatten)]
        machine: MachineArg,
        #[arg(long, default_value = "")]
        cwd: String,
        /// Soft timeout handed to the computer (ms).
        #[arg(long, default_value_t = 0)]
        timeout_ms: i32,
        /// How long to wait for the result.
        #[arg(long, default_value_t = 60_000)]
        wait_ms: u64,
        /// Mark the request as approved by the user (authorized_by_approval).
        #[arg(long)]
        approve: bool,
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
    /// Read a file on the computer; prints the content.
    Read {
        #[command(flatten)]
        machine: MachineArg,
        path: String,
        #[arg(long)]
        offset: Option<i32>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// List a directory on the computer; prints the tree as JSON.
    Ls {
        #[command(flatten)]
        machine: MachineArg,
        path: String,
    },
    /// Send a local file to the computer.
    Upload {
        #[command(flatten)]
        machine: MachineArg,
        local: PathBuf,
        remote: String,
    },
    /// Fetch a file from the computer (`-` = stdout).
    Download {
        #[command(flatten)]
        machine: MachineArg,
        remote: String,
        local: PathBuf,
    },
    /// Queue any request from its JSON form, e.g. '{"kind":"local_tool","tool_id":"x"}'.
    Request {
        #[command(flatten)]
        machine: MachineArg,
        spec: String,
        /// Wait this long for the result and print it.
        #[arg(long, default_value_t = 0)]
        wait_ms: u64,
    },
    /// Cancel a request.
    Cancel {
        #[command(flatten)]
        machine: MachineArg,
        request_id: String,
    },
    /// Print a request's record (state, output, frames).
    Result {
        request_id: String,
        #[arg(long, default_value_t = 0)]
        wait_ms: u64,
    },
    /// End the Watch streams: unavailable (default), clean, unauthenticated, abort.
    DropWatch {
        #[arg(long, default_value = "unavailable")]
        how: String,
    },
    /// Revoke the computer's credentials.
    RevokeCredential {
        #[command(flatten)]
        machine: MachineArg,
    },
    /// Play "the user removed this computer from the account".
    RemoveComputer {
        #[command(flatten)]
        machine: MachineArg,
    },
    /// Add a fault rule (JSON), e.g. '{"target":"PollGrokBot","times":2,"action":"connect","code":"unavailable"}'.
    Fault { rule: String },
    /// Transport faults: `fault-net write_chunk=7 tcp_chunk=0 chunk_delay_ms=2`.
    FaultNet { settings: Vec<String> },
    /// List fault rules.
    Faults,
    /// Remove all faults.
    ClearFaults,
    /// Protocol violations recorded so far. With --fail, exit 1 if there are any.
    Violations {
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        fail: bool,
    },
    /// The request log (newest last).
    Log {
        /// Only requests whose path contains this.
        #[arg(long, default_value = "")]
        path: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Include request headers.
        #[arg(long)]
        headers: bool,
    },
    /// List the bots.
    Agents,
    /// Script the next reply of a bot.
    ScriptReply { agent_id: String, text: String },
    /// Make a bot write a message on its own.
    Say { agent_id: String, text: String },
    /// Print a chat's transcript.
    Transcript {
        agent_id: String,
        #[arg(long, default_value = "")]
        session: String,
    },
    /// Messages the client sent.
    Sent,
    /// Script the next speech-recognition result.
    SttScript { text: String },
    /// List recorded audio.
    Audio,
    /// Save a recording (`last` or an id) as WAV.
    AudioGet { id: String, output: PathBuf },
    /// Script the next voice turn (JSON), e.g. '{"reply_transcript":"Hi","reply_ms":800}'.
    VoiceScript { turn: String },
    /// List voice calls.
    Calls,
}

struct Client {
    transport: Transport,
}

impl Client {
    async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, bytes::Bytes), String> {
        let path = if path.starts_with("/control") { path.to_owned() } else { format!("/control/{}", path.trim_start_matches('/')) };
        let headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        let body = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
        let reply = self
            .transport
            .send(method, &path, &headers, body)
            .await
            .map_err(|e| format!("cannot reach the control API at {}: {e}", self.transport.endpoint.origin))?;
        Ok((reply.status, reply.body))
    }

    async fn json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let (status, bytes) = self.request(method, path, body).await?;
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status != 200 {
            return Err(value["error"].as_str().map_or_else(|| format!("control API answered {status}"), str::to_owned));
        }
        Ok(value)
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.json("GET", path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        self.json("POST", path, Some(&body)).await
    }

    /// Queues a request and waits for its record.
    async fn run(&self, machine: &str, spec: Value, wait_ms: u64) -> Result<Value, String> {
        let queued = self.post(&format!("computers/{machine}/requests"), spec).await?;
        let id = queued["request_id"].as_str().ok_or("no request id")?.to_owned();
        let record = self.get(&format!("requests/{id}?wait_ms={wait_ms}")).await?;
        if record["state"] != "done" {
            return Err(format!("request {id} did not finish within {wait_ms} ms (state {})", record["state"]));
        }
        Ok(record)
    }
}

fn print(value: &Value) {
    println!("{}", serde_json::to_string_pretty(value).unwrap_or_default());
}

fn settings_to_json(settings: &[String]) -> Result<Value, String> {
    let mut map = serde_json::Map::new();
    for s in settings {
        let (key, value) = s.split_once('=').ok_or_else(|| format!("{s:?}: want key=value"))?;
        // Values are JSON where they parse as JSON (numbers, booleans, null), else strings.
        map.insert(key.to_owned(), serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned())));
    }
    Ok(Value::Object(map))
}

fn selector(which: &str) -> Value {
    if which == "all" {
        json!({"all": true})
    } else if uuid::Uuid::parse_str(which).is_ok() {
        json!({"uuid": which})
    } else {
        json!({"short_code": which})
    }
}

/// Runs a `ctl` command; returns the process exit code.
pub async fn run(args: CtlArgs) -> i32 {
    let transport = match Transport::new(&args.control, None) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("fakegrok ctl: {e}");
            return 2;
        }
    };
    match execute(&Client { transport }, args.command).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("fakegrok ctl: {e}");
            2
        }
    }
}

async fn execute(c: &Client, command: Command) -> Result<i32, String> {
    match command {
        Command::Info => print(&c.get("info").await?),
        Command::Get { path } => {
            let (status, bytes) = c.request("GET", &path, None).await?;
            std::io::stdout().write_all(&bytes).map_err(|e| e.to_string())?;
            println!();
            return Ok(if status == 200 { 0 } else { 1 });
        }
        Command::Post { path, body } => {
            let body = match body {
                Some(text) => Some(serde_json::from_str::<Value>(&text).map_err(|e| format!("body is not JSON: {e}"))?),
                None => None,
            };
            let (status, bytes) = c.request("POST", &path, body.as_ref()).await?;
            std::io::stdout().write_all(&bytes).map_err(|e| e.to_string())?;
            println!();
            return Ok(if status == 200 { 0 } else { 1 });
        }
        Command::Delete { path } => {
            let (status, bytes) = c.request("DELETE", &path, None).await?;
            std::io::stdout().write_all(&bytes).map_err(|e| e.to_string())?;
            println!();
            return Ok(if status == 200 { 0 } else { 1 });
        }
        Command::Ca { output } => {
            let der = output.as_ref().is_some_and(|p| p.extension().is_some_and(|e| e == "der" || e == "cer" || e == "crt"));
            let (status, bytes) = c.request("GET", if der { "ca.der" } else { "ca.pem" }, None).await?;
            if status != 200 {
                return Err("the emulator has no CA (TLS is off)".into());
            }
            match output {
                Some(path) => std::fs::write(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))?,
                None => std::io::stdout().write_all(&bytes).map_err(|e| e.to_string())?,
            }
        }
        Command::Config { settings } => {
            if settings.is_empty() {
                print(&c.get("config").await?);
            } else {
                print(&c.post("config", settings_to_json(&settings)?).await?);
            }
        }
        Command::Logins => print(&c.get("logins").await?),
        Command::Approve { which, wait_ms } => {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
            loop {
                match c.post("logins/approve", selector(&which)).await {
                    Ok(v) if v["approved"].as_array().is_some_and(|a| !a.is_empty()) => {
                        print(&v);
                        break;
                    }
                    Ok(_) | Err(_) if tokio::time::Instant::now() < deadline => {
                        // Wait for a pending login to show up, then try again.
                        let _ = c.get("logins?wait_ms=500").await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Ok(_) => return Err(format!("no pending login within {wait_ms} ms")),
                    Err(e) => return Err(e),
                }
            }
        }
        Command::Deny { which } => print(&c.post("logins/deny", selector(&which)).await?),
        Command::ExpireAccess => print(&c.post("sessions/expire-access", json!({})).await?),
        Command::RevokeSessions => print(&c.post("sessions/revoke", json!({})).await?),
        Command::Computers => print(&c.get("computers").await?),
        Command::WaitOnline { machine, timeout_ms } => {
            let v = c.get(&format!("computers/{}?wait_ms={timeout_ms}", machine.machine)).await?;
            println!("{}", v["machine_id"].as_str().unwrap_or_default());
        }
        Command::Exec { machine, cwd, timeout_ms, wait_ms, approve, command } => {
            let mut spec = json!({"kind": "shell", "command": command.join(" "), "working_directory": cwd, "timeout_ms": timeout_ms});
            if approve {
                spec["authorized_by_approval"] = json!(true);
            }
            let r = c.run(&machine.machine, spec, wait_ms).await?;
            print!("{}", r["stdout"].as_str().unwrap_or_default());
            eprint!("{}", r["stderr"].as_str().unwrap_or_default());
            if let Some(error) = r["error"].as_str() {
                eprintln!("fakegrok ctl: the computer refused or failed the request: {error}");
                return Ok(125);
            }
            return Ok(match r["exit_code"].as_i64() {
                Some(code) => (code & 0xff) as i32,
                None => {
                    eprintln!("fakegrok ctl: no exit event; result: {}", r["result"]);
                    125
                }
            });
        }
        Command::Read { machine, path, offset, limit } => {
            let r = c.run(&machine.machine, json!({"kind": "read", "path": path, "offset": offset, "limit": limit}), 60_000).await?;
            let result = &r["result"]["readResult"];
            match result["success"]["content"].as_str() {
                Some(content) => print!("{content}"),
                None => {
                    eprintln!("{}", if r["error"].is_null() { result.to_string() } else { r["error"].to_string() });
                    return Ok(1);
                }
            }
        }
        Command::Ls { machine, path } => {
            let r = c.run(&machine.machine, json!({"kind": "ls", "path": path}), 60_000).await?;
            print(&r["result"]["lsResult"]);
            return Ok(if r["result"]["lsResult"]["success"].is_object() { 0 } else { 1 });
        }
        Command::Upload { machine, local, remote } => {
            let data = std::fs::read(&local).map_err(|e| format!("{}: {e}", local.display()))?;
            let r = c.run(&machine.machine, json!({"kind": "upload", "path": remote, "data_b64": grokpb::b64::encode(&data)}), 120_000).await?;
            if let Some(error) = r["error"].as_str() {
                eprintln!("fakegrok ctl: upload failed: {error}");
                return Ok(1);
            }
            eprintln!("uploaded {} bytes to {remote}", data.len());
        }
        Command::Download { machine, remote, local } => {
            let r = c.run(&machine.machine, json!({"kind": "download", "path": remote}), 120_000).await?;
            if let Some(error) = r["error"].as_str() {
                eprintln!("fakegrok ctl: download failed: {error}");
                return Ok(1);
            }
            let id = r["request_id"].as_str().unwrap_or_default();
            let (_, bytes) = c.request("GET", &format!("requests/{id}/file"), None).await?;
            if local.as_os_str() == "-" {
                std::io::stdout().write_all(&bytes).map_err(|e| e.to_string())?;
            } else {
                std::fs::write(&local, &bytes).map_err(|e| format!("{}: {e}", local.display()))?;
                eprintln!("downloaded {} bytes ({} chunks) to {}", bytes.len(), r["file_chunks"], local.display());
            }
        }
        Command::Request { machine, spec, wait_ms } => {
            let spec: Value = serde_json::from_str(&spec).map_err(|e| format!("spec is not JSON: {e}"))?;
            let queued = c.post(&format!("computers/{}/requests", machine.machine), spec).await?;
            if wait_ms == 0 {
                print(&queued);
            } else {
                let id = queued["request_id"].as_str().unwrap_or_default();
                print(&c.get(&format!("requests/{id}?wait_ms={wait_ms}")).await?);
            }
        }
        Command::Cancel { machine, request_id } => {
            print(&c.post(&format!("computers/{}/requests", machine.machine), json!({"kind": "cancel", "target": request_id})).await?);
        }
        Command::Result { request_id, wait_ms } => print(&c.get(&format!("requests/{request_id}?wait_ms={wait_ms}")).await?),
        Command::DropWatch { how } => print(&c.post("watch/drop", json!({"how": how})).await?),
        Command::RevokeCredential { machine } => print(&c.post(&format!("computers/{}/revoke-credential", machine.machine), json!({})).await?),
        Command::RemoveComputer { machine } => print(&c.post(&format!("computers/{}/remove", machine.machine), json!({})).await?),
        Command::Fault { rule } => {
            let rule: Value = serde_json::from_str(&rule).map_err(|e| format!("rule is not JSON: {e}"))?;
            print(&c.post("faults", rule).await?);
        }
        Command::FaultNet { settings } => print(&c.post("faults/net", settings_to_json(&settings)?).await?),
        Command::Faults => print(&c.get("faults").await?),
        Command::ClearFaults => print(&c.json("DELETE", "faults", None).await?),
        Command::Violations { clear, fail } => {
            let v = c.get("violations").await?;
            let list = v.as_array().cloned().unwrap_or_default();
            for item in &list {
                println!("{:<40} {}  ({})", item["rule"].as_str().unwrap_or_default(), item["detail"].as_str().unwrap_or_default(), item["path"].as_str().unwrap_or_default());
            }
            eprintln!("{} violation(s)", list.len());
            if clear {
                c.json("DELETE", "violations", None).await?;
            }
            return Ok(if fail && !list.is_empty() { 1 } else { 0 });
        }
        Command::Log { path, limit, headers } => {
            let v = c.get(&format!("log?path={path}&limit={limit}&headers={}", u8::from(headers))).await?;
            if headers {
                print(&v);
            } else {
                for e in v.as_array().cloned().unwrap_or_default() {
                    println!(
                        "{:>5} {:<5} {:<4} {:<70} {:>3} {:<18} {:>5} ms  {}",
                        e["id"], e["listener"].as_str().unwrap_or_default(), e["method"].as_str().unwrap_or_default(),
                        e["path"].as_str().unwrap_or_default(), e["status"], e["code"].as_str().unwrap_or_default(),
                        e["duration_ms"], e["note"].as_str().unwrap_or_default()
                    );
                }
            }
        }
        Command::Agents => print(&c.get("chats/agents").await?),
        Command::ScriptReply { agent_id, text } => print(&c.post("chats/script", json!({"agent_id": agent_id, "text": text})).await?),
        Command::Say { agent_id, text } => print(&c.post("chats/say", json!({"agent_id": agent_id, "text": text})).await?),
        Command::Transcript { agent_id, session } => print(&c.get(&format!("chats/transcript?agent_id={agent_id}&session_id={session}")).await?),
        Command::Sent => print(&c.get("chats/sent").await?),
        Command::SttScript { text } => print(&c.post("stt/script", json!({"results": [{"text": text}]})).await?),
        Command::Audio => print(&c.get("audio").await?),
        Command::AudioGet { id, output } => {
            let (status, bytes) = c.request("GET", &format!("audio/{id}.wav"), None).await?;
            if status != 200 {
                return Err(String::from_utf8_lossy(&bytes).into_owned());
            }
            std::fs::write(&output, &bytes).map_err(|e| format!("{}: {e}", output.display()))?;
            eprintln!("wrote {} bytes to {}", bytes.len(), output.display());
        }
        Command::VoiceScript { turn } => {
            let turn: Value = serde_json::from_str(&turn).map_err(|e| format!("turn is not JSON: {e}"))?;
            print(&c.post("voice/script", json!({"turns": [turn]})).await?);
        }
        Command::Calls => print(&c.get("voice/calls").await?),
    }
    Ok(0)
}
