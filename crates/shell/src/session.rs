//! The embedding API: a [`Session`] is one persistent shell (current
//! directory, variables, functions, background jobs) on top of a [`Vfs`],
//! plus the streaming file operations a remote-control protocol needs.
//!
//! See the crate README for how each call maps onto the Grok Bot
//! "computer" protocol.

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::future::{poll_fn, Future};
use core::pin::Pin;
use core::task::Poll;

use async_trait::async_trait;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use vfs::{path, DirEntry, Error, File, FileType, Metadata, OpenFlags, SeekFrom, Vfs};

use crate::env::{ExternalCommand, ShellEnv};
use crate::interp::{
    adopt_job, open_job_log, start_job_log, CancelToken, Core, Interp, JobSet, JobState, Limits,
    LocalFut, ShellState, Var,
};
use crate::io::{ByteSink, ByteSource, Io, IoError, IoResult, OutChan, Stream};
use crate::parse;

/// Receives the output of a foreground command as it is produced. Chunks
/// are at most [`Limits::chunk`] bytes of raw bytes (use
/// [`Utf8Chunker`](crate::io::Utf8Chunker) to turn them into text).
/// stdout and stderr chunks arrive in the order the command wrote them.
#[async_trait(?Send)]
pub trait OutputSink {
    async fn stdout(&mut self, data: &[u8]);
    async fn stderr(&mut self, data: &[u8]);
}

/// Static configuration of a session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Initial and fallback working directory (`$HOME`).
    pub home: String,
    /// Directory for the output files of background jobs (should be on a RAM filesystem).
    pub terminals_dir: String,
    pub limits: Limits,
}

impl Default for SessionConfig {
    fn default() -> SessionConfig {
        SessionConfig {
            home: String::from("/home"),
            terminals_dir: String::from("/tmp/terminals"),
            limits: Limits::default(),
        }
    }
}

/// What happens when the soft timeout of [`ExecRequest`] expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnTimeout {
    /// Abort the command.
    #[default]
    Cancel,
    /// Let it continue as a background job; its further output goes to the job's file.
    Background,
}

/// A foreground command to run.
#[derive(Clone, Default)]
pub struct ExecRequest<'a> {
    pub command: &'a str,
    /// Working directory; `None` or empty = the session's current directory.
    /// A relative path is taken relative to the current directory.
    pub cwd: Option<&'a str>,
    /// Extra exported variables for this command only.
    pub env: &'a [(&'a str, &'a str)],
    /// Data for the command's standard input.
    pub stdin: Option<&'a [u8]>,
    /// Soft timeout; see [`OnTimeout`].
    pub timeout: Option<Duration>,
    pub on_timeout: OnTimeout,
    /// Hard timeout: the command is always aborted when it expires.
    pub hard_timeout: Option<Duration>,
    /// Maximum bytes of stdout / stderr delivered to the sink; the rest is
    /// dropped (the command keeps running). `None` = unlimited.
    pub max_stdout: Option<u64>,
    pub max_stderr: Option<u64>,
    pub cancel: Option<&'a CancelToken>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    Cancelled,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecOutcome {
    /// The command ran to completion with this exit status.
    Exited(i32),
    /// The command was aborted; nothing of it is running any more.
    Aborted(AbortReason),
    /// The soft timeout expired and the command continues as a background job.
    Backgrounded(JobInfo),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub outcome: ExecOutcome,
    /// The session's working directory after the command.
    pub cwd: String,
    /// The requested working directory did not exist; the command ran in
    /// the home directory (a notice was written to stderr first).
    pub cwd_missing: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub elapsed: Duration,
}

/// Description of a background job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInfo {
    /// Job id, 1000 and up; also used as its "pid".
    pub id: u32,
    pub command: String,
    pub cwd: String,
    /// File that receives the job's output (header, output, footer).
    pub log_path: String,
    pub state: JobState,
    pub running_for: Duration,
}

/// Why a text read was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    NotFound,
    /// Not readable as text; the string is the reason
    /// (`"Path is a directory, not a file"`, `"File content is binary data, not text"`).
    Invalid(&'static str),
    Io(Error),
}

impl core::fmt::Display for ReadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ReadError::NotFound => f.write_str("No such file or directory"),
            ReadError::Invalid(r) => f.write_str(r),
            ReadError::Io(e) => e.fmt(f),
        }
    }
}

