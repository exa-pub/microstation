//! A `Station` on a host: the file system below one root directory and `sh -c`.
//!
//! This is the demo behind `grokctl connect`, not a sandbox: commands run with the user's
//! rights. File operations (read, list, upload, download) are confined to the root; a shell
//! command can of course reach anything the user can.

use std::cell::{Cell, RefCell};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use grokclient::computer::{
    AbortReason, BackgroundRequest, BackgroundShell, DirSink, DownloadSource, FileError, OnTimeout,
    ReadInfo, ReadRequest, ShellExit, ShellOutcome, ShellOutput, ShellRequest, Station, TextSink,
    UploadSink,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct HostStation {
    root: PathBuf,
    cwd: RefCell<PathBuf>,
    cancelled: Cell<u32>,
    cancel: tokio::sync::Notify,
    next_shell: Cell<u32>,
    scratch: PathBuf,
    /// Run only harmless commands (see [`harmless`]) and no background jobs.
    guarded: bool,
}

/// The commands a guarded station runs (`grokctl live chat`): words made of letters, digits and
/// `-_./=:` only, the commands `echo`, `uname`, `pwd`, `ls`, `date`, `true`, joined by `&&` or
/// `;`. No variables, substitutions, pipes, redirections or quotes, no absolute paths and no
/// `..`: nothing that could read or change anything outside the scratch root.
pub fn harmless(command: &str) -> bool {
    let plain = command.len() <= 200
        && command.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, ' ' | '-' | '_' | '.' | '/' | '=' | ':' | '&' | ';')
        });
    let parts: Vec<&str> = command
        .split(';')
        .flat_map(|part| part.split("&&"))
        .map(str::trim)
        .collect();
    plain
        && !command.replace("&&", "").contains('&')
        && !parts.is_empty()
        && parts.iter().all(|part| {
            let mut words = part.split_whitespace();
            matches!(
                words.next(),
                Some("echo" | "uname" | "pwd" | "ls" | "date" | "true")
            ) && words.all(|w| !w.starts_with('/') && !w.contains(".."))
        })
}

fn io_error(e: std::io::Error) -> FileError {
    match e.kind() {
        std::io::ErrorKind::NotFound => FileError::NotFound,
        std::io::ErrorKind::PermissionDenied => FileError::PermissionDenied,
        _ => FileError::Other(e.to_string()),
    }
}

impl HostStation {
    pub fn new(root: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(root)
            .map_err(|e| format!("cannot create {}: {e}", root.display()))?;
        let root = root
            .canonicalize()
            .map_err(|e| format!("cannot open {}: {e}", root.display()))?;
        let scratch = std::env::temp_dir().join(format!("grokctl-{}", std::process::id()));
        Ok(Self {
            cwd: RefCell::new(root.clone()),
            root,
            cancelled: Cell::new(0),
            cancel: tokio::sync::Notify::new(),
            next_shell: Cell::new(1000),
            scratch,
            guarded: false,
        })
    }

    /// Makes the station refuse every shell command that is not [`harmless`], and every
    /// background job.
    pub fn guarded(mut self) -> Self {
        self.guarded = true;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Absolute path inside the root, or a refusal. Symbolic links are followed for the part
    /// of the path that exists, so a link cannot lead outside.
    fn resolve(&self, path: &str) -> Result<PathBuf, FileError> {
        let joined = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.cwd.borrow().join(path)
        };
        let mut clean = PathBuf::new();
        for part in joined.components() {
            match part {
                Component::ParentDir => {
                    clean.pop();
                }
                Component::CurDir => {}
                other => clean.push(other),
            }
        }
        // Canonicalise the longest existing ancestor.
        let mut existing = clean.clone();
        let mut rest = Vec::new();
        while !existing.exists() {
            match (
                existing.file_name().map(|n| n.to_owned()),
                existing.parent().map(Path::to_owned),
            ) {
                (Some(name), Some(parent)) => {
                    rest.push(name);
                    existing = parent;
                }
                _ => break,
            }
        }
        let mut real = existing.canonicalize().map_err(io_error)?;
        for name in rest.iter().rev() {
            real.push(name);
        }
        if real.starts_with(&self.root) {
            Ok(real)
        } else {
            Err(FileError::OutsideRoot)
        }
    }
}

pub struct HostUpload {
    file: Option<tokio::fs::File>,
    tmp: PathBuf,
    dest: PathBuf,
}

