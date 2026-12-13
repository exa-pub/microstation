//! The interpreter: shell state, execution of the syntax tree, pipelines as
//! cooperating futures, redirections, functions and background jobs.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::future::{poll_fn, Future};
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

use embassy_time::Instant;
use vfs::{path, File, OpenFlags, SeekFrom, Vfs};

use super::ast::*;
use super::builtins;
use super::env::{ExternalCommand, ShellEnv};
use super::glob;
use super::io::{coop, pipe, Io, OutChan, Stream};

pub(crate) type LocalFut<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Non-local control flow of the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ctl {
    Break(u32),
    Continue(u32),
    Return(i32),
    Exit(i32),
}

pub(crate) type Res = Result<i32, Ctl>;

/// Resource limits of the shell. All buffers are allocated on demand.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Buffer of a pipe between two pipeline stages, bytes.
    pub pipe_buf: usize,
    /// Largest stdout/stderr chunk handed to the output sink, bytes.
    pub chunk: usize,
    /// Maximum output of a command substitution `$(...)`, bytes.
    pub capture_max: usize,
    /// Longest line handled in one piece by line-oriented commands, bytes.
    pub max_line: usize,
    /// Maximum input of commands that must hold their input in RAM
    /// (`sort`, `tail` on a pipe, `tac`), bytes.
    pub sort_max: usize,
    /// Maximum size of a background job's output file, bytes.
    pub job_log_max: usize,
    /// Maximum number of running background jobs.
    pub max_jobs: usize,
    /// Maximum number of results of one glob expansion.
    pub glob_max: usize,
    /// Maximum number of stages of one pipeline (each stage costs a few KB).
    pub max_pipeline: usize,
    /// Maximum size of one variable value and of one expanded word, bytes.
    pub var_max: usize,
    /// Maximum dynamic nesting of commands (compound commands, function
    /// calls, `eval`, `source`, command substitutions). This bounds the
    /// stack a running command needs: roughly 1 KB per level on a 32-bit
    /// target on top of a base of a few KB (see the README).
    pub max_depth: u32,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            pipe_buf: 1024,
            chunk: 1024,
            capture_max: 64 * 1024,
            max_line: 8 * 1024,
            sort_max: 256 * 1024,
            job_log_max: 64 * 1024,
            max_jobs: 8,
            glob_max: 2000,
            max_pipeline: 8,
            var_max: 64 * 1024,
            max_depth: 32,
        }
    }
}

/// A token to cancel a running command from another task.
#[derive(Clone, Default)]
pub struct CancelToken(Rc<CancelInner>);

#[derive(Default)]
struct CancelInner {
    flag: Cell<bool>,
    wakers: RefCell<Vec<Waker>>,
}

impl CancelToken {
    pub fn new() -> CancelToken {
        CancelToken::default()
    }