/// A line range for [`Session::read_text`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextRange {
    /// 1-based first line; 0 and 1 both mean the first line; negative counts
    /// from the end (-1 = the last line).
    pub offset: Option<i64>,
    /// Number of lines.
    pub limit: Option<u64>,
    /// Stop (at a line boundary) before the output exceeds this many bytes.
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextInfo {
    /// Absolute, normalised path.
    pub path: String,
    /// Number of pieces when the content is split at `\n` (a file ending
    /// in a newline counts one more, empty, piece).
    pub total_lines: u64,
    pub file_size: u64,
    /// `max_bytes` cut the output short.
    pub truncated: bool,
    /// An offset or limit was given.
    pub range_applied: bool,
}

/// Rough content type of a file, from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    Text,
    Binary,
    /// An image; the string is its MIME type.
    Image(&'static str),
    Audio(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub path: String,
    pub meta: Metadata,
    pub kind: ContentKind,
}

/// An open file for streaming out (reads, downloads).
pub struct FileReader {
    file: File,
    /// Absolute, normalised path.
    pub path: String,
    /// Metadata at open time (`size` is 0 for device files of unknown length).
    pub meta: Metadata,
}

impl FileReader {
    /// Read up to `buf.len()` bytes; 0 = end of file.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        crate::io::coop().await;
        self.file.read(buf).await
    }

    pub async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Error> {
        self.file.seek(pos).await
    }

    pub async fn close(self) -> Result<(), Error> {
        self.file.close().await
    }
}

#[async_trait(?Send)]
impl ByteSource for FileReader {
    async fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        Ok(FileReader::read(self, buf).await?)
    }
}

/// A streaming sink for an upload. Data goes to a temporary file next to
/// the destination; [`commit`](Self::commit) atomically replaces the
/// destination. Dropping the writer without committing leaves the
/// destination untouched.
pub struct FileWriter {
    vfs: Rc<Vfs>,
    file: Option<File>,
    /// Absolute path of the destination.
    pub path: String,
    tmp: Option<String>,
    written: u64,
}

