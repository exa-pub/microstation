//! A scripted in-memory station, a prompt, stores and an event log for the broker tests.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use embassy_time::{Duration, Instant, Timer};
use grokclient::computer::{
    AbortReason, BackgroundRequest, BackgroundShell, BrokerEvent, BrokerEvents, Decision, DirSink,
    DownloadSource, FileError, MachineRecord, MachineStore, OnTimeout, PermissionPrompt,
    PermissionRequest, ReadInfo, ReadRequest, ShellExit, ShellOutcome, ShellOutput, ShellRequest,
    Station, TextSink, UploadSink,
};
use grokclient::session::StoreError;
use sha2::{Digest, Sha256};

pub const ROOT: &str = "/station";

/// A stored file: small ones keep their bytes, large ones only length and hash.
#[derive(Clone, Default)]
pub struct StoredFile {
    pub data: Option<Vec<u8>>,
    pub len: u64,
    pub sha256: String,
}

#[derive(Default)]
pub struct Fs {
    pub files: BTreeMap<String, StoredFile>,
    pub dirs: Vec<String>,
}

/// The station of the tests: files in memory under `/station`, and a shell that understands a
/// handful of commands (`echo`, `err`, `exit`, `sleep`, `burst`, `cat`, `cd`, `pwd`, `env`,
/// `split`); anything else is "command not found" with exit status 127.
pub struct MemStation {
    pub fs: Rc<RefCell<Fs>>,
    pub cwd: RefCell<String>,
    pub cancelled: Cell<u32>,
    pub cancel_count: Cell<u32>,
    /// When set, a cancelled `sleep` ignores the cancellation (the broker must drop it).
    pub stubborn: Cell<bool>,
    pub commands: RefCell<Vec<String>>,
    pub next_shell: Cell<u32>,
    pub killed: RefCell<Vec<u32>>,
    /// Uploads begun / committed / aborted.
    pub uploads: Rc<Cell<(u32, u32, u32)>>,
    /// Bytes above which an uploaded file keeps only its hash.
    pub keep_limit: usize,
    /// Fail writes after this many bytes (disk full).
    pub disk_limit: Cell<u64>,
}

impl Default for MemStation {
    fn default() -> Self {
        let station = Self {
            fs: Rc::new(RefCell::new(Fs::default())),
            cwd: RefCell::new(ROOT.into()),
            cancelled: Cell::new(0),
            cancel_count: Cell::new(0),
            stubborn: Cell::new(false),
            commands: RefCell::new(Vec::new()),
            next_shell: Cell::new(1000),
            killed: RefCell::new(Vec::new()),
            uploads: Rc::new(Cell::new((0, 0, 0))),
            keep_limit: 1 << 20,
            disk_limit: Cell::new(u64::MAX),
        };
        station.fs.borrow_mut().dirs.push(ROOT.into());
        station
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl MemStation {
    pub fn put(&self, path: &str, data: &[u8]) {
        let abs = self.resolve(path).expect("inside the root");
        let mut fs = self.fs.borrow_mut();
        let mut dir = abs
            .rsplit_once('/')
            .map(|(d, _)| d.to_owned())
            .unwrap_or_default();
        while dir.len() >= ROOT.len() && !fs.dirs.contains(&dir) {
            fs.dirs.push(dir.clone());
            dir = dir
                .rsplit_once('/')
                .map(|(d, _)| d.to_owned())
                .unwrap_or_default();
        }
        fs.files.insert(
            abs,
            StoredFile {
                data: Some(data.to_vec()),
                len: data.len() as u64,
                sha256: sha256_hex(data),
            },
        );
    }

    pub fn mkdir(&self, path: &str) {
        let abs = self.resolve(path).expect("inside the root");
        let mut fs = self.fs.borrow_mut();
        if !fs.dirs.contains(&abs) {
            fs.dirs.push(abs);
        }
    }

    pub fn get(&self, path: &str) -> Option<StoredFile> {
        let abs = self.resolve(path).ok()?;
        self.fs.borrow().files.get(&abs).cloned()
    }

    /// Absolute, normalised path; refuses anything that leaves the root.
    pub fn resolve(&self, path: &str) -> Result<String, FileError> {
        let joined = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("{}/{}", self.cwd.borrow(), path)
        };
        let mut parts: Vec<&str> = Vec::new();
        for part in joined.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                p => parts.push(p),
            }
        }
        let abs = format!("/{}", parts.join("/"));
        if abs == ROOT || abs.starts_with(&format!("{ROOT}/")) {
            Ok(abs)
        } else {
            Err(FileError::OutsideRoot)
        }
    }

    fn is_dir(&self, abs: &str) -> bool {
        self.fs.borrow().dirs.iter().any(|d| d == abs)
    }
}