    pub fn cancel(&self) {
        self.0.flag.set(true);
        for w in self.0.wakers.borrow_mut().drain(..) {
            w.wake();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.flag.get()
    }

    /// Poll-style check that registers the waker: true once cancelled.
    pub(crate) fn poll_cancelled(&self, cx: &mut Context<'_>) -> bool {
        if self.0.flag.get() {
            return true;
        }
        let mut w = self.0.wakers.borrow_mut();
        if !w.iter().any(|x| x.will_wake(cx.waker())) {
            w.push(cx.waker().clone());
        }
        false
    }

    /// Completes once [`cancel`](Self::cancel) has been called.
    pub async fn cancelled(&self) {
        poll_fn(|cx| {
            if self.0.flag.get() {
                Poll::Ready(())
            } else {
                let mut w = self.0.wakers.borrow_mut();
                if !w.iter().any(|x| x.will_wake(cx.waker())) {
                    w.push(cx.waker().clone());
                }
                Poll::Pending
            }
        })
        .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Running,
    Exited(i32),
    Killed,
}

/// A background job.
pub(crate) struct Job {
    pub id: u32,
    pub command: String,
    pub cwd: String,
    pub log_path: String,
    pub state: Cell<JobState>,
    pub cancel: CancelToken,
    pub started: Instant,
    pub ended: Cell<Option<Instant>>,
    waiters: RefCell<Vec<Waker>>,
}

impl Job {
    pub(crate) fn finish(&self, st: JobState) {
        self.state.set(st);
        self.ended.set(Some(Instant::now()));
        for w in self.waiters.borrow_mut().drain(..) {
            w.wake();
        }
    }

    /// Wait until the job has ended.
    pub(crate) async fn wait(&self) -> JobState {
        poll_fn(|cx| match self.state.get() {
            JobState::Running => {
                let mut w = self.waiters.borrow_mut();
                if !w.iter().any(|x| x.will_wake(cx.waker())) {
                    w.push(cx.waker().clone());
                }
                Poll::Pending
            }
            s => Poll::Ready(s),
        })
        .await
    }
}

/// The set of background jobs and the futures that run them. Whoever calls
/// [`JobSet::poll_jobs`] drives all of them.
pub(crate) struct JobSet {
    pub all: RefCell<Vec<Rc<Job>>>,
    queue: RefCell<Vec<LocalFut<'static, ()>>>,
    running: RefCell<Vec<LocalFut<'static, ()>>>,
    drivers: RefCell<Vec<Waker>>,
    next_id: Cell<u32>,
    polling: Cell<bool>,
    /// Output files of jobs that dropped out of the history.
    stale_logs: RefCell<Vec<String>>,
}

/// Finished jobs remembered (with their output files) per session.
const JOB_HISTORY: usize = 8;

impl JobSet {
    pub(crate) fn new() -> JobSet {
        JobSet {
            all: RefCell::new(Vec::new()),
            queue: RefCell::new(Vec::new()),
            running: RefCell::new(Vec::new()),
            drivers: RefCell::new(Vec::new()),
            next_id: Cell::new(1000),
            polling: Cell::new(false),
            stale_logs: RefCell::new(Vec::new()),
        }
    }

    fn wake_drivers(&self) {
        for w in self.drivers.borrow_mut().drain(..) {
            w.wake();
        }
    }

    pub(crate) fn running_count(&self) -> usize {
        self.all
            .borrow()
            .iter()
            .filter(|j| j.state.get() == JobState::Running)
            .count()
    }

    pub(crate) fn find(&self, id: u32) -> Option<Rc<Job>> {
        self.all.borrow().iter().find(|j| j.id == id).cloned()
    }

    /// Create a job record. Finished jobs beyond a small history are forgotten.
    pub(crate) fn new_job(&self, command: &str, cwd: &str, dir: &str) -> Rc<Job> {
        let id = self.next_id.get();
        self.next_id.set(if id >= 999_999 { 1000 } else { id + 1 });
        let job = Rc::new(Job {
            id,
            command: command.to_string(),
            cwd: cwd.to_string(),
            log_path: format!("{dir}/{id}.txt"),
            state: Cell::new(JobState::Running),
            cancel: CancelToken::new(),
            started: Instant::now(),
            ended: Cell::new(None),
            waiters: RefCell::new(Vec::new()),
        });
        let mut all = self.all.borrow_mut();
        // Keep a short history of finished jobs; the output files of
        // forgotten ones are removed when the next job starts.
        loop {
            let finished = all
                .iter()
                .filter(|j| j.state.get() != JobState::Running)
                .count();
            if finished <= JOB_HISTORY {
                break;
            }
            match all.iter().position(|j| j.state.get() != JobState::Running) {
                Some(i) => {
                    let old = all.remove(i);
                    self.stale_logs.borrow_mut().push(old.log_path.clone());
                }
                None => break,
            }
        }
        all.push(job.clone());
        job
    }

    pub(crate) fn take_stale_logs(&self) -> Vec<String> {
        core::mem::take(&mut *self.stale_logs.borrow_mut())
    }

    pub(crate) fn add(&self, fut: LocalFut<'static, ()>) {
        self.queue.borrow_mut().push(fut);
        self.wake_drivers();
    }

    /// Poll every job once (and newly queued ones until the queue is empty).
    pub(crate) fn poll_jobs(&self, cx: &mut Context<'_>) {
        {
            let mut d = self.drivers.borrow_mut();
            if !d.iter().any(|w| w.will_wake(cx.waker())) {
                d.push(cx.waker().clone());
            }
        }
        if self.polling.replace(true) {
            return;
        }
        let mut running = core::mem::take(&mut *self.running.borrow_mut());
        let mut first = 0;
        loop {
            let mut i = first;
            while i < running.len() {
                if running[i].as_mut().poll(cx).is_ready() {
                    drop(running.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            let mut q = self.queue.borrow_mut();
            if q.is_empty() {
                break;
            }
            first = running.len();
            running.append(&mut q);
        }
        *self.running.borrow_mut() = running;
        self.polling.set(false);
    }

    /// A future that drives the jobs forever.
    pub(crate) fn drive(&self) -> Drive<'_> {
        Drive(self)
    }
}

pub(crate) struct Drive<'a>(&'a JobSet);

impl Future for Drive<'_> {
    type Output = core::convert::Infallible;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.poll_jobs(cx);
        Poll::Pending
    }
}

impl Drop for Drive<'_> {
    fn drop(&mut self) {
        // Jobs may have registered this driver's waker in their timers and
        // pipes; let the remaining drivers re-poll them.
        self.0.wake_drivers();
    }
}

