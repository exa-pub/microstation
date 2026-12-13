//! `grokctl`: the host CLI over `crates/grokclient`. Demo and test vehicle: it signs in, serves
//! as a "computer" from a directory, lists bots and chats, tails a chat and sends messages.
//!
//! State (session tokens, machine identity) lives in its own directory, by default
//! `~/.local/state/microstation-grokctl`; it never uses `~/.grok`.
//!
//! `grokctl probe …` are read-only checks against the live service that print shapes, never
//! content (see `probe.rs`); `--trace` shows the HTTP heads and TLS facts of every connection.
//! `grokctl live …` are the bounded write-side checks (see `live.rs`): they change things in
//! the account and need the owner's approval.

mod host;
mod live;
mod live_say;
mod live_voice;
mod net;
mod probe;
mod probe_voice;
mod store;
mod wiretap;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use grokclient::chats::{
    ChatRef, ChatUpdate, ChatWindow, Chats, ListLimits, SendOutcome, WatchConfig,
};
use grokclient::computer::{
    load_or_create_machine, Broker, BrokerConfig, BrokerEvent, BrokerEvents, Decision, Permission,
    PermissionPrompt, PermissionRequest,
};
use grokclient::session::{ClientConfig, Session};
use grokclient::transcript::{Row, RowKind, RowLimits};
use tokio::io::AsyncBufReadExt;

use host::HostStation;
use net::TokioConnector;
use store::{OsRng, StateDir, SystemClock};

#[derive(Parser)]
#[command(
    name = "grokctl",
    version,
    about = "Grok client for a host (demo of crates/grokclient)"
)]
struct Cli {
    /// Base URL of the backend.
    #[arg(
        long,
        global = true,
        env = "GROKCTL_API",
        default_value = "https://api2.cursor.sh"
    )]
    api: String,
    /// Base URL of the login page.
    #[arg(
        long,
        global = true,
        env = "GROKCTL_WEB",
        default_value = "https://cursor.com"
    )]
    web: String,
    /// An extra CA certificate to trust (PEM or DER), e.g. the emulator's.
    #[arg(long, global = true, env = "GROKCTL_CA")]
    ca: Option<PathBuf>,
    /// Where the session and the machine identity are kept.
    #[arg(long, global = true, env = "GROKCTL_STATE")]
    state: Option<PathBuf>,
    /// The desktop version whose protocol is spoken (`x-cursor-client-version`).
    #[arg(
        long,
        global = true,
        env = "GROKCTL_CLIENT_VERSION",
        default_value = "1.9.0"
    )]
    client_version: String,
    /// Log the client's activity to stderr.
    #[arg(short, long, global = true)]
    verbose: bool,
    /// Print the request and response heads (credentials and identifiers as lengths only), the
    /// TLS parameters and the server's TLS record sizes of every connection to stderr.
    #[arg(long, global = true)]
    trace: bool,
    /// Pretend the local clock is off by this many seconds until the server's `Date` header
    /// corrects it (negative: behind).
    #[arg(long, global = true, default_value_t = 0, allow_hyphen_values = true)]
    clock_skew_secs: i64,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in: prints the login URL and the verification code, waits for the sign-in.
    Login {
        /// Also draw the URL as a QR code.
        #[arg(long)]
        qr: bool,
        /// Name shown for this device on the sign-in page.
        #[arg(long, default_value = "grokctl")]
        device_name: String,
    },
    /// Forget the session.
    Logout,
    /// Show the signed-in account.
    Whoami,
    /// Register as a computer and serve the bot's requests until interrupted.
    Connect {
        /// Directory that file operations are confined to (commands start there).
        #[arg(long)]
        root: PathBuf,
        /// What to do with requests when the server leaves the decision to the computer.
        #[arg(long, default_value = "ask")]
        permission: String,
        /// Name of the computer in Grok.
        #[arg(long, default_value = "grokctl station")]
        label: String,
        /// Largest upload accepted, in bytes.
        #[arg(long, default_value_t = 100 * 1024 * 1024)]
        max_upload: u64,
    },
    /// List the bots.
    Bots,
    /// List the chats (sessions) of a bot.
    Chats { bot: String },
    /// Print the last rows of a chat and follow it. A chat is `<bot>` or `<bot>/<session>`.
    Tail {
        chat: String,
        /// Rows to start with.
        #[arg(short = 'n', long, default_value_t = 10)]
        rows: u32,
        /// Stop after this many seconds (default: until interrupted).
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Send a message to a chat.
    Send { chat: String, text: String },
    /// Read-only checks against the live service; prints shapes, never content.
    Probe {
        #[command(subcommand)]
        probe: probe::Probe,
    },
    /// The write-side checks against the live service, one bounded step per command (see
    /// `tools/grokctl/README.md`). They change things in the account: run them
    /// only with the owner's approval.
    Live {
        /// The run directory (default: the newest one under `<state>/runs`).
        #[arg(long)]
        run: Option<PathBuf>,
        #[command(subcommand)]
        step: live::Live,
    },
}