/// Pseudo-random bytes, the same generator as the emulator's (`generate_bytes`).
pub struct Generator {
    x: u64,
    buf: [u8; 8],
    at: usize,
}

impl Generator {
    pub fn new(seed: u64) -> Self {
        Self {
            x: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            buf: [0; 8],
            at: 8,
        }
    }

    pub fn fill(&mut self, out: &mut [u8]) {
        for b in out {
            if self.at == 8 {
                self.x ^= self.x >> 12;
                self.x ^= self.x << 25;
                self.x ^= self.x >> 27;
                self.buf = self.x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
                self.at = 0;
            }
            *b = self.buf[self.at];
            self.at += 1;
        }
    }
}

pub struct MemUpload {
    fs: Rc<RefCell<Fs>>,
    counters: Rc<Cell<(u32, u32, u32)>>,
    path: String,
    data: Option<Vec<u8>>,
    hasher: Sha256,
    len: u64,
    keep_limit: usize,
    disk_limit: u64,
    /// Largest piece seen and number of writes.
    pub pieces: (usize, u32),
}

impl UploadSink for MemUpload {
    async fn write(&mut self, data: &[u8]) -> Result<(), FileError> {
        if self.len + data.len() as u64 > self.disk_limit {
            return Err(FileError::Other("No space left on device".into()));
        }
        self.hasher.update(data);
        self.len += data.len() as u64;
        self.pieces = (self.pieces.0.max(data.len()), self.pieces.1 + 1);
        match &mut self.data {
            Some(kept) if kept.len() + data.len() <= self.keep_limit => {
                kept.extend_from_slice(data)
            }
            _ => self.data = None,
        }
        Ok(())
    }

    async fn commit(self) -> Result<(), FileError> {
        let (b, c, a) = self.counters.get();
        self.counters.set((b, c + 1, a));
        let sha256 = self
            .hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut fs = self.fs.borrow_mut();
        let dir = self
            .path
            .rsplit_once('/')
            .map(|(d, _)| d.to_owned())
            .unwrap_or_default();
        if !fs.dirs.contains(&dir) {
            fs.dirs.push(dir);
        }
        fs.files.insert(
            self.path,
            StoredFile {
                data: self.data,
                len: self.len,
                sha256,
            },
        );
        Ok(())
    }

    async fn abort(self) {
        let (b, c, a) = self.counters.get();
        self.counters.set((b, c, a + 1));
    }
}

pub enum MemDownload {
    Bytes {
        data: Vec<u8>,
        at: usize,
        piece: usize,
    },
    Generated {
        gen: Generator,
        left: u64,
        total: u64,
        sized: bool,
    },
    Failing {
        left: usize,
    },
}

impl DownloadSource for MemDownload {
    fn size(&self) -> Option<u64> {
        match self {
            MemDownload::Bytes { data, .. } => Some(data.len() as u64),
            MemDownload::Generated { total, sized, .. } => sized.then_some(*total),
            MemDownload::Failing { .. } => None,
        }
    }

    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, FileError> {
        match self {
            MemDownload::Bytes { data, at, piece } => {
                let n = buf.len().min(*piece).min(data.len() - *at);
                buf[..n].copy_from_slice(&data[*at..*at + n]);
                *at += n;
                Ok(n)
            }
            MemDownload::Generated { gen, left, .. } => {
                let n = (buf.len() as u64).min(*left).min(5000) as usize;
                gen.fill(&mut buf[..n]);
                *left -= n as u64;
                Ok(n)
            }
            MemDownload::Failing { left } => {
                if *left == 0 {
                    return Err(FileError::Other("Input/output error".into()));
                }
                let n = buf.len().min(*left);
                buf[..n].fill(b'x');
                *left -= n;
                Ok(n)
            }
        }
    }
}

impl Station for MemStation {
    type Upload = MemUpload;
    type Download = MemDownload;