impl FileWriter {
    pub async fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        crate::io::coop().await;
        match &self.file {
            Some(f) => {
                f.write_all(data).await?;
                self.written += data.len() as u64;
                Ok(())
            }
            None => Err(Error::BadHandle),
        }
    }

    /// Bytes written so far.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Finish the upload: close the file and move it into place.
    pub async fn commit(mut self) -> Result<(), Error> {
        let file = self.file.take().ok_or(Error::BadHandle)?;
        if let Err(e) = file.close().await {
            if let Some(tmp) = &self.tmp {
                let _ = self.vfs.remove(tmp).await;
            }
            return Err(e);
        }
        if let Some(tmp) = self.tmp.take() {
            if let Err(e) = self.vfs.rename(&tmp, &self.path).await {
                let _ = self.vfs.remove(&tmp).await;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Give up: remove the temporary file.
    pub async fn abort(mut self) {
        if let Some(f) = self.file.take() {
            let _ = f.close().await;
        }
        if let Some(tmp) = self.tmp.take() {
            let _ = self.vfs.remove(&tmp).await;
        }
    }
}

#[async_trait(?Send)]
impl ByteSink for FileWriter {
    async fn write_all(&mut self, data: &[u8]) -> IoResult<()> {
        Ok(FileWriter::write(self, data).await?)
    }
}

/// A directory being listed.
pub struct DirListing {
    dir: vfs::Dir,
    /// Absolute, normalised path of the directory.
    pub path: String,
}

impl DirListing {
    /// Next entry (name and metadata), or `None` at the end. The order is
    /// the backend's; sort on the caller's side if needed.
    pub async fn next(&mut self) -> Result<Option<DirEntry>, Error> {
        crate::io::coop().await;
        self.dir.next().await
    }
}

/// One persistent shell session. Cheap to clone (all clones are the same session).
#[derive(Clone)]
pub struct Session {
    core: Rc<Core>,
    st: Rc<RefCell<ShellState>>,
    fg: Rc<Mutex<NoopRawMutex, ()>>,
    home: Rc<str>,
}

enum Event {
    Chunk(bool),
    Done(i32),
    Soft,
    Hard,
    Cancel,
}

impl Session {
    pub fn new(vfs: Rc<Vfs>, env: Rc<dyn ShellEnv>, config: SessionConfig) -> Session {
        let home = path::normalize(&config.home);
        let st = ShellState::new(&home, &env.hostname());
        Session {
            core: Rc::new(Core {
                vfs,
                env,
                externals: RefCell::new(Vec::new()),
                limits: config.limits,
                jobs: JobSet::new(),
                terminals_dir: path::normalize(&config.terminals_dir),
                boot: Instant::now(),
            }),
            st: Rc::new(RefCell::new(st)),
            fg: Rc::new(Mutex::new(())),
            home: Rc::from(home.as_str()),
        }
    }

    pub fn vfs(&self) -> &Rc<Vfs> {
        &self.core.vfs
    }

    /// Add a command provided by the embedder (replaces one of the same name).
    pub fn register_command(&self, cmd: Rc<dyn ExternalCommand>) {
        let mut ext = self.core.externals.borrow_mut();
        ext.retain(|e| e.name() != cmd.name());
        ext.push(cmd);
    }

    /// Set a persistent exported variable (e.g. `SAND_AGENT=1`).
    pub fn set_env(&self, name: &str, value: &str) {
        self.st.borrow_mut().vars_mut().insert(
            name.to_string(),
            Var {
                value: Rc::from(value),
                exported: true,
            },
        );
    }

    /// The session's current working directory.
    pub fn cwd(&self) -> String {
        self.st.borrow().cwd.clone()
    }

    /// Resolve a path against the session's working directory.
    pub fn resolve(&self, p: &str) -> String {
        path::resolve(&self.st.borrow().cwd, p)
    }

    /// Drive the background jobs. Run this in a task of its own for as long
    /// as the session lives; jobs also make progress while an `exec` call is
    /// being awaited, but not otherwise.
    pub async fn run_background(&self) -> core::convert::Infallible {
        self.core.jobs.drive().await
    }

    fn set_cwd(&self, abs: &str) {
        let mut st = self.st.borrow_mut();
        if st.cwd != abs {
            let old = core::mem::replace(&mut st.cwd, abs.to_string());
            st.set("OLDPWD", old);
            st.set("PWD", abs.to_string());
        }
    }

    /// Run a command in the foreground, streaming its output to `sink`.
    ///
    /// Foreground commands of one session run one at a time (a second call
    /// waits). The call can be cancelled through `req.cancel`, by the
    /// timeouts, or simply by dropping the returned future; in all cases the
    /// command stops at its next await point and its open files are released.
    pub async fn exec(&self, req: ExecRequest<'_>, sink: &mut dyn OutputSink) -> ExecResult {
        let started = Instant::now();
        let finish = |outcome: ExecOutcome, cwd_missing: bool, trunc: (bool, bool)| ExecResult {
            outcome,
            cwd: self.cwd(),
            cwd_missing,
            stdout_truncated: trunc.0,
            stderr_truncated: trunc.1,
            elapsed: Instant::now().duration_since(started),
        };
        // One foreground command at a time; a cancel also ends the wait.
        let _fg = {
            let lock = self.fg.lock();
            match req.cancel {
                Some(c) => match embassy_futures::select::select(lock, c.cancelled()).await {
                    embassy_futures::select::Either::First(g) => g,
                    embassy_futures::select::Either::Second(()) => {
                        return finish(
                            ExecOutcome::Aborted(AbortReason::Cancelled),
                            false,
                            (false, false),
                        );
                    }
                },
                None => lock.await,
            }
        };
        let mut cwd_missing = false;
        if let Some(cwd) = req.cwd.filter(|c| !c.is_empty()) {
            let abs = self.resolve(cwd);
            if self.core.vfs.stat(&abs).await.is_ok_and(|m| m.is_dir()) {
                self.set_cwd(&abs);
            } else {
                cwd_missing = true;
                let home = self.home.to_string();
                let fallback = if self.core.vfs.stat(&home).await.is_ok_and(|m| m.is_dir()) {
                    home
                } else {
                    "/".to_string()
                };
                sink.stderr(
                    format!(
                        "working directory {cwd} does not exist on this machine; running in {fallback} instead\n"
                    )
                    .as_bytes(),
                )
                .await;
                self.set_cwd(&fallback);
            }
        } else if !self
            .core
            .vfs
            .stat(&self.cwd())
            .await
            .is_ok_and(|m| m.is_dir())
        {
            // The current directory was removed meanwhile.
            self.set_cwd("/");
        }
        let script = match parse::parse(req.command) {
            Ok(s) => s,
            Err(e) => {
                sink.stderr(format!("sh: {e}\n").as_bytes()).await;
                self.st.borrow_mut().status = 2;
                return finish(ExecOutcome::Exited(2), cwd_missing, (false, false));
            }
        };
        // Per-command environment.
        let mut saved_env: Vec<(String, Option<Var>)> = Vec::new();
        {
            let mut st = self.st.borrow_mut();
            for (k, v) in req.env {
                let old = st.vars_mut().insert(
                    k.to_string(),
                    Var {
                        value: Rc::from(*v),
                        exported: true,
                    },
                );
                saved_env.push((k.to_string(), old));
            }
        }
        let chan = Rc::new(OutChan::new(self.core.limits.chunk));
        let io = Io {
            stdin: match req.stdin {
                Some(d) => Stream::bytes(d.to_vec()),
                None => Stream::Null,
            },
            stdout: Stream::Out(chan.clone(), false),
            stderr: Stream::Out(chan.clone(), true),
        };
        let interp = Interp::new(self.core.clone(), self.st.clone());
        let mut fut: LocalFut<'static, i32> = Box::pin(async move {
            let s = interp.run_toplevel(&script, &io).await;
            let s = interp.top_status(s);
            interp.set_status(s);
            drop(io);
            s
        });
        let mut soft = req.timeout.map(|d| Timer::at(started + d));
        let mut hard = req.hard_timeout.map(|d| Timer::at(started + d));
        let mut buf: Vec<u8> = Vec::new();
        let (mut out_left, mut err_left) = (
            req.max_stdout.unwrap_or(u64::MAX),
            req.max_stderr.unwrap_or(u64::MAX),
        );
        let mut trunc = (false, false);
        let mut drive = self.core.jobs.drive();
        let event = loop {
            let ev = poll_fn(|cx| {
                // Cancellation and timeouts first: a command that produces
                // output without pause must not starve them.
                if let Some(c) = req.cancel {
                    if c.poll_cancelled(cx) {
                        return Poll::Ready(Event::Cancel);
                    }
                }
                if let Some(t) = hard.as_mut() {
                    if Pin::new(t).poll(cx).is_ready() {
                        return Poll::Ready(Event::Hard);
                    }
                }
                if let Some(t) = soft.as_mut() {
                    if Pin::new(t).poll(cx).is_ready() {
                        return Poll::Ready(Event::Soft);
                    }
                }
                if let Some(e) = chan.try_take(&mut buf) {
                    return Poll::Ready(Event::Chunk(e));
                }
                if let Poll::Ready(s) = fut.as_mut().poll(cx) {
                    return Poll::Ready(Event::Done(s));
                }
                if let Some(e) = chan.try_take(&mut buf) {
                    return Poll::Ready(Event::Chunk(e));
                }
                let _ = Pin::new(&mut drive).poll(cx);
                chan.set_reader(cx.waker());
                Poll::Pending
            })
            .await;
            match ev {
                Event::Chunk(is_err) => {
                    let (left, flag) = if is_err {
                        (&mut err_left, &mut trunc.1)
                    } else {
                        (&mut out_left, &mut trunc.0)
                    };
                    let n = (buf.len() as u64).min(*left) as usize;
                    if n < buf.len() {
                        *flag = true;
                    }
                    *left -= n as u64;
                    if n > 0 {
                        if is_err {
                            sink.stderr(&buf[..n]).await;
                        } else {
                            sink.stdout(&buf[..n]).await;
                        }
                    }
                    // The sink may never wait (or the output is being
                    // dropped): let other tasks run between chunks.
                    embassy_futures::yield_now().await;
                }
                other => break other,
            }
        };
        drop(drive);
        let restore_env = |st: &mut ShellState| {
            for (k, old) in saved_env.iter().rev() {
                match old {
                    Some(v) => {
                        st.vars_mut().insert(k.clone(), v.clone());
                    }
                    None => {
                        st.vars_mut().remove(k);
                    }
                }
            }
        };
        let outcome = match event {
            Event::Done(s) => {
                // The command is done: deliver what is still buffered.
                while let Some(is_err) = chan.try_take(&mut buf) {
                    let (left, flag) = if is_err {
                        (&mut err_left, &mut trunc.1)
                    } else {
                        (&mut out_left, &mut trunc.0)
                    };
                    let n = (buf.len() as u64).min(*left) as usize;
                    if n < buf.len() {
                        *flag = true;
                    }
                    *left -= n as u64;
                    if n > 0 {
                        if is_err {
                            sink.stderr(&buf[..n]).await;
                        } else {
                            sink.stdout(&buf[..n]).await;
                        }
                    }
                }
                ExecOutcome::Exited(s)
            }
            Event::Soft if req.on_timeout == OnTimeout::Background => {
                // Keep the command running as a background job.
                let job =
                    self.core
                        .jobs
                        .new_job(req.command, &self.cwd(), &self.core.terminals_dir);
                let log = open_job_log(&self.core, &job).await;
                if let Some(is_err) = chan.try_take(&mut buf) {
                    if is_err {
                        sink.stderr(&buf).await;
                    } else {
                        sink.stdout(&buf).await;
                    }
                }
                match log {
                    Some(f) => chan.redirect_to_file(f, self.core.limits.job_log_max),
                    None => chan.discard(),
                }
                // The hard timeout goes with the job: it is killed when that expires.
                if let Some(deadline) = hard.take() {
                    let token = job.cancel.clone();
                    let watched = job.clone();
                    self.core.jobs.add(Box::pin(async move {
                        if let embassy_futures::select::Either::First(()) =
                            embassy_futures::select::select(deadline, watched.wait()).await
                        {
                            token.cancel();
                        }
                    }));
                }
                adopt_job(&self.core, job.clone(), fut);
                self.st.borrow_mut().last_bg = job.id;
                // The job keeps the per-command environment; it is restored
                // for the session only when no job shares the state... which
                // it does, so restore now and accept the difference.
                restore_env(&mut self.st.borrow_mut());
                return finish(
                    ExecOutcome::Backgrounded(job_info(&job)),
                    cwd_missing,
                    trunc,
                );
            }
            Event::Soft | Event::Hard => {
                drop(fut);
                self.st.borrow_mut().status = 124;
                ExecOutcome::Aborted(AbortReason::Timeout)
            }
            Event::Cancel => {
                drop(fut);
                self.st.borrow_mut().status = 130;
                ExecOutcome::Aborted(AbortReason::Cancelled)
            }
            Event::Chunk(_) => ExecOutcome::Exited(0),
        };
        restore_env(&mut self.st.borrow_mut());
        // An aborted command may have left loop/function bookkeeping behind.
        {
            let mut st = self.st.borrow_mut();
            st.loop_depth = 0;
            st.locals.clear();
        }
        finish(outcome, cwd_missing, trunc)
    }

    /// Start a detached command (a background shell). It runs with a copy
    /// of the session's state; its output goes to [`JobInfo::log_path`].
    /// Errors (syntax error, missing directory, too many jobs) are returned
    /// as text for the caller to report.
    pub async fn spawn(&self, command: &str, cwd: Option<&str>) -> Result<JobInfo, String> {
        let script = parse::parse(command).map_err(|e| format!("sh: {e}"))?;
        if self.core.jobs.running_count() >= self.core.limits.max_jobs {
            return Err(format!(
                "too many background jobs running ({}); stop one with `kill`",
                self.core.limits.max_jobs
            ));
        }
        let mut st = self.st.borrow().clone();
        if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
            let abs = path::resolve(&st.cwd, cwd);
            if !self.core.vfs.stat(&abs).await.is_ok_and(|m| m.is_dir()) {
                return Err(format!(
                    "working directory {cwd} does not exist on this machine"
                ));
            }
            st.set("PWD", abs.clone());
            st.cwd = abs;
        }
        st.loop_depth = 0;
        st.locals.clear();
        let job = self
            .core
            .jobs
            .new_job(command, &st.cwd, &self.core.terminals_dir);
        let io = start_job_log(&self.core, &job).await;
        let interp = Interp::new(self.core.clone(), Rc::new(RefCell::new(st)));
        let fut: LocalFut<'static, i32> = Box::pin(async move {
            let s = interp.run_toplevel(&script, &io).await;
            drop(io);
            s
        });
        adopt_job(&self.core, job.clone(), fut);
        self.st.borrow_mut().last_bg = job.id;
        Ok(job_info(&job))
    }

    /// All known background jobs (running ones and a short history).
    pub fn jobs(&self) -> Vec<JobInfo> {
        self.core.jobs.all.borrow().iter().map(job_info).collect()
    }

    pub fn job(&self, id: u32) -> Option<JobInfo> {
        self.core.jobs.find(id).map(|j| job_info(&j))
    }

    /// Stop a background job. Returns `false` if it is not running.
    pub fn kill(&self, id: u32) -> bool {
        match self.core.jobs.find(id) {
            Some(j) if j.state.get() == JobState::Running => {
                j.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// Wait until a background job has ended.
    pub async fn wait_job(&self, id: u32) -> Option<JobState> {
        let job = self.core.jobs.find(id)?;
        Some(job.wait().await)
    }

    // ---- files -----------------------------------------------------------

    pub async fn stat(&self, p: &str) -> Result<(String, Metadata), Error> {
        let abs = self.resolve(p);
        let m = self.core.vfs.stat(&abs).await?;
        Ok((abs, m))
    }

    /// Open a file for streaming out (also the download source).
    pub async fn open_read(&self, p: &str) -> Result<FileReader, Error> {
        let abs = self.resolve(p);
        let meta = self.core.vfs.stat(&abs).await?;
        if meta.is_dir() {
            return Err(Error::IsDir);
        }
        let file = self.core.vfs.open(&abs, OpenFlags::READ).await?;
        Ok(FileReader {
            file,
            path: abs,
            meta,
        })
    }

    /// Alias of [`open_read`](Self::open_read) for download requests.
    pub async fn open_for_download(&self, p: &str) -> Result<FileReader, Error> {
        self.open_read(p).await
    }

    /// Stream `len` bytes (or everything) starting at `offset` into `sink`.
    /// Returns the number of bytes delivered.
    pub async fn read_file(
        &self,
        p: &str,
        offset: u64,
        len: Option<u64>,
        sink: &mut dyn ByteSink,
    ) -> Result<u64, Error> {
        let mut r = self.open_read(p).await?;
        let mut buf = alloc::vec![0u8; 512];
        if offset > 0 && r.seek(SeekFrom::Start(offset)).await.is_err() {
            // Not seekable: read and discard.
            let mut skip = offset;
            while skip > 0 {
                let want = skip.min(buf.len() as u64) as usize;
                let n = r.read(&mut buf[..want]).await?;
                if n == 0 {
                    break;
                }
                skip -= n as u64;
            }
        }
        let mut left = len.unwrap_or(u64::MAX);
        let mut total = 0u64;
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let n = r.read(&mut buf[..want]).await?;
            if n == 0 {
                break;
            }
            sink.write_all(&buf[..n]).await.map_err(io_to_fs)?;
            left -= n as u64;
            total += n as u64;
        }
        r.close().await?;
        Ok(total)
    }

    /// Look at a file's first bytes to tell text, images, audio and other
    /// binary data apart.
    pub async fn probe(&self, p: &str) -> Result<Probe, Error> {
        let abs = self.resolve(p);
        let meta = self.core.vfs.stat(&abs).await?;
        if meta.is_dir() {
            return Err(Error::IsDir);
        }
        let kind = if abs.ends_with(".png") {
            // Also covers /dev/screen.png without touching the device.
            ContentKind::Image("image/png")
        } else if abs.ends_with(".bmp") {
            ContentKind::Image("image/bmp")
        } else if abs.ends_with(".wav") {
            ContentKind::Audio("audio/wav")
        } else if meta.kind == FileType::Device && !abs.starts_with("/proc/") {
            ContentKind::Binary
        } else {
            let f = self.core.vfs.open(&abs, OpenFlags::READ).await?;
            let mut head = [0u8; 256];
            let n = f.read_full(&mut head).await?;
            let _ = f.close().await;
            sniff(&head[..n])
        };
        Ok(Probe {
            path: abs,
            meta,
            kind,
        })
    }

    /// Stream a range of lines of a text file into `sink`, with the
    /// semantics of the protocol's `Read` request (see [`TextRange`],
    /// [`TextInfo`]). The file is read twice (once to count lines and check
    /// that it is text), never held in memory.
    pub async fn read_text(
        &self,
        p: &str,
        range: TextRange,
        sink: &mut dyn ByteSink,
    ) -> Result<TextInfo, ReadError> {
        let abs = self.resolve(p);
        let meta = match self.core.vfs.stat(&abs).await {
            Ok(m) => m,
            Err(Error::NotFound) | Err(Error::NotDir) => return Err(ReadError::NotFound),
            Err(e) => return Err(ReadError::Io(e)),
        };
        if meta.is_dir() {
            return Err(ReadError::Invalid("Path is a directory, not a file"));
        }
        if meta.kind == FileType::Device && !abs.starts_with("/proc/") {
            return Err(ReadError::Invalid("File content is binary data, not text"));
        }
        let f = self
            .core
            .vfs
            .open(&abs, OpenFlags::READ)
            .await
            .map_err(ReadError::Io)?;
        // Pass 1: count lines, check for binary content.
        let mut buf = alloc::vec![0u8; 512];
        let mut newlines = 0u64;
        let mut size = 0u64;
        let mut utf8_carry = 0usize; // continuation bytes still expected
        loop {
            crate::io::coop().await;
            let n = f.read(&mut buf).await.map_err(ReadError::Io)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            for &b in &buf[..n] {
                if b == 0 {
                    let _ = f.close().await;
                    return Err(ReadError::Invalid("File content is binary data, not text"));
                }
                if b == b'\n' {
                    newlines += 1;
                }
                // A light UTF-8 structure check (enough to reject binary data).
                if utf8_carry > 0 {
                    if b & 0xC0 != 0x80 {
                        let _ = f.close().await;
                        return Err(ReadError::Invalid("File content is binary data, not text"));
                    }
                    utf8_carry -= 1;
                } else if b >= 0x80 {
                    utf8_carry = match b {
                        0xC2..=0xDF => 1,
                        0xE0..=0xEF => 2,
                        0xF0..=0xF4 => 3,
                        _ => {
                            let _ = f.close().await;
                            return Err(ReadError::Invalid(
                                "File content is binary data, not text",
                            ));
                        }
                    };
                }
            }
        }
        let total_lines = newlines + 1;
        let range_applied = range.offset.is_some() || range.limit.is_some();
        // First line to deliver, 1-based.
        let first = match range.offset {
            None | Some(0) => 1,
            Some(o) if o > 0 => o as u64,
            Some(o) => (total_lines as i64 + o + 1).max(1) as u64,
        };
        let last = match range.limit {
            Some(l) => first.saturating_add(l).saturating_sub(1),
            None => u64::MAX,
        };
        // Pass 2: deliver the range.
        let mut truncated = false;
        if first <= total_lines && last >= first {
            let seekable = f.seek(SeekFrom::Start(0)).await.is_ok();
            let f = if seekable {
                f
            } else {
                // A /proc snapshot: open it again.
                let _ = f.close().await;
                self.core
                    .vfs
                    .open(&abs, OpenFlags::READ)
                    .await
                    .map_err(ReadError::Io)?
            };
            let mut line_no = 1u64;
            let mut sent = 0u64;
            // The current line is collected so that max_bytes cuts at a boundary.
            let mut line: Vec<u8> = Vec::new();
            let max = range.max_bytes.unwrap_or(u64::MAX);
            'outer: loop {
                crate::io::coop().await;
                let n = f.read(&mut buf).await.map_err(ReadError::Io)?;
                let eof = n == 0;
                let mut i = 0;
                while i < n || (eof && !line.is_empty()) {
                    let (end, has_nl) = if eof {
                        (i, false)
                    } else {
                        match buf[i..n].iter().position(|&b| b == b'\n') {
                            Some(k) => (i + k, true),
                            None => (n, false),
                        }
                    };
                    if line_no >= first && line_no <= last {
                        line.extend_from_slice(&buf[i..end]);
                        // Very long lines are flushed in pieces.
                        if !has_nl && !eof && line.len() >= 1024 {
                            if sent + line.len() as u64 > max {
                                truncated = true;
                                break 'outer;
                            }
                            sink.write_all(&line)
                                .await
                                .map_err(|e| ReadError::Io(io_to_fs(e)))?;
                            sent += line.len() as u64;
                            line.clear();
                        }
                    }
                    if has_nl || eof {
                        if line_no >= first && line_no <= last {
                            // Lines are joined by newlines: none after the
                            // last line of the range.
                            let keep_nl = has_nl && line_no < last;
                            if keep_nl {
                                line.push(b'\n');
                            }
                            if sent + line.len() as u64 > max {
                                truncated = true;
                                break 'outer;
                            }
                            sink.write_all(&line)
                                .await
                                .map_err(|e| ReadError::Io(io_to_fs(e)))?;
                            sent += line.len() as u64;
                            line.clear();
                        }
                        line_no += 1;
                        if line_no > last {
                            break 'outer;
                        }
                    }
                    i = if has_nl { end + 1 } else { end };
                    if eof {
                        break;
                    }
                }
                if eof {
                    break;
                }
            }
            let _ = f.close().await;
        } else {
            let _ = f.close().await;
        }
        Ok(TextInfo {
            path: abs,
            total_lines,
            file_size: size,
            truncated,
            range_applied,
        })
    }

    /// List a directory as a stream of entries with metadata.
    pub async fn list_dir(&self, p: &str) -> Result<DirListing, Error> {
        let abs = self.resolve(p);
        let dir = self.core.vfs.read_dir(&abs).await?;
        Ok(DirListing { dir, path: abs })
    }

    /// Open a streaming sink for an upload to `p`. Missing parent
    /// directories are created. Device files are written directly (an
    /// upload to `/dev/speaker` plays); everything else goes through a
    /// temporary file and an atomic rename on [`FileWriter::commit`].
    pub async fn write_file(&self, p: &str) -> Result<FileWriter, Error> {
        let abs = self.resolve(p);
        let vfs = self.core.vfs.clone();
        let existing = vfs.stat(&abs).await;
        if existing.as_ref().is_ok_and(|m| m.is_dir()) {
            return Err(Error::IsDir);
        }
        let direct = existing.as_ref().is_ok_and(|m| m.kind == FileType::Device);
        let parent = path::parent(&abs);
        if !direct {
            vfs.mkdir_all(parent).await?;
        }
        let name = path::basename(&abs);
        let tmp = if direct || name.len() > 240 {
            None
        } else {
            Some(path::join(parent, &format!(".{name}.upload~")))
        };
        let target = tmp.as_deref().unwrap_or(&abs);
        let flags = if direct {
            OpenFlags::WRITE
        } else {
            OpenFlags::CREATE_TRUNC
        };
        let file = vfs.open(target, flags).await?;
        Ok(FileWriter {
            vfs,
            file: Some(file),
            path: abs,
            tmp,
            written: 0,
        })
    }
}

fn io_to_fs(e: IoError) -> Error {
    match e {
        IoError::Fs(e) => e,
        IoError::BrokenPipe => Error::Io,
    }
}

fn job_info(j: &Rc<crate::interp::Job>) -> JobInfo {
    let end = j.ended.get().unwrap_or_else(Instant::now);
    JobInfo {
        id: j.id,
        command: j.command.clone(),
        cwd: j.cwd.clone(),
        log_path: j.log_path.clone(),
        state: j.state.get(),
        running_for: end.duration_since(j.started),
    }
}

/// Classify content by its first bytes.
pub fn sniff(head: &[u8]) -> ContentKind {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        ContentKind::Image("image/png")
    } else if head.starts_with(b"\xff\xd8\xff") {
        ContentKind::Image("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        ContentKind::Image("image/gif")
    } else if head.starts_with(b"BM") && head.len() > 14 && head[6..10] == [0, 0, 0, 0] {
        ContentKind::Image("image/bmp")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        ContentKind::Audio("audio/wav")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        ContentKind::Image("image/webp")
    } else if head.contains(&0)
        || core::str::from_utf8(head).is_err_and(|e| e.error_len().is_some())
    {
        ContentKind::Binary
    } else {
        ContentKind::Text
    }
}