struct Stderr;

impl log::Log for Stderr {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        eprintln!(
            "[{}] {}",
            record.level().as_str().to_lowercase(),
            record.args()
        );
    }
    fn flush(&self) {}
}

struct PrintEvents;

impl BrokerEvents for PrintEvents {
    fn event(&self, event: BrokerEvent) {
        match event {
            BrokerEvent::Connecting => eprintln!("connecting..."),
            BrokerEvent::Connected => eprintln!("online"),
            BrokerEvent::Reconnecting { delay_ms, reason } => {
                eprintln!("offline ({reason}); reconnecting in {delay_ms} ms")
            }
            BrokerEvent::RequestStarted {
                id, description, ..
            } => eprintln!("#{id} {description}"),
            BrokerEvent::RequestFinished { id, ok } => {
                eprintln!("#{id} {}", if ok { "done" } else { "not done" })
            }
            BrokerEvent::UploadProgress {
                path,
                received,
                total,
            } if received == total => eprintln!("received {path} ({total} bytes)"),
            BrokerEvent::PermissionChanged(p) => eprintln!("permission is now \"{}\"", p.as_str()),
            BrokerEvent::Stopped => eprintln!("stopped"),
            _ => {}
        }
    }
}

/// Asks on the terminal: y = once, a = always for this run, anything else = no.
struct TerminalPrompt;

impl PermissionPrompt for TerminalPrompt {
    async fn ask(&self, request: &PermissionRequest<'_>) -> Decision {
        eprint!(
            "{}? [y/N, a = allow all for the rest of this session] ",
            request.description
        );
        let mut line = String::new();
        let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
        match stdin.read_line(&mut line).await {
            Ok(n) if n > 0 => match line.trim().to_lowercase().as_str() {
                "y" | "yes" => Decision::AllowOnce,
                "a" => Decision::AllowAlways,
                _ => Decision::Deny,
            },
            // Nobody to ask.
            _ => Decision::Deny,
        }
    }
}

fn chat_ref(chat: &str) -> ChatRef {
    match chat.split_once('/') {
        Some((bot, session)) => ChatRef {
            agent_id: bot.into(),
            session_id: session.into(),
        },
        None => ChatRef::main(chat),
    }
}

fn print_row(row: &Row) {
    let who = match row.kind {
        RowKind::User => "you",
        RowKind::Bot => "bot",
        RowKind::Tool => "tool",
        RowKind::Notice => "note",
        RowKind::Event => "event",
        RowKind::VoiceCall => "call",
        RowKind::Attachment => "file",
        RowKind::Other => "other",
    };
    let more = if row.truncated { " […]" } else { "" };
    let detail = if row.detail.is_empty() {
        String::new()
    } else {
        format!(" ({})", row.detail)
    };
    println!("{:>5} {who:>5}: {}{more}{detail}", row.seq, row.text);
}

fn qr(url: &str) -> Option<String> {
    use qrcode::render::unicode::Dense1x2;
    let code =
        qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::L).ok()?;
    Some(code.render::<Dense1x2>().quiet_zone(true).build())
}