/// Wait for all futures; completed ones are not polled again.
pub(crate) async fn join_all(mut futs: Vec<LocalFut<'_, i32>>) -> Vec<i32> {
    let mut out: Vec<Option<i32>> = alloc::vec![None; futs.len()];
    poll_fn(|cx| {
        let mut pending = false;
        for (i, f) in futs.iter_mut().enumerate() {
            if out[i].is_none() {
                match f.as_mut().poll(cx) {
                    Poll::Ready(v) => out[i] = Some(v),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    out.into_iter().map(|v| v.unwrap_or(0)).collect()
}

/// Shared, immutable-ish context of a session.
pub(crate) struct Core {
    pub vfs: Rc<Vfs>,
    pub env: Rc<dyn ShellEnv>,
    pub externals: RefCell<Vec<Rc<dyn ExternalCommand>>>,
    pub limits: Limits,
    pub jobs: JobSet,
    /// Directory for the output files of background jobs.
    pub terminals_dir: String,
    pub boot: Instant,
}

#[derive(Debug, Clone)]
pub(crate) struct Var {
    /// Shared between shell copies (subshells, background jobs).
    pub value: Rc<str>,
    pub exported: bool,
}

/// Mutable state of a shell (the session's persistent one, or a subshell copy).
#[derive(Clone)]
pub(crate) struct ShellState {
    /// Shared with subshell copies until one of them changes a variable.
    pub vars: Rc<BTreeMap<String, Var>>,
    pub cwd: String,
    pub status: i32,
    pub args: Vec<String>,
    pub arg0: String,
    pub funcs: Rc<BTreeMap<String, Rc<Command>>>,
    pub errexit: bool,
    pub nounset: bool,
    pub xtrace: bool,
    pub pipefail: bool,
    pub last_bg: u32,
    /// Saved values of `local` variables, one frame per function call.
    pub locals: Vec<Vec<(String, Option<Var>)>>,
    pub rng: u32,
    pub loop_depth: u32,
    pub trap_warned: bool,
    /// Status of the last command substitution of the command being expanded.
    pub status_of_subst: Option<i32>,
    /// Nesting of `source`d scripts (where `return` is allowed).
    pub sourced: u32,
    /// A fatal expansion error ended this shell (exit status 127 at top level).
    pub expansion_abort: bool,
}

impl ShellState {
    pub(crate) fn new(home: &str, hostname: &str) -> ShellState {
        let mut st = ShellState {
            vars: Rc::new(BTreeMap::new()),
            cwd: home.to_string(),
            status: 0,
            args: Vec::new(),
            arg0: "sh".to_string(),
            funcs: Rc::new(BTreeMap::new()),
            errexit: false,
            nounset: false,
            xtrace: false,
            pipefail: false,
            last_bg: 0,
            locals: Vec::new(),
            rng: 0x2545_F491,
            loop_depth: 0,
            trap_warned: false,
            status_of_subst: None,
            sourced: 0,
            expansion_abort: false,
        };
        st.vars_mut().insert(
            "IFS".to_string(),
            Var {
                value: Rc::from(" \t\n"),
                exported: false,
            },
        );
        for (k, v) in [
            ("HOME", home),
            ("PWD", home),
            ("PATH", "/bin"),
            ("USER", "root"),
            ("LOGNAME", "root"),
            ("SHELL", "/bin/sh"),
            ("TERM", "dumb"),
            ("LANG", "C.UTF-8"),
            ("HOSTNAME", hostname),
        ] {
            st.vars_mut().insert(
                k.to_string(),
                Var {
                    value: Rc::from(v),
                    exported: true,
                },
            );
        }
        st
    }

    pub(crate) fn vars_mut(&mut self) -> &mut BTreeMap<String, Var> {
        Rc::make_mut(&mut self.vars)
    }

    pub(crate) fn funcs_mut(&mut self) -> &mut BTreeMap<String, Rc<Command>> {
        Rc::make_mut(&mut self.funcs)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(|v| &*v.value)
    }

    pub(crate) fn set(&mut self, name: &str, value: String) {
        // Avoid un-sharing the map when nothing changes.
        if self.vars.get(name).is_some_and(|v| *v.value == *value) {
            return;
        }
        let vars = self.vars_mut();
        match vars.get_mut(name) {
            Some(v) => v.value = Rc::from(value.as_str()),
            None => {
                vars.insert(
                    name.to_string(),
                    Var {
                        value: Rc::from(value.as_str()),
                        exported: false,
                    },
                );
            }
        }
    }

    pub(crate) fn exported(&self) -> Vec<(String, String)> {
        self.vars
            .iter()
            .filter(|(_, v)| v.exported)
            .map(|(k, v)| (k.clone(), v.value.to_string()))
            .collect()
    }
}

struct DepthGuard<'a>(&'a Cell<u32>);
impl Drop for DepthGuard<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// One shell "process": the session's main shell, a subshell, a pipeline
/// stage or a background job. Never hold a `RefCell` borrow of `st` across
/// an await.
pub(crate) struct Interp {
    pub core: Rc<Core>,
    pub st: Rc<RefCell<ShellState>>,
    depth: Cell<u32>,
}

impl Interp {
    pub(crate) fn new(core: Rc<Core>, st: Rc<RefCell<ShellState>>) -> Interp {
        Interp {
            core,
            st,
            depth: Cell::new(0),
        }
    }

    /// Exit status of a top-level shell: 127 if a fatal expansion error ended it.
    pub(crate) fn top_status(&self, s: i32) -> i32 {
        if core::mem::take(&mut self.st.borrow_mut().expansion_abort) {
            127
        } else {
            s
        }
    }

    /// A copy with its own state (subshell semantics).
    pub(crate) fn subshell(&self) -> Interp {
        let st = self.st.borrow().clone();
        Interp {
            core: self.core.clone(),
            st: Rc::new(RefCell::new(st)),
            depth: Cell::new(self.depth.get()),
        }
    }

    pub(crate) fn vfs(&self) -> &Vfs {
        &self.core.vfs
    }

    pub(crate) fn var(&self, name: &str) -> Option<String> {
        self.st.borrow().get(name).map(|s| s.to_string())
    }

    pub(crate) fn set_var(&self, name: &str, value: String) {
        self.st.borrow_mut().set(name, value);
    }

    pub(crate) fn cwd(&self) -> String {
        self.st.borrow().cwd.clone()
    }

    pub(crate) fn status(&self) -> i32 {
        self.st.borrow().status
    }

    pub(crate) fn set_status(&self, s: i32) {
        self.st.borrow_mut().status = s;
    }

    /// Resolve a path argument against the current directory.
    pub(crate) fn path(&self, p: &str) -> String {
        path::resolve(&self.st.borrow().cwd, p)
    }

    /// Print `sh: <msg>` on stderr.
    pub(crate) async fn errmsg(&self, io: &Io, msg: &str) {
        let line = format!("sh: {msg}\n");
        let _ = io.stderr.write_all(line.as_bytes()).await;
    }

    fn enter(&self) -> Option<DepthGuard<'_>> {
        let d = self.depth.get();
        if d >= self.core.limits.max_depth {
            return None;
        }
        self.depth.set(d + 1);
        Some(DepthGuard(&self.depth))
    }

    /// Run a script as the top level of this shell: control flow that
    /// escapes (exit, stray break/return) becomes the status.
    pub(crate) async fn run_toplevel(&self, s: &Script, io: &Io) -> i32 {
        self.st.borrow_mut().expansion_abort = false;
        match self.run_script(s, io, false).await {
            Ok(s) => s,
            Err(Ctl::Exit(s)) | Err(Ctl::Return(s)) => s,
            Err(Ctl::Break(_)) | Err(Ctl::Continue(_)) => self.status(),
        }
    }

    pub(crate) fn run_script<'a>(
        &'a self,
        s: &'a Script,
        io: &'a Io,
        cond: bool,
    ) -> LocalFut<'a, Res> {
        Box::pin(async move {
            let mut status = 0;
            for item in &s.items {
                coop().await;
                if item.background {
                    status = self
                        .spawn_background(item.list.clone(), &item.text, io)
                        .await;
                    self.set_status(status);
                } else {
                    status = self.run_andor(&item.list, io, cond).await?;
                }
            }
            Ok(status)
        })
    }

    async fn run_andor(&self, ao: &AndOr, io: &Io, cond: bool) -> Res {
        let n = ao.rest.len();
        let mut status = self.run_pipeline(&ao.first, io, cond || n > 0).await?;
        for (i, (is_and, p)) in ao.rest.iter().enumerate() {
            if (status == 0) == *is_and {
                status = self.run_pipeline(p, io, cond || i + 1 < n).await?;
            }
        }
        Ok(status)
    }

    async fn run_pipeline(&self, p: &Pipeline, io: &Io, cond: bool) -> Res {
        let mut status = if p.cmds.len() == 1 {
            self.run_command(&p.cmds[0], io, cond || p.negate).await?
        } else {
            let n = p.cmds.len();
            if n > self.core.limits.max_pipeline {
                self.errmsg(
                    io,
                    &format!(
                        "pipeline of {n} commands is too long (limit {}); use a temporary file in /tmp",
                        self.core.limits.max_pipeline
                    ),
                )
                .await;
                self.set_status(2);
                return Ok(2);
            }
            let mut futs: Vec<LocalFut<'_, i32>> = Vec::with_capacity(n);
            let mut prev = None;
            for (i, cmd) in p.cmds.iter().enumerate() {
                let stdin = match prev.take() {
                    Some(r) => Stream::PipeR(Rc::new(r)),
                    None => io.stdin.clone(),
                };
                let stdout = if i + 1 < n {
                    let (r, w) = pipe(self.core.limits.pipe_buf);
                    prev = Some(r);
                    Stream::PipeW(Rc::new(w))
                } else {
                    io.stdout.clone()
                };
                let sio = Io {
                    stdin,
                    stdout,
                    stderr: io.stderr.clone(),
                };
                let sub = self.subshell();
                futs.push(Box::pin(async move {
                    let r = sub.run_command(cmd, &sio, false).await;
                    // Release the pipe ends as soon as the stage is done.
                    drop(sio);
                    match r {
                        Ok(s) | Err(Ctl::Exit(s)) | Err(Ctl::Return(s)) => s,
                        Err(_) => 0,
                    }
                }));
            }
            let statuses = join_all(futs).await;
            let last = statuses.last().copied().unwrap_or(0);
            if self.st.borrow().pipefail {
                statuses
                    .iter()
                    .rev()
                    .copied()
                    .find(|s| *s != 0)
                    .unwrap_or(last)
            } else {
                last
            }
        };
        if p.negate {
            status = (status == 0) as i32;
        }
        self.set_status(status);
        if status != 0 && !cond && !p.negate && self.st.borrow().errexit {
            return Err(Ctl::Exit(status));
        }
        Ok(status)
    }

    pub(crate) fn run_command<'a>(
        &'a self,
        c: &'a Command,
        io: &'a Io,
        cond: bool,
    ) -> LocalFut<'a, Res> {
        Box::pin(async move {
            let _guard = match self.enter() {
                Some(g) => g,
                None => {
                    self.errmsg(io, "commands nested too deeply").await;
                    return Err(Ctl::Exit(2));
                }
            };
            match &c.kind {
                CmdKind::Simple { assigns, words } => {
                    self.run_simple(assigns, words, &c.redirs, io).await
                }
                CmdKind::FuncDef { name, body } => {
                    self.st
                        .borrow_mut()
                        .funcs_mut()
                        .insert(name.clone(), body.clone());
                    Ok(0)
                }
                kind => {
                    if c.redirs.is_empty() {
                        return self.run_compound(kind, io, cond).await;
                    }
                    let (rio, opened) = match self.apply_redirs(&c.redirs, io).await {
                        Ok(x) => x,
                        Err(msg) => {
                            self.errmsg(io, &msg).await;
                            return Ok(1);
                        }
                    };
                    let r = self.run_compound(kind, &rio, cond).await;
                    drop(rio);
                    self.close_opened(opened, io).await;
                    r
                }
            }
        })
    }

    async fn close_opened(&self, opened: Vec<Stream>, io: &Io) {
        for s in opened {
            if let Err(e) = s.close().await {
                self.errmsg(io, &format!("write error: {e}")).await;
            }
        }
    }

    async fn run_compound(&self, kind: &CmdKind, io: &Io, cond: bool) -> Res {
        match kind {
            CmdKind::Group(body) => self.run_script(body, io, cond).await,
            CmdKind::Subshell(body) => {
                let sub = self.subshell();
                let s = sub.run_toplevel(body, io).await;
                Ok(s)
            }
            CmdKind::If { arms, otherwise } => {
                for (c, body) in arms {
                    if self.run_script(c, io, true).await? == 0 {
                        return self.run_script(body, io, cond).await;
                    }
                }
                match otherwise {
                    Some(body) => self.run_script(body, io, cond).await,
                    None => Ok(0),
                }
            }
            CmdKind::While {
                until,
                cond: c,
                body,
            } => {
                let mut status = 0;
                self.st.borrow_mut().loop_depth += 1;
                let r = loop {
                    embassy_futures::yield_now().await;
                    let cs = match self.run_script(c, io, true).await {
                        Ok(s) => s,
                        Err(e) => break Err(e),
                    };
                    if (cs == 0) == *until {
                        break Ok(status);
                    }
                    match self.run_script(body, io, cond).await {
                        Ok(s) => status = s,
                        Err(Ctl::Break(n)) => {
                            break if n > 1 {
                                Err(Ctl::Break(n - 1))
                            } else {
                                Ok(status)
                            };
                        }
                        Err(Ctl::Continue(n)) => {
                            if n > 1 {
                                break Err(Ctl::Continue(n - 1));
                            }
                        }
                        Err(e) => break Err(e),
                    }
                };
                let mut st = self.st.borrow_mut();
                st.loop_depth = st.loop_depth.saturating_sub(1);
                r
            }
            CmdKind::For { var, items, body } => {
                let list = match items {
                    Some(words) => match self.expand_words(words, io).await {
                        Ok(v) => v,
                        Err(e) => return self.expansion_failed(io, e).await,
                    },
                    None => self.st.borrow().args.clone(),
                };
                let mut status = 0;
                self.st.borrow_mut().loop_depth += 1;
                let mut r = Ok(0);
                for item in list {
                    embassy_futures::yield_now().await;
                    self.set_var(var, item);
                    match self.run_script(body, io, cond).await {
                        Ok(s) => status = s,
                        Err(Ctl::Break(n)) => {
                            if n > 1 {
                                r = Err(Ctl::Break(n - 1));
                            }
                            break;
                        }
                        Err(Ctl::Continue(n)) => {
                            if n > 1 {
                                r = Err(Ctl::Continue(n - 1));
                                break;
                            }
                        }
                        Err(e) => {
                            r = Err(e);
                            break;
                        }
                    }
                }
                let mut st = self.st.borrow_mut();
                st.loop_depth = st.loop_depth.saturating_sub(1);
                r.map(|_| status)
            }
            CmdKind::Case { word, arms } => {
                let subject = match self.expand_str(word, io).await {
                    Ok(s) => s,
                    Err(e) => return self.expansion_failed(io, e).await,
                };
                for (pats, body) in arms {
                    for p in pats {
                        let pat = match self.expand_pattern(p, io).await {
                            Ok(s) => s,
                            Err(e) => return self.expansion_failed(io, e).await,
                        };
                        if glob::glob_match(&pat, &subject) {
                            return self.run_script(body, io, cond).await;
                        }
                    }
                }
                Ok(0)
            }
            CmdKind::Arith(text) => match self.arith(text) {
                Ok(v) => Ok((v == 0) as i32),
                Err(msg) => {
                    self.errmsg(io, &msg).await;
                    Ok(1)
                }
            },
            CmdKind::Cond(words) => {
                let mut args = Vec::with_capacity(words.len());
                for (i, w) in words.iter().enumerate() {
                    // The right-hand side of == / != / = is a pattern.
                    let is_pat = i > 0
                        && matches!(words[i - 1].as_plain(), Some("==") | Some("!=") | Some("="));
                    let r = if is_pat {
                        self.expand_pattern(w, io).await
                    } else {
                        self.expand_str(w, io).await
                    };
                    match r {
                        Ok(s) => args.push(s),
                        Err(e) => return self.expansion_failed(io, e).await,
                    }
                }
                // Operators only count when they were written unquoted.
                let ops: Vec<bool> = words.iter().map(|w| w.as_plain().is_some()).collect();
                match builtins::test::eval_cond(self, &args, &ops).await {
                    Ok(b) => Ok(!b as i32),
                    Err(msg) => {
                        self.errmsg(io, &format!("[[: {msg}")).await;
                        Ok(2)
                    }
                }
            }
            CmdKind::Simple { .. } | CmdKind::FuncDef { .. } => Ok(0),
        }
    }

    async fn run_simple(
        &self,
        assigns: &[Assign],
        words: &[Word],
        redirs: &[Redir],
        io: &Io,
    ) -> Res {
        self.st.borrow_mut().status_of_subst = None;
        let argv = match self.expand_words(words, io).await {
            Ok(v) => v,
            Err(e) => return self.expansion_failed(io, e).await,
        };
        if argv.is_empty() {
            // Assignments (and redirections) only.
            for a in assigns {
                let mut v = match self.expand_str(&a.value, io).await {
                    Ok(v) => v,
                    Err(e) => return self.expansion_failed(io, e).await,
                };
                if a.append {
                    let mut cur = self.var(&a.name).unwrap_or_default();
                    cur.push_str(&v);
                    v = cur;
                }
                if v.len() > self.core.limits.var_max {
                    self.errmsg(
                        io,
                        &format!(
                            "{}: value of {} bytes exceeds the variable limit of {} bytes; use a file",
                            a.name,
                            v.len(),
                            self.core.limits.var_max
                        ),
                    )
                    .await;
                    self.set_status(1);
                    return Ok(1);
                }
                self.assign(&a.name, v);
            }
            if !redirs.is_empty() {
                match self.apply_redirs(redirs, io).await {
                    Ok((rio, opened)) => {
                        drop(rio);
                        self.close_opened(opened, io).await;
                    }
                    Err(msg) => {
                        self.errmsg(io, &msg).await;
                        return Ok(1);
                    }
                }
            }
            let status = self.st.borrow_mut().status_of_subst.take().unwrap_or(0);
            return Ok(status);
        }
        // `VAR=x cmd`: temporary exported variables.
        let mut saved: Vec<(String, Option<Var>)> = Vec::new();
        for a in assigns {
            let mut v = match self.expand_str(&a.value, io).await {
                Ok(v) => v,
                Err(e) => return self.expansion_failed(io, e).await,
            };
            let old = self.st.borrow().vars.get(&a.name).cloned();
            if a.append {
                if let Some(o) = &old {
                    v = format!("{}{}", o.value, v);
                }
            }
            saved.push((a.name.clone(), old));
            self.st.borrow_mut().vars_mut().insert(
                a.name.clone(),
                Var {
                    value: Rc::from(v.as_str()),
                    exported: true,
                },
            );
        }
        if self.st.borrow().xtrace {
            let line = format!("+ {}\n", argv.join(" "));
            let _ = io.stderr.write_all(line.as_bytes()).await;
        }
        let r = if redirs.is_empty() {
            self.run_argv(&argv, io).await
        } else {
            match self.apply_redirs(redirs, io).await {
                Ok((rio, opened)) => {
                    let r = self.run_argv(&argv, &rio).await;
                    drop(rio);
                    self.close_opened(opened, io).await;
                    r
                }
                Err(msg) => {
                    self.errmsg(io, &msg).await;
                    Ok(1)
                }
            }
        };
        if !saved.is_empty() {
            let mut st = self.st.borrow_mut();
            for (name, old) in saved.into_iter().rev() {
                match old {
                    Some(v) => {
                        st.vars_mut().insert(name, v);
                    }
                    None => {
                        st.vars_mut().remove(&name);
                    }
                }
            }
        }
        r
    }

    /// Assign a shell variable. Values beyond the size limit are cut (the
    /// places where that can happen report it or have their own limit).
    pub(crate) fn assign(&self, name: &str, mut value: String) {
        let max = self.core.limits.var_max;
        if value.len() > max {
            let mut end = max;
            while !value.is_char_boundary(end) {
                end -= 1;
            }
            value.truncate(end);
        }
        let mut st = self.st.borrow_mut();
        if name == "RANDOM" {
            st.rng = value.parse::<u32>().unwrap_or(1) | 1;
            return;
        }
        st.set(name, value);
    }

    /// Run a command given as words: function, builtin, device command,
    /// registered external command, script file, or "command not found".
    pub(crate) fn run_argv<'a>(&'a self, argv: &'a [String], io: &'a Io) -> LocalFut<'a, Res> {
        Box::pin(async move {
            let name = match argv.first() {
                Some(n) => n.as_str(),
                None => return Ok(0),
            };
            let func = self.st.borrow().funcs.get(name).cloned();
            if let Some(body) = func {
                return self.call_function(&body, &argv[1..], io).await;
            }
            builtins::dispatch(self, argv, io).await
        })
    }

    async fn call_function(&self, body: &Rc<Command>, args: &[String], io: &Io) -> Res {
        let _guard = match self.enter() {
            Some(g) => g,
            None => {
                self.errmsg(io, "function calls nested too deeply").await;
                return Err(Ctl::Exit(2));
            }
        };
        let (saved_args, saved_loop) = {
            let mut st = self.st.borrow_mut();
            st.locals.push(Vec::new());
            let l = st.loop_depth;
            st.loop_depth = 0;
            (core::mem::replace(&mut st.args, args.to_vec()), l)
        };
        let r = self.run_command(body, io, false).await;
        {
            let mut st = self.st.borrow_mut();
            st.args = saved_args;
            st.loop_depth = saved_loop;
            if let Some(frame) = st.locals.pop() {
                for (name, old) in frame.into_iter().rev() {
                    match old {
                        Some(v) => {
                            st.vars_mut().insert(name, v);
                        }
                        None => {
                            st.vars_mut().remove(&name);
                        }
                    }
                }
            }
        }
        match r {
            Err(Ctl::Return(s)) => Ok(s),
            Err(Ctl::Break(_)) | Err(Ctl::Continue(_)) => Ok(self.status()),
            other => other,
        }
    }

    /// Parse and run shell text in this shell (`eval`, `source`, `sh -c`).
    pub(crate) async fn run_text(&self, text: &str, io: &Io) -> Res {
        let script = match super::parse::parse(text) {
            Ok(s) => s,
            Err(e) => {
                self.errmsg(io, &e.to_string()).await;
                return Ok(2);
            }
        };
        let _guard = match self.enter() {
            Some(g) => g,
            None => {
                self.errmsg(io, "commands nested too deeply").await;
                return Err(Ctl::Exit(2));
            }
        };
        self.run_script(&script, io, false).await
    }

    // ---- redirections --------------------------------------------------

    /// Open the targets of `redirs` and return the resulting streams plus
    /// the files that were opened (to be closed when the command is done).
    pub(crate) async fn apply_redirs(
        &self,
        redirs: &[Redir],
        io: &Io,
    ) -> Result<(Io, Vec<Stream>), String> {
        let mut out = io.clone();
        let mut opened = Vec::new();
        for r in redirs {
            let target = match r.kind {
                RedirKind::HereDoc | RedirKind::HereString => String::new(),
                _ => match self.expand_str(&r.target, io).await {
                    Ok(s) => s,
                    Err(e) => return Err(e.msg),
                },
            };
            match r.kind {
                RedirKind::In => {
                    let fd = r.fd.unwrap_or(0);
                    if fd != 0 {
                        return Err(format!(
                            "{fd}: file descriptor not supported (only 0, 1, 2)"
                        ));
                    }
                    out.stdin = match target.as_str() {
                        "/dev/null" => Stream::Null,
                        "/dev/stdin" => io.stdin.clone(),
                        _ => {
                            let p = self.path(&target);
                            match self.vfs().open(&p, OpenFlags::READ).await {
                                Ok(f) => {
                                    let s = Stream::File(Rc::new(f));
                                    opened.push(s.clone());
                                    s
                                }
                                Err(e) => return Err(format!("{target}: {e}")),
                            }
                        }
                    };
                }
                RedirKind::Out
                | RedirKind::Append
                | RedirKind::OutErr
                | RedirKind::AppendOutErr => {
                    let both = matches!(r.kind, RedirKind::OutErr | RedirKind::AppendOutErr);
                    let append = matches!(r.kind, RedirKind::Append | RedirKind::AppendOutErr);
                    let fd = r.fd.unwrap_or(1);
                    if fd != 1 && fd != 2 {
                        return Err(format!(
                            "{fd}: file descriptor not supported (only 0, 1, 2)"
                        ));
                    }
                    let s = match target.as_str() {
                        "/dev/null" => Stream::Null,
                        "/dev/stdout" => out.stdout.clone(),
                        "/dev/stderr" => out.stderr.clone(),
                        "" => return Err(": No such file or directory".to_string()),
                        _ => {
                            let p = self.path(&target);
                            let flags = if append {
                                OpenFlags::CREATE_APPEND
                            } else {
                                OpenFlags::CREATE_TRUNC
                            };
                            match self.vfs().open(&p, flags).await {
                                Ok(f) => {
                                    let s = Stream::File(Rc::new(f));
                                    opened.push(s.clone());
                                    s
                                }
                                Err(e) => return Err(format!("{target}: {e}")),
                            }
                        }
                    };
                    if both {
                        out.stdout = s.clone();
                        out.stderr = s;
                    } else if fd == 1 {
                        out.stdout = s;
                    } else {
                        out.stderr = s;
                    }
                }
                RedirKind::DupOut | RedirKind::DupIn => {
                    let default_fd = if r.kind == RedirKind::DupOut { 1 } else { 0 };
                    let fd = r.fd.unwrap_or(default_fd);
                    let src = match target.as_str() {
                        "-" => Stream::Null,
                        "0" => out.stdin.clone(),
                        "1" => out.stdout.clone(),
                        "2" => out.stderr.clone(),
                        other => return Err(format!("{other}: bad file descriptor")),
                    };
                    match fd {
                        0 => out.stdin = src,
                        1 => out.stdout = src,
                        2 => out.stderr = src,
                        n => {
                            return Err(format!(
                                "{n}: file descriptor not supported (only 0, 1, 2)"
                            ))
                        }
                    }
                }
                RedirKind::HereDoc | RedirKind::HereString => {
                    let mut body = match self.expand_str(&r.target, io).await {
                        Ok(s) => s,
                        Err(e) => return Err(e.msg),
                    };
                    if r.kind == RedirKind::HereString {
                        body.push('\n');
                    }
                    if r.fd.unwrap_or(0) != 0 {
                        return Err(
                            "here-document on a file descriptor other than 0 is not supported"
                                .to_string(),
                        );
                    }
                    out.stdin = Stream::bytes(body.into_bytes());
                }
            }
        }
        Ok((out, opened))
    }

    // ---- background jobs -------------------------------------------------

    /// `list &`: start a background job with a copy of the shell state.
    /// Output that is not redirected goes to the job's file in the
    /// terminals directory. Returns the status of the `&` command (0).
    async fn spawn_background(&self, list: Rc<AndOr>, text: &str, io: &Io) -> i32 {
        if self.core.jobs.running_count() >= self.core.limits.max_jobs {
            self.errmsg(io, "too many background jobs (see `jobs`, `kill`)")
                .await;
            return 1;
        }
        let job = self
            .core
            .jobs
            .new_job(text, &self.cwd(), &self.core.terminals_dir);
        let sub = self.subshell();
        let jio = start_job_log(&self.core, &job).await;
        let fut: LocalFut<'static, i32> = Box::pin(async move {
            match sub.run_andor(&list, &jio, false).await {
                Ok(s) | Err(Ctl::Exit(s)) | Err(Ctl::Return(s)) => s,
                Err(_) => 0,
            }
        });
        adopt_job(&self.core, job.clone(), fut);
        self.st.borrow_mut().last_bg = job.id;
        let note = format!("[{}] {} (output: {})\n", job.id - 999, job.id, job.log_path);
        let _ = io.stderr.write_all(note.as_bytes()).await;
        0
    }
}

