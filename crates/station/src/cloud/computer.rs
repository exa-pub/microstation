//! The station as the bot's "computer": `grokclient::computer::Station` on top of the emulated
//! shell and the virtual filesystem (`shell`, `vfs`).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use grokclient::computer::exec::AbortReason;
use grokclient::computer::{
    BackgroundRequest, BackgroundShell, DirSink, DownloadSource, FileError, OnTimeout, ReadInfo,
    ReadRequest, ShellExit, ShellOutcome, ShellOutput, ShellRequest, Station, TextSink, UploadSink,
};
use shell::session::{ExecOutcome, ExecRequest, FileReader, FileWriter, ReadError, TextRange};
use shell::{async_trait, ByteSink, CancelToken, IoError, IoResult, OutputSink, Session};

pub(crate) struct FsStation {
    shell: Session,
    /// Running foreground commands, for `cancel`.
    running: RefCell<Vec<(u32, CancelToken)>>,
}

impl FsStation {
    pub fn new(shell: Session) -> Self {
        Self {
            shell,
            running: RefCell::new(Vec::new()),
        }
    }

    pub fn shell(&self) -> &Session {
        &self.shell
    }
}

fn fs_error(e: vfs::Error) -> FileError {
    use vfs::Error as E;
    match e {
        E::NotFound | E::NotDir => FileError::NotFound,
        E::PermissionDenied | E::ReadOnly => FileError::PermissionDenied,
        other => FileError::Other(String::from(other.as_str())),
    }
}

struct Out<'o, O>(&'o mut O);

#[async_trait(?Send)]
impl<O: ShellOutput> OutputSink for Out<'_, O> {
    async fn stdout(&mut self, data: &[u8]) {
        self.0.stdout(data).await
    }
    async fn stderr(&mut self, data: &[u8]) {
        self.0.stderr(data).await
    }
}

struct Text<'o, W> {
    out: &'o mut W,
    full: bool,
}

#[async_trait(?Send)]
impl<W: TextSink> ByteSink for Text<'_, W> {
    async fn write_all(&mut self, data: &[u8]) -> IoResult<()> {
        if self.full || !self.out.write(data).await {
            self.full = true;
            return Err(IoError::BrokenPipe);
        }
        Ok(())
    }
}

pub(crate) struct Upload(FileWriter);

impl UploadSink for Upload {
    async fn write(&mut self, data: &[u8]) -> Result<(), FileError> {
        self.0.write(data).await.map_err(fs_error)
    }
    async fn commit(self) -> Result<(), FileError> {
        self.0.commit().await.map_err(fs_error)
    }
    async fn abort(self) {
        self.0.abort().await
    }
}

pub(crate) struct Download {
    reader: FileReader,
    size: Option<u64>,
}

impl DownloadSource for Download {
    fn size(&self) -> Option<u64> {
        self.size
    }
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, FileError> {
        self.reader.read(buf).await.map_err(fs_error)
    }
}

impl Station for FsStation {
    type Upload = Upload;
    type Download = Download;

    async fn exec_shell<O: ShellOutput>(&self, req: &ShellRequest<'_>, out: &mut O) -> ShellExit {
        let token = CancelToken::new();
        self.running.borrow_mut().push((req.exec_id, token.clone()));
        let result = self
            .shell
            .exec(
                ExecRequest {
                    command: req.command,
                    cwd: req.cwd,
                    env: req.env,
                    stdin: None,
                    timeout: req.timeout,
                    on_timeout: match req.on_timeout {
                        OnTimeout::Cancel => shell::session::OnTimeout::Cancel,
                        OnTimeout::Background => shell::session::OnTimeout::Background,
                    },
                    hard_timeout: req.hard_timeout,
                    max_stdout: None,
                    max_stderr: None,
                    cancel: Some(&token),
                },
                &mut Out(out),
            )
            .await;
        self.running
            .borrow_mut()
            .retain(|(id, _)| *id != req.exec_id);
        ShellExit {
            outcome: match result.outcome {
                ExecOutcome::Exited(code) => ShellOutcome::Exited((code & 0xff) as u32),
                ExecOutcome::Aborted(shell::session::AbortReason::Cancelled) => {
                    ShellOutcome::Aborted(AbortReason::User)
                }
                ExecOutcome::Aborted(shell::session::AbortReason::Timeout) => {
                    ShellOutcome::Aborted(AbortReason::Timeout)
                }
                ExecOutcome::Backgrounded(job) => ShellOutcome::Backgrounded(BackgroundShell {
                    shell_id: job.id,
                    pid: Some(job.id),
                    cwd: job.cwd,
                }),
            },
            cwd: result.cwd,
        }
    }

