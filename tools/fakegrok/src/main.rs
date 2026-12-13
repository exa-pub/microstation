//! `fakegrok serve`: run the emulator. `fakegrok ctl ...`: drive a running one.

use std::net::IpAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use fakegrok::ctl::{self, CtlArgs};
use fakegrok::{Fake, Options, TlsProfile};

#[derive(Parser, Debug)]
#[command(name = "fakegrok", version, about = "Emulator of the Grok Bot backend for firmware tests")]
struct Cli {
    #[command(subcommand)]
    command: Top,
}

#[derive(Subcommand, Debug)]
enum Top {
    /// Run the emulator until interrupted.
    Serve(ServeArgs),
    /// Talk to a running emulator's control API.
    Ctl(CtlArgs),
    /// Run a simulated station against an emulator: log in, register, serve requests with a
    /// few built-in commands and an in-memory file system. For trying things without firmware.
    SimDevice {
        /// API base URL of the emulator.
        #[arg(long, default_value = "https://127.0.0.1:8443")]
        api: String,
        /// Website base URL (for the login URL); default: the API base.
        #[arg(long)]
        website: Option<String>,
        /// CA certificate (PEM) of the emulator; default: the one in the state directory.
        #[arg(long)]
        ca: Option<PathBuf>,
        #[arg(long, default_value = "MicroStation (sim)")]
        label: String,
    },
    /// Create the test CA if needed and print the path of its PEM file.
    Ca {
        #[arg(long, env = "FAKEGROK_STATE_DIR")]
        state_dir: Option<PathBuf>,
    },
}

#[derive(Args, Debug)]
struct ServeArgs {
    /// Address the protocol listeners bind to (0.0.0.0 to be reachable from an emulator or a
    /// device).
    #[arg(long, default_value = "127.0.0.1")]
    bind: IpAddr,
    /// HTTPS port (API, login page and realtime socket unless split below).
    #[arg(long, default_value_t = 8443)]
    https_port: u16,
    /// Plain-HTTP port for early bring-up.
    #[arg(long, default_value_t = 8080)]
    http_port: u16,
    /// Serve the login page (cursor.com) on its own HTTPS port.
    #[arg(long)]
    web_https_port: Option<u16>,
    /// Serve the realtime socket (api.x.ai) on its own HTTPS port.
    #[arg(long)]
    xai_https_port: Option<u16>,
    /// Port of the control API.
    #[arg(long, default_value_t = 8090)]
    control_port: u16,
    /// Address of the control API.
    #[arg(long, default_value = "127.0.0.1")]
    control_bind: IpAddr,
    /// Host name or IP under which the client reaches this machine (printed URLs, login URL,
    /// certificate). Default: the bind address.
    #[arg(long)]
    public_host: Option<String>,
    /// Extra name or IP for the certificate; repeatable.
    #[arg(long = "san")]
    sans: Vec<String>,
    /// Where the CA and keys are kept.
    #[arg(long, env = "FAKEGROK_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// `production`: only what api2.cursor.sh is known to accept; `wide`: every suite.
    #[arg(long, default_value = "production")]
    tls_profile: String,
    /// Do not serve HTTPS.
    #[arg(long)]
    no_tls: bool,
    /// Do not serve plain HTTP.
    #[arg(long)]
    no_http: bool,
    /// Complete every login without approval.
    #[arg(long)]
    auto_approve: bool,
    /// Configuration overrides: `--set access_ttl_secs=30 --set checksum=strict`.
    #[arg(long = "set")]
    settings: Vec<String>,
    /// Log every request to stderr.
    #[arg(long, short)]
    verbose: bool,
}