const STATUS_WIDTH: usize = 9;

fn iso_time(unix: u64) -> String {
    let (y, mo, d, h, mi, s) = builtins::civil_from_unix(unix);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Create the output file of a job, write its header and return the streams
/// for the job (stdin is empty, stdout and stderr go to the file).
pub(crate) async fn start_job_log(core: &Rc<Core>, job: &Rc<Job>) -> Io {
    let chan = Rc::new(OutChan::new(core.limits.chunk));
    match open_job_log(core, job).await {
        Some(f) => chan.redirect_to_file(f, core.limits.job_log_max),
        None => chan.discard(),
    }
    Io {
        stdin: Stream::Null,
        stdout: Stream::Out(chan.clone(), false),
        stderr: Stream::Out(chan, true),
    }
}

/// Create a job's output file and write the header.
pub(crate) async fn open_job_log(core: &Rc<Core>, job: &Rc<Job>) -> Option<Rc<File>> {
    for old in core.jobs.take_stale_logs() {
        let _ = core.vfs.remove(&old).await;
    }
    let _ = core.vfs.mkdir_all(&core.terminals_dir).await;
    let f = core
        .vfs
        .open(&job.log_path, OpenFlags::CREATE_TRUNC | OpenFlags::READ)
        .await
        .ok()?;
    let mut head = format!(
        "---\npid: {}\ncwd: {:?}\ncommand: {:?}\nstatus: {:<w$}\n",
        job.id,
        job.cwd,
        job.command,
        "running",
        w = STATUS_WIDTH
    );
    let now = core.env.unix_time();
    if now != 0 {
        head.push_str(&format!("started_at: {}\n", iso_time(now)));
    }
    head.push_str("---\n");
    let _ = f.write_all(head.as_bytes()).await;
    Some(Rc::new(f))
}

/// Hand a job's future to the job set; when it ends (or is killed) the
/// footer is appended to the job's file and its status line is rewritten.
pub(crate) fn adopt_job(core: &Rc<Core>, job: Rc<Job>, fut: LocalFut<'static, i32>) {
    let core2 = core.clone();
    let wrapper: LocalFut<'static, ()> = Box::pin(async move {
        let cancel = job.cancel.clone();
        let r = embassy_futures::select::select(fut, cancel.cancelled()).await;
        let state = match r {
            embassy_futures::select::Either::First(s) => JobState::Exited(s),
            embassy_futures::select::Either::Second(()) => JobState::Killed,
        };
        finish_job_log(&core2, &job, state).await;
        job.finish(state);
    });
    core.jobs.add(wrapper);
}