    async fn exec_shell<O: ShellOutput>(&self, req: &ShellRequest<'_>, out: &mut O) -> ShellExit {
        self.commands.borrow_mut().push(req.command.to_owned());
        if let Some(dir) = req.cwd {
            match self.resolve(dir) {
                Ok(abs) if self.is_dir(&abs) => *self.cwd.borrow_mut() = abs,
                _ => {
                    out.stderr(format!("working directory {dir} does not exist on this machine; running in {ROOT} instead\n").as_bytes()).await;
                    *self.cwd.borrow_mut() = ROOT.into();
                }
            }
        }
        let started = Instant::now();
        let mut code = 0u32;
        let mut outcome = None;
        for part in req
            .command
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let (name, arg) = part.split_once(' ').unwrap_or((part, ""));
            match name {
                "echo" => out.stdout(format!("{arg}\n").as_bytes()).await,
                "err" => out.stderr(format!("{arg}\n").as_bytes()).await,
                "exit" => {
                    code = arg.parse().unwrap_or(1);
                    break;
                }
                "pwd" => {
                    out.stdout(format!("{}\n", self.cwd.borrow()).as_bytes())
                        .await
                }
                "cd" => match self.resolve(arg) {
                    Ok(abs) if self.is_dir(&abs) => *self.cwd.borrow_mut() = abs,
                    _ => {
                        out.stderr(format!("cd: {arg}: No such file or directory\n").as_bytes())
                            .await;
                        code = 1;
                    }
                },
                "env" => {
                    for (k, v) in req.env {
                        out.stdout(format!("{k}={v}\n").as_bytes()).await;
                    }
                }
                "cat" => match self.resolve(arg).ok().and_then(|abs| {
                    self.fs
                        .borrow()
                        .files
                        .get(&abs)
                        .and_then(|f| f.data.clone())
                }) {
                    Some(data) => out.stdout(&data).await,
                    None => {
                        out.stderr(format!("cat: {arg}: No such file or directory\n").as_bytes())
                            .await;
                        code = 1;
                    }
                },
                // burst <count> <size>: <count> chunks of <size> bytes of 'a'..'z'
                "burst" => {
                    let (count, size) = arg.split_once(' ').unwrap_or((arg, "100"));
                    let size: usize = size.parse().unwrap_or(100);
                    for i in 0..count.parse::<usize>().unwrap_or(1) {
                        let chunk: Vec<u8> =
                            (0..size).map(|j| b'a' + ((i + j) % 26) as u8).collect();
                        out.stdout(&chunk).await;
                    }
                }
                // A multi-byte character split across two chunks, and a stray invalid byte.
                "split" => {
                    let text = "héllo €uro 😀\n".as_bytes();
                    for chunk in text.chunks(3) {
                        out.stdout(chunk).await;
                    }
                    out.stderr(b"bad\xffbyte\n").await;
                }
                "sleep" => {
                    let ms: u64 = arg.parse().unwrap_or(0);
                    let deadline = started + Duration::from_millis(ms);
                    let soft = req.timeout.map(|t| started + t);
                    let hard = req.hard_timeout.map(|t| started + t);
                    loop {
                        let now = Instant::now();
                        if self.cancelled.get() == req.exec_id && !self.stubborn.get() {
                            outcome = Some(ShellOutcome::Aborted(AbortReason::User));
                            break;
                        }
                        if hard.is_some_and(|h| now >= h) {
                            outcome = Some(ShellOutcome::Aborted(AbortReason::Timeout));
                            break;
                        }
                        if soft.is_some_and(|s| now >= s) {
                            outcome = Some(match req.on_timeout {
                                OnTimeout::Cancel => ShellOutcome::Aborted(AbortReason::Timeout),
                                OnTimeout::Background => {
                                    let id = self.next_shell.get();
                                    self.next_shell.set(id + 1);
                                    ShellOutcome::Backgrounded(BackgroundShell {
                                        shell_id: id,
                                        pid: Some(id),
                                        cwd: self.cwd.borrow().clone(),
                                    })
                                }
                            });
                            break;
                        }
                        if now >= deadline {
                            break;
                        }
                        Timer::after(Duration::from_millis(5)).await;
                    }
                    if outcome.is_some() {
                        break;
                    }
                }
                other => {
                    out.stderr(format!("{other}: command not found (run `help`)\n").as_bytes())
                        .await;
                    code = 127;
                    break;
                }
            }
        }
        ShellExit {
            outcome: outcome.unwrap_or(ShellOutcome::Exited(code)),
            cwd: self.cwd.borrow().clone(),
        }
    }

    async fn spawn_background(
        &self,
        req: &BackgroundRequest<'_>,
    ) -> Result<BackgroundShell, String> {
        if req.command.starts_with("fail") {
            return Err("spawn failed: out of job slots".into());
        }
        let id = self.next_shell.get();
        self.next_shell.set(id + 1);
        let cwd = self.cwd.borrow().clone();
        let header = format!(
            "---\npid: {id}\ncwd: \"{cwd}\"\ncommand: \"{}\"\nstatus: running\n---\n",
            req.command
        );
        self.put(&format!("{ROOT}/terminals/{id}.txt"), header.as_bytes());
        Ok(BackgroundShell {
            shell_id: id,
            pid: Some(id),
            cwd,
        })
    }

    async fn kill_background(&self, shell_id: u32) -> bool {
        self.killed.borrow_mut().push(shell_id);
        true
    }

    async fn read_file<W: TextSink>(
        &self,
        req: &ReadRequest<'_>,
        out: &mut W,
    ) -> Result<ReadInfo, FileError> {
        let abs = self.resolve(req.path)?;
        if self.is_dir(&abs) {
            return Err(FileError::Invalid("Path is a directory, not a file".into()));
        }
        if abs.ends_with("/secret.key") {
            return Err(FileError::PermissionDenied);
        }
        let file = self
            .fs
            .borrow()
            .files
            .get(&abs)
            .cloned()
            .ok_or(FileError::NotFound)?;
        let data = file
            .data
            .ok_or_else(|| FileError::Other("File is too large to read as text".into()))?;
        if data.contains(&0) {
            return Err(FileError::Invalid(
                "File content is binary data, not text".into(),
            ));
        }
        let text = String::from_utf8_lossy(&data).into_owned();
        let pieces: Vec<&str> = text.split('\n').collect();
        let total_lines = pieces.len() as u64;
        let ranged = req.offset.is_some() || req.limit.is_some();
        let first = match req.offset {
            None | Some(0) | Some(1) => 0usize,
            Some(n) if n > 0 => (n - 1) as usize,
            Some(n) => pieces.len().saturating_sub(n.unsigned_abs() as usize),
        };
        let count = req.limit.map_or(usize::MAX, |l| l as usize);
        let mut truncated = false;
        let mut written = 0u64;
        let last = first.saturating_add(count).min(pieces.len());
        for (i, line) in pieces.iter().enumerate().take(last).skip(first) {
            // No trailing newline after the last line of a range unless it is the file's end.
            let newline = i + 1 < pieces.len() && (i + 1 < last || !ranged || last == pieces.len());
            let piece = if newline {
                format!("{line}\n")
            } else {
                (*line).to_owned()
            };
            if written + piece.len() as u64 > req.max_bytes {
                truncated = true;
                break;
            }
            written += piece.len() as u64;
            if !out.write(piece.as_bytes()).await {
                truncated = true;
                break;
            }
        }
        Ok(ReadInfo {
            path: abs,
            total_lines,
            file_size: data.len() as u64,
            truncated,
            range_applied: ranged,
        })
    }

    async fn list_dir<D: DirSink>(&self, path: &str, out: &mut D) -> Result<String, FileError> {
        let abs = self.resolve(path)?;
        if !self.is_dir(&abs) {
            return Err(if self.fs.borrow().files.contains_key(&abs) {
                FileError::Invalid("Path is not a directory".into())
            } else {
                FileError::NotFound
            });
        }
        if abs.ends_with("/slow") {
            Timer::after(Duration::from_millis(400)).await;
        }
        let prefix = format!("{abs}/");
        let fs = self.fs.borrow();
        let mut names: Vec<(String, bool)> = Vec::new();
        for d in &fs.dirs {
            if let Some(rest) = d.strip_prefix(&prefix) {
                if !rest.contains('/') {
                    names.push((rest.to_owned(), true));
                }
            }
        }
        for f in fs.files.keys() {
            if let Some(rest) = f.strip_prefix(&prefix) {
                if !rest.contains('/') {
                    names.push((rest.to_owned(), false));
                }
            }
        }
        for (name, is_dir) in names {
            if !out.entry(&name, is_dir) {
                break;
            }
        }
        Ok(abs)
    }

    async fn begin_upload(&self, path: &str, _size: u64) -> Result<MemUpload, FileError> {
        let abs = self.resolve(path)?;
        if self.is_dir(&abs) {
            return Err(FileError::Invalid("Path is a directory, not a file".into()));
        }
        let (b, c, a) = self.uploads.get();
        self.uploads.set((b + 1, c, a));
        Ok(MemUpload {
            fs: self.fs.clone(),
            counters: self.uploads.clone(),
            path: abs,
            data: Some(Vec::new()),
            hasher: Sha256::new(),
            len: 0,
            keep_limit: self.keep_limit,
            disk_limit: self.disk_limit.get(),
            pieces: (0, 0),
        })
    }

    async fn open_download(&self, path: &str) -> Result<MemDownload, FileError> {
        // `gen:<size>[:unsized]` streams pseudo-random bytes without storing them;
        // `fail:<n>` breaks after n bytes.
        if let Some(spec) = path.strip_prefix("gen:") {
            let (size, sized) = match spec.strip_suffix(":unsized") {
                Some(s) => (s, false),
                None => (spec, true),
            };
            let total: u64 = size.parse().map_err(|_| FileError::NotFound)?;
            return Ok(MemDownload::Generated {
                gen: Generator::new(1),
                left: total,
                total,
                sized,
            });
        }
        if let Some(n) = path.strip_prefix("fail:") {
            return Ok(MemDownload::Failing {
                left: n.parse().unwrap_or(0),
            });
        }
        let abs = self.resolve(path)?;
        if self.is_dir(&abs) {
            return Err(FileError::Invalid("Path is a directory, not a file".into()));
        }
        let file = self
            .fs
            .borrow()
            .files
            .get(&abs)
            .cloned()
            .ok_or(FileError::NotFound)?;
        Ok(MemDownload::Bytes {
            data: file.data.unwrap_or_default(),
            at: 0,
            piece: 7000,
        })
    }

    fn cancel(&self, exec_id: u32) {
        self.cancelled.set(exec_id);
        self.cancel_count.set(self.cancel_count.get() + 1);
    }

    async fn dir_exists(&self, path: &str) -> bool {
        self.resolve(path).is_ok_and(|abs| self.is_dir(&abs))
    }
}

