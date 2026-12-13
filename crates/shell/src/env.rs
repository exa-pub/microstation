//! Interfaces between the shell and its embedder: [`ShellEnv`] (device and
//! app commands that the firmware implements) and [`ExternalCommand`] (extra
//! commands registered at run time).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use async_trait::async_trait;
use vfs::Vfs;

use super::io::{ByteSink, ByteSource, IoResult};

/// Error of a [`ShellEnv`] operation; the text is shown to the caller as
/// `<command>: <text>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvError(pub String);

impl EnvError {
    pub fn new(msg: &str) -> EnvError {
        EnvError(String::from(msg))
    }

    /// The default answer of methods the embedder did not implement.
    pub fn unsupported() -> EnvError {
        EnvError::new("not available on this device")
    }
}

impl core::fmt::Display for EnvError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

pub type EnvResult<T> = Result<T, EnvError>;

/// An HTTP request issued by `curl` / `http` / `wget`.
#[derive(Debug, Clone)]
pub struct HttpRequest<'a> {
    /// `GET`, `POST`, `PUT`, `DELETE`, `HEAD`, ...
    pub method: &'a str,
    pub url: &'a str,
    /// Extra request headers, in order.
    pub headers: &'a [(String, String)],
    /// Length of the request body that will be read from the body source
    /// (`None` = no body).
    pub body_len: Option<u64>,
    /// Follow redirects (`-L`).
    pub follow_redirects: bool,
    /// Overall timeout in seconds (`-m`), 0 = the embedder's default.
    pub timeout_secs: u32,
    /// Skip TLS certificate verification (`-k`); embedders may ignore it.
    pub insecure: bool,
}

/// Receives an HTTP response as it arrives.
#[async_trait(?Send)]
pub trait HttpSink {
    /// Status line and headers of the final response (after redirects).
    /// Called exactly once, before any body data.
    async fn head(&mut self, status: u16, headers: &[(String, String)]) -> IoResult<()>;
    /// A piece of the response body.
    async fn body(&mut self, chunk: &[u8]) -> IoResult<()>;
}

/// Source language of `build`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLang {
    Rust,
    C,
}

/// Device and app operations behind shell commands. The firmware implements
/// this; every method has a default that reports "not available", so an
/// embedder can start with an empty `impl` and grow.
///
/// All methods may take long (network, audio); they are cancelled by
/// dropping the returned future, so they must be cancel-safe.
#[async_trait(?Send)]
pub trait ShellEnv {
    /// Unix time in seconds, 0 when unknown (`date`, file times).
    fn unix_time(&self) -> u64 {
        0
    }

    /// `hostname`, `uname -n`.
    fn hostname(&self) -> String {
        String::from("station")
    }

    /// Firmware version for `uname -r`.
    fn version(&self) -> String {
        String::from(env!("CARGO_PKG_VERSION"))
    }

    /// The chip for `uname -m`, e.g. `esp32s3`.
    fn machine(&self) -> String {
        String::from("unknown")
    }

    /// The board's id for `uname -o`, e.g. `core2-v13`.
    fn board(&self) -> String {
        String::from("unknown")
    }

    /// `tone <hz> <ms>`: play a sine tone and wait until it ends.
    async fn tone(&self, _hz: u32, _ms: u32) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }

    /// `say <text>`: speak text (cloud TTS) and wait until it ends.
    async fn say(&self, _text: &str) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }

    /// `vibrate <ms>`.
    async fn vibrate(&self, _ms: u32) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }

    /// `notify <text>`: show a notification on the screen.
    async fn notify(&self, _text: &str) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }

    /// `wifi scan`: write one line per network (`SSID  RSSI  CHANNEL  SECURITY`).
    async fn wifi_scan(&self, _out: &mut dyn ByteSink) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }

    /// Perform an HTTP(S) request. The request body (if `req.body_len` is
    /// set) is read from `body`; the response is delivered to `sink` as it
    /// arrives. Transport errors are returned as `EnvError`; HTTP error
    /// statuses are *not* errors.
    async fn http(
        &self,
        _req: &HttpRequest<'_>,
        _body: &mut dyn ByteSource,
        _sink: &mut dyn HttpSink,
    ) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }

    /// `build <src>`: compile a source file to WebAssembly on the build
    /// server. `src` streams the source, `wasm` receives the module,
    /// `log` receives compiler diagnostics. Returns whether the build
    /// succeeded (on failure nothing useful was written to `wasm`).
    async fn build(
        &self,
        _name: &str,
        _lang: SourceLang,
        _src: &mut dyn ByteSource,
        _wasm: &mut dyn ByteSink,
        _log: &mut dyn ByteSink,
    ) -> EnvResult<bool> {
        Err(EnvError::unsupported())
    }

    /// `run <app.wasm> [args]`: start an app and wait until it exits,
    /// forwarding what it prints. Returns its exit code. Dropping the future
    /// (timeout, cancel, `kill`) must stop the app.
    async fn app_run(
        &self,
        _path: &str,
        _args: &[String],
        _stdout: &mut dyn ByteSink,
    ) -> EnvResult<i32> {
        Err(EnvError::unsupported())
    }

    /// `stop <app>`: stop a running app by name or path.
    async fn app_stop(&self, _name: &str) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }

    /// `home set <app.wasm>`: make an app the home screen.
    async fn home_set(&self, _path: &str) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }

    /// `home show`: path of the current home-screen app (empty = built-in).
    async fn home_get(&self) -> EnvResult<String> {
        Err(EnvError::unsupported())
    }

    /// `reboot`: restart the device (after the current response was sent).
    async fn reboot(&self) -> EnvResult<()> {
        Err(EnvError::unsupported())
    }
}

/// A `ShellEnv` with all defaults (nothing available). Useful for tests.
pub struct NoEnv;
impl ShellEnv for NoEnv {}

/// Arguments of an external command invocation.
pub struct ExtArgs<'a> {
    /// `argv[0]` is the command name.
    pub argv: &'a [String],
    /// Current directory (absolute, normalised).
    pub cwd: &'a str,
    /// Exported variables.
    pub env: &'a [(String, String)],
    pub vfs: &'a Vfs,
    pub stdin: &'a mut dyn ByteSource,
    pub stdout: &'a mut dyn ByteSink,
    pub stderr: &'a mut dyn ByteSink,
}

/// A command provided by the embedder, registered with
/// `Session::register_command`. It takes part in pipelines and redirections
/// like a builtin.
#[async_trait(?Send)]
pub trait ExternalCommand {
    fn name(&self) -> &str;
    /// One line for `help`, e.g. `"lamp on|off   switch the desk lamp"`.
    fn help(&self) -> &str;
    /// Run the command; the return value is the exit status.
    async fn run(&self, args: ExtArgs<'_>) -> i32;
}

/// Collect a byte source into memory, up to `limit` bytes (helper for
/// embedders that need a whole request body).
pub async fn read_to_vec(src: &mut dyn ByteSource, limit: usize) -> IoResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 || out.len() >= limit {
            return Ok(out);
        }
        let take = n.min(limit - out.len());
        out.extend_from_slice(&buf[..take]);
    }
}