async fn finish_job_log(core: &Rc<Core>, job: &Rc<Job>, state: JobState) {
    let f = match core
        .vfs
        .open(&job.log_path, OpenFlags::READ | OpenFlags::WRITE)
        .await
    {
        Ok(f) => f,
        Err(_) => return,
    };
    let (word, code) = match state {
        JobState::Exited(0) => ("succeeded", Some(0)),
        JobState::Exited(c) => ("failed", Some(c)),
        _ => ("aborted", None),
    };
    // Rewrite the padded status field in the header.
    let mut head = [0u8; 512];
    let n = f.read_full(&mut head).await.unwrap_or(0);
    if let Some(pos) = head[..n].windows(8).position(|w| w == b"status: ") {
        if f.seek(SeekFrom::Start((pos + 8) as u64)).await.is_ok() {
            let _ = f
                .write_all(format!("{:<w$}", word, w = STATUS_WIDTH).as_bytes())
                .await;
        }
    }
    let _ = f.seek(SeekFrom::End(0)).await;
    let mut foot = String::from("\n---\n");
    if let Some(c) = code {
        foot.push_str(&format!("exit_code: {c}\n"));
    }
    foot.push_str(&format!(
        "elapsed_ms: {}\n",
        Instant::now().duration_since(job.started).as_millis()
    ));
    let now = core.env.unix_time();
    if now != 0 {
        foot.push_str(&format!("ended_at: {}\n", iso_time(now)));
    }
    foot.push_str("---\n");
    let _ = f.write_all(foot.as_bytes()).await;
    let _ = f.close().await;
}