fn options(args: ServeArgs) -> Result<Options, String> {
    let mut opts = Options {
        bind: args.bind,
        tls_port: (!args.no_tls).then_some(args.https_port),
        plain_port: (!args.no_http).then_some(args.http_port),
        web_tls_port: args.web_https_port,
        xai_tls_port: args.xai_https_port,
        control_bind: args.control_bind,
        control_port: Some(args.control_port),
        public_host: args.public_host,
        sans: args.sans,
        tls_profile: match args.tls_profile.as_str() {
            "production" => TlsProfile::Production,
            "wide" => TlsProfile::Wide,
            other => return Err(format!("--tls-profile {other:?}: want production or wide")),
        },
        verbose: args.verbose,
        ..Options::default()
    };
    if let Some(dir) = args.state_dir {
        opts.state_dir = dir;
    }
    let mut patch = serde_json::Map::new();
    for s in &args.settings {
        let (key, value) = s.split_once('=').ok_or_else(|| format!("--set {s:?}: want key=value"))?;
        patch.insert(key.to_owned(), serde_json::from_str(value).unwrap_or_else(|_| serde_json::Value::String(value.to_owned())));
    }
    if args.auto_approve {
        patch.insert("auto_approve".into(), true.into());
    }
    opts.config = opts.config.patched(&serde_json::Value::Object(patch))?;
    Ok(opts)
}

async fn serve(args: ServeArgs) -> i32 {
    let fake = match options(args) {
        Ok(opts) => Fake::start(opts).await,
        Err(e) => Err(e),
    };
    let fake = match fake {
        Ok(f) => f,
        Err(e) => {
            eprintln!("fakegrok: {e}");
            return 1;
        }
    };
    print!("{}", fake.banner());
    println!("Approve logins with `fakegrok ctl approve <code|all>` or on the login page. Ctrl-C stops.");
    let _ = tokio::signal::ctrl_c().await;
    eprintln!("fakegrok: stopping");
    fake.shutdown();
    0
}

fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    grokpb::b64::decode(body.trim())
}

async fn sim_device(api: String, website: Option<String>, ca: Option<PathBuf>, label: String) -> i32 {
    use fakegrok::sim::{PollResult, SimComputer, SimDevice};
    let run = async {
        let ca_der = if api.starts_with("https") {
            let path = ca.unwrap_or_else(|| fakegrok::default_state_dir().join("ca.pem"));
            let pem = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            Some(pem_to_der(&pem).ok_or("the CA file is not a PEM certificate")?)
        } else {
            None
        };
        let mut device = SimDevice::new(&api, website.as_deref().unwrap_or(&api), ca_der.as_deref())?;
        let login = device.start_login().await?;
        println!("Scan / open to sign in:\n  {}", login.url);
        if !login.short_code.is_empty() {
            println!("Verification code: {}", login.short_code);
        }
        let mut delay = std::time::Duration::from_secs(1);
        loop {
            match device.poll_login(&login).await? {
                PollResult::Done => break,
                PollResult::Pending | PollResult::InvalidProof => {}
                other => return Err(format!("login failed: {other:?}")),
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 6 / 5).min(std::time::Duration::from_secs(10));
        }
        let me = device.get_me().await.map_err(|e| e.to_string())?;
        println!("Logged in as {}", me.email.unwrap_or_default());
        device.register(&label, "always").await.map_err(|e| e.to_string())?;
        device.issue_credential().await.map_err(|e| e.to_string())?;
        println!("Registered as {label} ({}); serving requests. Ctrl-C stops.", device.machine_id);
        let computer = SimComputer::new(device, &label);
        computer.files.lock().expect("files").insert("/sd/readme.txt".into(), b"Hello from the simulated station.\n".to_vec());
        tokio::select! {
            () = computer.run() => Err("the computer credential was rejected".to_owned()),
            _ = tokio::signal::ctrl_c() => Ok(()),
        }
    };
    match run.await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("fakegrok sim-device: {e}");
            1
        }
    }
}

fn main() {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let code = runtime.block_on(async {
        match cli.command {
            Top::Serve(args) => serve(args).await,
            Top::Ctl(args) => ctl::run(args).await,
            Top::SimDevice { api, website, ca, label } => sim_device(api, website, ca, label).await,
            Top::Ca { state_dir } => {
                let dir = state_dir.unwrap_or_else(fakegrok::default_state_dir);
                match fakegrok::tls::load_or_create(&dir, &["localhost".to_owned()]) {
                    Ok(m) => {
                        println!("{}", m.dir.join("ca.pem").display());
                        0
                    }
                    Err(e) => {
                        eprintln!("fakegrok: {e}");
                        1
                    }
                }
            }
        }
    });
    std::process::exit(code);
}