    async fn spawn_background(
        &self,
        req: &BackgroundRequest<'_>,
    ) -> Result<BackgroundShell, String> {
        let job = self.shell.spawn(req.command, req.cwd).await?;
        Ok(BackgroundShell {
            shell_id: job.id,
            pid: Some(job.id),
            cwd: job.cwd,
        })
    }

    async fn kill_background(&self, shell_id: u32) -> bool {
        self.shell.kill(shell_id)
    }

    async fn read_file<W: TextSink>(
        &self,
        req: &ReadRequest<'_>,
        out: &mut W,
    ) -> Result<ReadInfo, FileError> {
        let range = TextRange {
            offset: req.offset,
            limit: req.limit,
            max_bytes: Some(req.max_bytes),
        };
        let mut sink = Text { out, full: false };
        match self.shell.read_text(req.path, range, &mut sink).await {
            Ok(info) => Ok(ReadInfo {
                path: info.path,
                total_lines: info.total_lines,
                file_size: info.file_size,
                truncated: info.truncated || sink.full,
                range_applied: info.range_applied,
            }),
            Err(ReadError::NotFound) => Err(FileError::NotFound),
            Err(ReadError::Invalid(why)) => Err(FileError::Invalid(String::from(why))),
            Err(ReadError::Io(e)) => Err(fs_error(e)),
        }
    }

    async fn list_dir<D: DirSink>(&self, path: &str, out: &mut D) -> Result<String, FileError> {
        let abs = self.shell.resolve(path);
        let (_, meta) = self.shell.stat(path).await.map_err(fs_error)?;
        if !meta.is_dir() {
            return Err(FileError::Invalid(String::from("Path is not a directory")));
        }
        let mut dir = self.shell.list_dir(path).await.map_err(fs_error)?;
        while let Some(entry) = dir.next().await.map_err(fs_error)? {
            if !out.entry(&entry.name, entry.meta.is_dir()) {
                break;
            }
        }
        Ok(abs)
    }

    async fn begin_upload(&self, path: &str, _size: u64) -> Result<Upload, FileError> {
        self.shell
            .write_file(path)
            .await
            .map(Upload)
            .map_err(fs_error)
    }

    async fn open_download(&self, path: &str) -> Result<Download, FileError> {
        let (_, meta) = self.shell.stat(path).await.map_err(fs_error)?;
        if meta.is_dir() {
            return Err(FileError::Invalid(String::from(
                "Path is a directory, not a file",
            )));
        }
        let reader = self.shell.open_for_download(path).await.map_err(fs_error)?;
        // device nodes (a screenshot, a recording) have no size until they are read
        let size = (meta.size > 0).then_some(meta.size);
        Ok(Download { reader, size })
    }

    fn cancel(&self, exec_id: u32) {
        if let Some((_, token)) = self.running.borrow().iter().find(|(id, _)| *id == exec_id) {
            token.cancel();
        }
    }

    async fn dir_exists(&self, path: &str) -> bool {
        matches!(self.shell.stat(path).await, Ok((_, meta)) if meta.is_dir())
    }
}