async fn signed_in<'a>(session: &Session<'a, TokioConnector, StateDir>) -> Result<(), String> {
    match session.restore().await {
        Ok(true) => Ok(()),
        Ok(false) => Err("not signed in; run `grokctl login` first".into()),
        Err(e) => Err(format!("cannot read the stored session: {e}")),
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    let state_dir = cli.state.clone().unwrap_or_else(store::default_state_dir);
    let state = StateDir::open(&state_dir)?;
    let ca = match &cli.ca {
        Some(path) => {
            Some(std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?)
        }
        None => None,
    };
    // The live steps always trace: into the step's file in the run directory.
    let tracing = cli.trace || matches!(cli.command, Command::Live { .. });
    let trace = net::Trace {
        heads: tracing,
        tls: tracing,
    };
    let connector = TokioConnector::new(ca.as_deref(), trace)?;
    let clock = SystemClock {
        skew_secs: cli.clock_skew_secs,
    };
    let rng = OsRng;
    let machine = load_or_create_machine(&state, &rng)
        .await
        .map_err(|e| format!("machine identity: {e}"))?;
    let mut config = ClientConfig {
        api_base: cli.api.clone(),
        website_base: cli.web.clone(),
        client_version: cli.client_version.clone(),
        ..ClientConfig::default()
    };
    if let Command::Login { device_name, .. } = &cli.command {
        config.device_name = device_name.clone();
    }
    // The chat step's station and event sink outlive the session that the broker borrows.
    let live_rig = match &cli.command {
        Command::Live { step, .. } => live::Rig::for_step(step)?,
        _ => None,
    };
    let session = Session::new(
        &connector,
        &clock,
        &rng,
        &state,
        &machine.machine_id,
        config,
    )
    .map_err(|e| e.to_string())?;
    let err = |e: grokclient::Error| e.to_string();

    match cli.command {
        Command::Login { qr: want_qr, .. } => {
            let mut login = session.begin_login().await.map_err(err)?;
            println!("Open this page and sign in:\n\n  {}\n", login.url);
            if want_qr {
                if let Some(picture) = qr(&login.url) {
                    println!("{picture}");
                }
            }
            match &login.short_code {
                Some(code) => println!("The sign-in page shows this code for this login: {code}"),
                None => println!("(legacy login: no verification code)"),
            }
            let account = session.wait_login(&mut login).await.map_err(err)?;
            println!(
                "Signed in as {}",
                account.email.as_deref().unwrap_or(&account.auth_id)
            );
        }
        Command::Logout => {
            let _ = session.restore().await;
            session.logout().await.map_err(err)?;
            println!("Signed out");
        }
        Command::Whoami => {
            signed_in(&session).await?;
            let me = session.get_me().await.map_err(err)?;
            println!(
                "{} ({})",
                me.email.as_deref().unwrap_or("no e-mail"),
                me.auth_id
            );
            println!("machine id {}", machine.machine_id);
        }
        Command::Connect {
            root,
            permission,
            label,
            max_upload,
        } => {
            signed_in(&session).await?;
            let permission =
                Permission::parse(&permission).ok_or("--permission takes ask, always or never")?;
            let station = HostStation::new(&root)?;
            let config = BrokerConfig {
                label,
                local_root: station.root().display().to_string(),
                permission,
                max_upload_bytes: max_upload,
                // A host has the memory for the desktop's sizes.
                max_read_bytes: 1024 * 1024,
                output_piece: 16 * 1024,
                download_chunk: 256 * 1024,
                submit_max_bytes: 1024 * 1024,
                outbox_bytes: 2 * 1024 * 1024,
                ..BrokerConfig::default()
            };
            let (prompt, events) = (TerminalPrompt, PrintEvents);
            let broker = Broker::new(&session, &state, &station, &prompt, &events, config);
            eprintln!(
                "serving {} as machine {}",
                station.root().display(),
                machine.machine_id
            );
            let interrupt = async {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending().await } } => {}
                }
                eprintln!("shutting down...");
                broker.shutdown();
                std::future::pending::<()>().await
            };
            tokio::select! {
                ended = broker.run() => ended.map_err(err)?,
                gone = session.maintain() => return Err(gone.to_string()),
                () = interrupt => {}
            }
        }
        Command::Bots => {
            signed_in(&session).await?;
            let chats = Chats::new(&session);
            let bots = chats.list_bots(&ListLimits::default()).await.map_err(err)?;
            let statuses = chats
                .list_statuses(&[], &ListLimits::default())
                .await
                .unwrap_or_default();
            for bot in bots {
                let status = statuses.iter().find(|s| s.agent_id == bot.agent_id);
                let unread = status.map_or(0, |s| s.unread_count);
                let state = if status.is_some_and(|s| s.is_running) {
                    "running"
                } else {
                    "idle"
                };
                println!(
                    "{}  {}  [{}; {state}; {unread} unread]  {}",
                    bot.agent_id,
                    bot.name,
                    if bot.is_server_run() {
                        "server-run"
                    } else {
                        "box"
                    },
                    bot.title
                );
                if let Some(preview) = status
                    .map(|s| s.last_message_preview.as_str())
                    .filter(|p| !p.is_empty())
                {
                    println!("    {preview}");
                }
            }
        }
        Command::Chats { bot } => {
            signed_in(&session).await?;
            for s in Chats::new(&session)
                .list_sessions(&bot)
                .await
                .map_err(err)?
            {
                let name = if s.session_id.is_empty() {
                    bot.clone()
                } else {
                    format!("{bot}/{}", s.session_id)
                };
                println!("{name}  kind {}  updated {}", s.kind, s.updated_at_ms);
            }
        }
        Command::Tail {
            chat,
            rows,
            seconds,
        } => {
            signed_in(&session).await?;
            let chats = Chats::new(&session);
            let chat = chat_ref(&chat);
            let limits = RowLimits {
                max_text: 16 * 1024,
            };
            let page = chats
                .list_rows(&chat, None, rows.max(1), &limits)
                .await
                .map_err(err)?;
            page.rows
                .iter()
                .filter(|r| !r.is_empty_placeholder())
                .for_each(print_row);
            let mut window = ChatWindow::new(rows.max(1) as usize);
            window.load(page.clone());
            let mut watch = chats.watch(
                chat,
                Some(&page),
                WatchConfig {
                    rows: limits,
                    ..WatchConfig::default()
                },
            );
            let follow = async {
                loop {
                    let mut updates = Vec::new();
                    watch.next(|u| updates.push(u)).await.map_err(err)?;
                    for update in updates {
                        match &update {
                            ChatUpdate::Row(row)
                                if !row.is_empty_placeholder() && !row.streaming =>
                            {
                                print_row(row)
                            }
                            ChatUpdate::Cleared { .. } => println!("      (new conversation)"),
                            ChatUpdate::TurnFailed { summary, .. } => {
                                println!("      (the bot's turn failed: {summary})")
                            }
                            ChatUpdate::Reconnecting { delay_ms } => {
                                eprintln!("stream lost; reconnecting in {delay_ms} ms")
                            }
                            _ => {}
                        }
                        window.apply(update);
                    }
                }
                #[allow(unreachable_code)]
                Ok::<(), String>(())
            };
            let stop = async {
                match seconds {
                    Some(s) => tokio::time::sleep(std::time::Duration::from_secs(s)).await,
                    None => {
                        let _ = tokio::signal::ctrl_c().await;
                    }
                }
            };
            tokio::select! {
                r = follow => r?,
                () = stop => {}
            }
        }
        Command::Probe { probe } => {
            signed_in(&session).await?;
            probe::run(probe, &session, &machine).await?;
        }
        Command::Live { run, step } => {
            signed_in(&session).await?;
            live::run(
                step,
                &session,
                &state,
                live_rig.as_ref(),
                &state_dir,
                &machine,
                run.as_deref(),
                ca.as_deref(),
            )
            .await?;
        }
        Command::Send { chat, text } => {
            signed_in(&session).await?;
            match Chats::new(&session)
                .send(&chat_ref(&chat), &text)
                .await
                .map_err(err)?
            {
                SendOutcome::Accepted { message_id, .. } => println!("sent ({message_id})"),
                SendOutcome::Refused { message, .. } => {
                    return Err(format!("the bot refused the message: {message}"))
                }
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.verbose {
        let _ = log::set_logger(&Stderr);
        log::set_max_level(log::LevelFilter::Info);
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("grokctl: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("grokctl: {message}");
            ExitCode::FAILURE
        }
    }
}