impl UploadSink for HostUpload {
    async fn write(&mut self, data: &[u8]) -> Result<(), FileError> {
        match self.file.as_mut() {
            Some(f) => f.write_all(data).await.map_err(io_error),
            None => Err(FileError::Other("upload already closed".into())),
        }
    }

    async fn commit(mut self) -> Result<(), FileError> {
        if let Some(mut f) = self.file.take() {
            f.flush().await.map_err(io_error)?;
            f.sync_all().await.map_err(io_error)?;
        }
        tokio::fs::rename(&self.tmp, &self.dest)
            .await
            .map_err(io_error)
    }

    async fn abort(mut self) {
        self.file.take();
        let _ = tokio::fs::remove_file(&self.tmp).await;
    }
}

pub struct HostDownload {
    file: tokio::fs::File,
    size: u64,
}

impl DownloadSource for HostDownload {
    fn size(&self) -> Option<u64> {
        Some(self.size)
    }

    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, FileError> {
        self.file.read(buf).await.map_err(io_error)
    }
}

impl Station for HostStation {
    type Upload = HostUpload;
    type Download = HostDownload;

    async fn exec_shell<O: ShellOutput>(&self, req: &ShellRequest<'_>, out: &mut O) -> ShellExit {
        let root = self.root.display().to_string();
        // For the trace of a live test: the shape of the request, not its text.
        crate::net::trace_note(&format!(
            "station: shell exec_id {}; command {} bytes (the test marker in it: {}; harmless: {}); cwd given {}; env names {:?}; soft timeout {:?} ms ({:?}); hard timeout {:?} ms; description {} bytes",
            req.exec_id,
            req.command.len(),
            req.command.contains("microstation-test"),
            harmless(req.command),
            req.cwd.is_some(),
            req.env.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            req.timeout.map(|t| t.as_millis()),
            req.on_timeout,
            req.hard_timeout.map(|t| t.as_millis()),
            req.description.map_or(0, str::len),
        ));
        if self.guarded && !harmless(req.command) {
            out.stderr(b"This computer is running a protocol test and only runs echo, uname, pwd, ls and date right now.\n").await;
            crate::net::trace_note("station: shell refused (not the test command), exit 126");
            return ShellExit {
                outcome: ShellOutcome::Exited(126),
                cwd: self.cwd.borrow().display().to_string(),
            };
        }
        if let Some(dir) = req.cwd {
            match self.resolve(dir) {
                Ok(abs) if abs.is_dir() => *self.cwd.borrow_mut() = abs,
                _ => {
                    out.stderr(format!("working directory {dir} does not exist on this machine; running in {root} instead\n").as_bytes()).await;
                    *self.cwd.borrow_mut() = self.root.clone();
                }
            }
        }
        let cwd = self.cwd.borrow().clone();
        let exit = |outcome| ShellExit {
            outcome,
            cwd: self.cwd.borrow().display().to_string(),
        };
        // The session's directory survives the command: the shell reports where it ended up.
        let _ = std::fs::create_dir_all(&self.scratch);
        let pwd_file = self.scratch.join(format!("pwd-{}", req.exec_id));
        let script = format!("trap 'pwd > \"$GROKCTL_PWD_FILE\"' EXIT\n{}", req.command);
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .current_dir(&cwd)
            .env("GROKCTL_PWD_FILE", &pwd_file);
        command.envs(req.env.iter().copied());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                out.stderr(format!("sh: {e}\n").as_bytes()).await;
                return exit(ShellOutcome::Exited(127));
            }
        };
        let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
        let started = tokio::time::Instant::now();
        let far = Duration::from_secs(365 * 86400);
        let soft = started
            + req
                .timeout
                .map_or(far, |t| Duration::from_millis(t.as_millis()));
        let hard = started
            + req
                .hard_timeout
                .map_or(far, |t| Duration::from_millis(t.as_millis()));
        let (mut buf_out, mut buf_err) = ([0u8; 4096], [0u8; 4096]);
        let mut aborted = None;
        let mut exited = None;
        loop {
            if self.cancelled.get() == req.exec_id {
                aborted = Some(AbortReason::User);
                break;
            }
            tokio::select! {
                n = async { stdout.as_mut().expect("checked").read(&mut buf_out).await }, if stdout.is_some() => match n {
                    Ok(n) if n > 0 => out.stdout(&buf_out[..n]).await,
                    _ => stdout = None,
                },
                n = async { stderr.as_mut().expect("checked").read(&mut buf_err).await }, if stderr.is_some() => match n {
                    Ok(n) if n > 0 => out.stderr(&buf_err[..n]).await,
                    _ => stderr = None,
                },
                // Both pipes are closed: the command is done (or has detached from them).
                status = child.wait(), if stdout.is_none() && stderr.is_none() => {
                    exited = Some(status);
                    break;
                }
                () = self.cancel.notified() => {}
                () = tokio::time::sleep_until(soft.min(hard)) => {
                    // A host shell is not moved to the background on a soft timeout
                    // (`OnTimeout::Background`); it is aborted like any other.
                    let _ = OnTimeout::Background;
                    aborted = Some(AbortReason::Timeout);
                    break;
                }
            }
        }
        let outcome =
            match aborted {
                Some(reason) => {
                    let _ = child.kill().await;
                    ShellOutcome::Aborted(reason)
                }
                None => match exited {
                    // Killed by a signal: report it the shell's way (128 + signal).
                    Some(Ok(status)) => {
                        use std::os::unix::process::ExitStatusExt;
                        ShellOutcome::Exited(status.code().map_or_else(
                            || 128 + status.signal().unwrap_or(0) as u32,
                            |c| c as u32,
                        ))
                    }
                    _ => ShellOutcome::Exited(1),
                },
            };
        if let Ok(text) = std::fs::read_to_string(&pwd_file) {
            let dir = PathBuf::from(text.trim_end());
            if dir.is_dir() {
                *self.cwd.borrow_mut() = dir;
            }
        }
        let _ = std::fs::remove_file(&pwd_file);
        crate::net::trace_note(&format!(
            "station: shell exec_id {} ended after {} ms: {}",
            req.exec_id,
            started.elapsed().as_millis(),
            match &outcome {
                ShellOutcome::Exited(code) => format!("exit {code}"),
                ShellOutcome::Aborted(reason) => format!("aborted ({reason:?})"),
                ShellOutcome::Backgrounded(_) => "backgrounded".to_owned(),
            }
        ));
        exit(outcome)
    }

    async fn spawn_background(
        &self,
        req: &BackgroundRequest<'_>,
    ) -> Result<BackgroundShell, String> {
        crate::net::trace_note(&format!(
            "station: background job requested; command {} bytes; cwd given {}",
            req.command.len(),
            req.cwd.is_some()
        ));
        if self.guarded {
            return Err(
                "This computer is running a protocol test and starts no background jobs right now."
                    .into(),
            );
        }
        let cwd = match req.cwd {
            Some(dir) => self.resolve(dir).map_err(|e| e.to_string())?,
            None => self.cwd.borrow().clone(),
        };
        let id = self.next_shell.get();
        self.next_shell.set(id + 1);
        let terminals = self.root.join("terminals");
        std::fs::create_dir_all(&terminals).map_err(|e| e.to_string())?;
        let log = terminals.join(format!("{id}.txt"));
        let header = format!(
            "---\ncwd: {:?}\ncommand: {:?}\nstatus: running\n---\n",
            cwd.display().to_string(),
            req.command
        );
        std::fs::write(&log, header).map_err(|e| e.to_string())?;
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .map_err(|e| e.to_string())?;
        let errors = file.try_clone().map_err(|e| e.to_string())?;
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg(req.command)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(file)
            .stderr(errors)
            .spawn()
            .map_err(|e| format!("cannot start the command: {e}"))?;
        Ok(BackgroundShell {
            shell_id: id,
            pid: Some(child.id()),
            cwd: cwd.display().to_string(),
        })
    }

    async fn kill_background(&self, _shell_id: u32) -> bool {
        false
    }

    async fn read_file<W: TextSink>(
        &self,
        req: &ReadRequest<'_>,
        out: &mut W,
    ) -> Result<ReadInfo, FileError> {
        crate::net::trace_note("station: read_file requested");
        let abs = self.resolve(req.path)?;
        let meta = tokio::fs::metadata(&abs).await.map_err(io_error)?;
        if meta.is_dir() {
            return Err(FileError::Invalid("Path is a directory, not a file".into()));
        }
        if meta.len() > 8 * 1024 * 1024 {
            return Err(FileError::Other("File is too large to read as text; use a shell command (head, tail, grep) to extract what you need.".into()));
        }
        let data = tokio::fs::read(&abs).await.map_err(io_error)?;
        if data.contains(&0) {
            return Err(FileError::Invalid(
                "File content is binary data, not text".into(),
            ));
        }
        let text = String::from_utf8_lossy(&data);
        let pieces: Vec<&str> = text.split('\n').collect();
        let ranged = req.offset.is_some() || req.limit.is_some();
        let first = match req.offset {
            None | Some(0) | Some(1) => 0usize,
            Some(n) if n > 0 => (n - 1) as usize,
            Some(n) => pieces.len().saturating_sub(n.unsigned_abs() as usize),
        };
        let last = first
            .saturating_add(req.limit.map_or(usize::MAX, |l| l as usize))
            .min(pieces.len());
        let (mut written, mut truncated) = (0u64, false);
        for (i, line) in pieces.iter().enumerate().take(last).skip(first) {
            let newline = i + 1 < pieces.len() && (i + 1 < last || !ranged || last == pieces.len());
            let piece = if newline {
                format!("{line}\n")
            } else {
                (*line).to_owned()
            };
            if written + piece.len() as u64 > req.max_bytes || !out.write(piece.as_bytes()).await {
                truncated = true;
                break;
            }
            written += piece.len() as u64;
        }
        Ok(ReadInfo {
            path: abs.display().to_string(),
            total_lines: pieces.len() as u64,
            file_size: meta.len(),
            truncated,
            range_applied: ranged,
        })
    }

    async fn list_dir<D: DirSink>(&self, path: &str, out: &mut D) -> Result<String, FileError> {
        crate::net::trace_note(&format!(
            "station: list_dir requested; path {} bytes",
            path.len()
        ));
        let abs = self.resolve(path)?;
        let meta = tokio::fs::metadata(&abs).await.map_err(io_error)?;
        if !meta.is_dir() {
            return Err(FileError::Invalid("Path is not a directory".into()));
        }
        let mut entries = tokio::fs::read_dir(&abs).await.map_err(io_error)?;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let is_dir = entry.file_type().await.is_ok_and(|t| t.is_dir());
            if !out.entry(&entry.file_name().to_string_lossy(), is_dir) {
                break;
            }
        }
        Ok(abs.display().to_string())
    }

    async fn begin_upload(&self, path: &str, size: u64) -> Result<HostUpload, FileError> {
        crate::net::trace_note(&format!(
            "station: upload begins; path {} bytes (absolute: {}); size {size}",
            path.len(),
            path.starts_with('/')
        ));
        let dest = self.resolve(path)?;
        if dest.is_dir() {
            return Err(FileError::Invalid("Path is a directory, not a file".into()));
        }
        let dir = dest.parent().ok_or(FileError::OutsideRoot)?.to_owned();
        tokio::fs::create_dir_all(&dir).await.map_err(io_error)?;
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tmp = dir.join(format!(".{name}.grokctl-upload-{}", std::process::id()));
        let file = tokio::fs::File::create(&tmp).await.map_err(io_error)?;
        Ok(HostUpload {
            file: Some(file),
            tmp,
            dest,
        })
    }

    async fn open_download(&self, path: &str) -> Result<HostDownload, FileError> {
        let abs = self.resolve(path)?;
        let meta = tokio::fs::metadata(&abs).await.map_err(io_error)?;
        crate::net::trace_note(&format!(
            "station: download opens; path {} bytes; size {}",
            path.len(),
            meta.len()
        ));
        if meta.is_dir() {
            return Err(FileError::Invalid("Path is a directory, not a file".into()));
        }
        let file = tokio::fs::File::open(&abs).await.map_err(io_error)?;
        Ok(HostDownload {
            file,
            size: meta.len(),
        })
    }

    fn cancel(&self, exec_id: u32) {
        self.cancelled.set(exec_id);
        self.cancel.notify_waiters();
        self.cancel.notify_one();
    }

    async fn dir_exists(&self, path: &str) -> bool {
        self.resolve(path).is_ok_and(|p| p.is_dir())
    }
}

impl Drop for HostStation {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

#[cfg(test)]
mod tests {
    use super::harmless;

    #[test]
    fn only_the_test_commands_are_harmless() {
        for ok in [
            "echo microstation-test && uname -m",
            "echo microstation-test; uname -m",
            "uname -a",
            "pwd && ls -la",
            "date",
        ] {
            assert!(harmless(ok), "{ok}");
        }
        for bad in [
            "echo $(id)",
            "echo `id`",
            "echo hi > /tmp/x",
            "echo hi | sh",
            "cat /etc/passwd",
            "ls /etc",
            "ls ../..",
            "rm -rf x",
            "echo hi & rm x",
            "echo $HOME",
            "uname -m; curl example.com",
            "echo 'a' \"b\"",
            "",
        ] {
            assert!(!harmless(bad), "{bad}");
        }
    }
}