/// A prompt with a scripted answer.
pub struct ScriptPrompt {
    pub answer: Cell<Decision>,
    /// Answer only after this long (0 = at once; a huge value = never).
    pub delay_ms: Cell<u64>,
    pub asked: RefCell<Vec<String>>,
}

impl Default for ScriptPrompt {
    fn default() -> Self {
        Self {
            answer: Cell::new(Decision::Deny),
            delay_ms: Cell::new(0),
            asked: RefCell::new(Vec::new()),
        }
    }
}

impl PermissionPrompt for ScriptPrompt {
    async fn ask(&self, request: &PermissionRequest<'_>) -> Decision {
        self.asked.borrow_mut().push(request.description.to_owned());
        Timer::after(Duration::from_millis(self.delay_ms.get())).await;
        self.answer.get()
    }
}

#[derive(Default)]
pub struct MemMachines {
    pub record: RefCell<Option<MachineRecord>>,
    pub saves: Cell<u32>,
}

impl MachineStore for MemMachines {
    async fn load(&self) -> Result<Option<MachineRecord>, StoreError> {
        Ok(self.record.borrow().clone())
    }

    async fn save(&self, record: &MachineRecord) -> Result<(), StoreError> {
        *self.record.borrow_mut() = Some(record.clone());
        self.saves.set(self.saves.get() + 1);
        Ok(())
    }
}

#[derive(Default)]
pub struct EventLog(pub RefCell<Vec<BrokerEvent>>);

impl BrokerEvents for EventLog {
    fn event(&self, event: BrokerEvent) {
        self.0.borrow_mut().push(event);
    }
}

impl EventLog {
    pub fn count(&self, pred: impl Fn(&BrokerEvent) -> bool) -> usize {
        self.0.borrow().iter().filter(|e| pred(e)).count()
    }

    pub fn descriptions(&self) -> Vec<String> {
        self.0
            .borrow()
            .iter()
            .filter_map(|e| match e {
                BrokerEvent::RequestStarted { description, .. } => Some(description.clone()),
                _ => None,
            })
            .collect()
    }
}
