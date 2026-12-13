//! File requests: read, list, the tree for discovery, download.
use super::*;

struct ReadSink {
    json: exec::ReadSuccess,
    utf8: Utf8Stream,
    taken: u64,
    cap: u64,
    overflow: bool,
}

impl TextSink for ReadSink {
    async fn write(&mut self, text: &[u8]) -> bool {
        let room = self.cap.saturating_sub(self.taken);
        let take = (text.len() as u64).min(room) as usize;
        if take < text.len() {
            self.overflow = true;
        }
        let mut decoded = String::new();
        self.utf8.push(&text[..take], &mut decoded);
        self.json.push(&decoded);
        self.taken += take as u64;
        !self.overflow
    }
}

impl<'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Broker<'a, C, T, M, S, P>
{
    pub(super) async fn read(
        &self,
        rid: &Rid,
        exec_id: u32,
        started: Instant,
        args: &exec::ReadArgs,
    ) -> core::result::Result<(), (String, bool)> {
        let cap = self.cfg.max_read_bytes as u64;
        let max_bytes = args.max_chars.map_or(cap, |m| m.min(cap));
        let request = ReadRequest {
            path: &args.path,
            offset: args.offset,
            limit: args.limit,
            max_bytes,
        };
        let mut sink = ReadSink {
            json: exec::ReadSuccess::begin(exec_id),
            utf8: Utf8Stream::default(),
            taken: 0,
            cap: max_bytes,
            overflow: false,
        };
        let result = match select(
            self.station.read_file(&request, &mut sink),
            self.until_cancelled(),
        )
        .await
        {
            Either::First(r) => r,
            Either::Second(()) => return Err((frames::CONTEXT_CANCELED.into(), true)),
        };
        let ms = started.elapsed().as_millis();
        let json = match result {
            Ok(info) => {
                let mut tail = String::new();
                sink.utf8.finish(&mut tail);
                sink.json.push(&tail);
                sink.json.finish(
                    ms,
                    &info.path,
                    info.total_lines,
                    info.file_size,
                    info.truncated || sink.overflow,
                    info.range_applied,
                )
            }
            Err(FileError::NotFound) => {
                exec::read_failure(exec_id, ms, "fileNotFound", &args.path, "", "")
            }
            Err(FileError::PermissionDenied) => {
                exec::read_failure(exec_id, ms, "permissionDenied", &args.path, "", "")
            }
            Err(FileError::Invalid(reason)) => {
                exec::read_failure(exec_id, ms, "invalidFile", &args.path, "reason", &reason)
            }
            Err(FileError::Other(error)) => {
                exec::read_failure(exec_id, ms, "error", &args.path, "error", &error)
            }
            Err(FileError::OutsideRoot) => {
                return Err((file_error_text(&FileError::OutsideRoot, &args.path), true))
            }
        };
        self.client(rid, json).await;
        Ok(())
    }

    pub(super) async fn ls(
        &self,
        rid: &Rid,
        exec_id: u32,
        started: Instant,
        args: &exec::LsArgs,
    ) -> core::result::Result<(), (String, bool)> {
        let ms = || started.elapsed().as_millis();
        if let Some(policy) = args.sandbox.filter(|p| p.is_workspace()) {
            let _ = policy;
            self.client(
                rid,
                exec::ls_error(
                    exec_id,
                    ms(),
                    &args.path,
                    "Sandbox binary path was not configured",
                ),
            )
            .await;
            return Ok(());
        }
        let timeout = args
            .timeout_ms
            .map_or(self.cfg.ls_timeout, Duration::from_millis);
        let deadline = Instant::now() + timeout;
        let listing = select(
            self.list_tree(&args.path, &args.ignore, deadline),
            self.until_cancelled(),
        );
        let json = match listing.await {
            Either::Second(()) => return Err((frames::CONTEXT_CANCELED.into(), true)),
            Either::First(Ok((tree, timed_out))) => exec::ls_tree(exec_id, ms(), timed_out, &tree),
            Either::First(Err(FileError::OutsideRoot)) => {
                return Err((file_error_text(&FileError::OutsideRoot, &args.path), true))
            }
            Either::First(Err(FileError::NotFound)) => exec::ls_error(
                exec_id,
                ms(),
                &args.path,
                &format!("Path does not exist: {}", args.path),
            ),
            Either::First(Err(FileError::Invalid(_))) => exec::ls_error(
                exec_id,
                ms(),
                &args.path,
                &format!("Path is not a directory: {}", args.path),
            ),
            Either::First(Err(e)) => exec::ls_error(exec_id, ms(), &args.path, &e.to_string()),
        };
        self.client(rid, json).await;
        Ok(())
    }

    /// Lists a directory tree breadth-first until the name budget or the deadline is used up.
    /// Directories that could not be visited any more are left unprocessed; empty directories
    /// are left out.
    async fn list_tree(
        &self,
        path: &str,
        ignore: &[String],
        deadline: Instant,
    ) -> core::result::Result<(TreeNode, bool), FileError> {
        struct Rec {
            abs: String,
            parent: usize,
            dirs: Vec<usize>,
            files: Vec<String>,
            processed: bool,
        }
        struct Collect<'i> {
            ignore: &'i [String],
            budget: &'i mut usize,
            dirs: Vec<String>,
            files: Vec<String>,
        }
        impl DirSink for Collect<'_> {
            fn entry(&mut self, name: &str, is_dir: bool) -> bool {
                if self.ignore.iter().any(|p| exec::glob_match(p, name)) {
                    return true;
                }
                if *self.budget < name.len() {
                    *self.budget = 0;
                    return false;
                }
                *self.budget -= name.len();
                if is_dir {
                    self.dirs.push(name.into());
                } else {
                    self.files.push(name.into());
                }
                true
            }
        }
        let mut budget = self.cfg.ls_name_budget;
        let mut recs: Vec<Rec> = Vec::new();
        let mut timed_out = false;
        let mut next = 0usize;
        // The root: its listing decides success or failure of the whole request.
        let mut collect = Collect {
            ignore,
            budget: &mut budget,
            dirs: Vec::new(),
            files: Vec::new(),
        };
        let left = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or(Duration::from_ticks(0));
        let root_abs = match with_timeout(left, self.station.list_dir(path, &mut collect)).await {
            Ok(r) => r?,
            Err(_) => {
                return Ok((
                    TreeNode {
                        abs_path: path.into(),
                        ..Default::default()
                    },
                    true,
                ))
            }
        };
        let (mut dirs, mut files) = (collect.dirs, collect.files);
        recs.push(Rec {
            abs: root_abs,
            parent: usize::MAX,
            dirs: Vec::new(),
            files: Vec::new(),
            processed: true,
        });
        loop {
            dirs.sort();
            files.sort();
            let base = recs[next].abs.trim_end_matches('/').to_string();
            recs[next].files = files;
            for name in dirs {
                let child = recs.len();
                recs.push(Rec {
                    abs: format!("{base}/{name}"),
                    parent: next,
                    dirs: Vec::new(),
                    files: Vec::new(),
                    processed: false,
                });
                recs[next].dirs.push(child);
            }
            // The next directory to visit, in breadth-first order.
            next += 1;
            let mut listed = None;
            while next < recs.len() && budget > 0 && recs.len() < 512 {
                let Some(left) = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| d.as_ticks() > 0)
                else {
                    timed_out = true;
                    break;
                };
                let mut collect = Collect {
                    ignore,
                    budget: &mut budget,
                    dirs: Vec::new(),
                    files: Vec::new(),
                };
                let abs = recs[next].abs.clone();
                match with_timeout(left, self.station.list_dir(&abs, &mut collect)).await {
                    Ok(Ok(_)) => {
                        recs[next].processed = true;
                        listed = Some((collect.dirs, collect.files));
                        break;
                    }
                    // Unreadable subdirectories stay unprocessed.
                    Ok(Err(_)) => next += 1,
                    Err(_) => {
                        timed_out = true;
                        break;
                    }
                }
            }
            match listed {
                Some((d, f)) => {
                    dirs = d;
                    files = f;
                }
                None => break,
            }
        }
        // Assemble the tree bottom-up (children always have larger indices than their parent).
        let mut nodes: Vec<Option<TreeNode>> = recs
            .iter()
            .map(|r| {
                Some(TreeNode {
                    abs_path: r.abs.clone(),
                    dirs: Vec::new(),
                    files: Vec::new(),
                    processed: r.processed,
                })
            })
            .collect();
        for i in (0..recs.len()).rev() {
            let Some(mut node) = nodes[i].take() else {
                continue;
            };
            node.files = core::mem::take(&mut recs[i].files);
            // Children were attached already (they have larger indices); keep their order.
            node.dirs.reverse();
            let parent = recs[i].parent;
            if parent == usize::MAX {
                return Ok((node, timed_out));
            }
            let empty = node.processed && node.dirs.is_empty() && node.files.is_empty();
            if !empty {
                if let Some(p) = nodes[parent].as_mut() {
                    p.dirs.push(node);
                }
            }
        }
        Ok((
            TreeNode {
                abs_path: path.into(),
                ..Default::default()
            },
            timed_out,
        ))
    }

    // --- download -----------------------------------------------------------------------------

    pub(super) async fn download(&self, rid: &Rid, path: &str, id: u32) -> bool {
        let mut source = match self.station.open_download(path).await {
            Ok(s) => s,
            Err(e) => {
                self.push(self.refusal(rid, Family::File, &file_error_text(&e, path)))
                    .await;
                return false;
            }
        };
        let total = source.size();
        if total.is_some_and(|t| t > self.cfg.max_download_bytes) {
            let text = format!(
                "File is {}, which exceeds this device's {} limit for transferring a single file. Use a shell command (head, tail, grep) to extract just what you need.",
                human_size(total.unwrap_or(0)),
                human_size(self.cfg.max_download_bytes)
            );
            self.push(self.refusal(rid, Family::File, &text)).await;
            return false;
        }
        let chunk_size = self.cfg.download_chunk;
        let mut sent = 0u64;
        let mut seq = 0u32;
        // One byte read ahead tells whether a full chunk was the last one.
        let mut ahead: Option<u8> = None;
        loop {
            let broken = self.st.borrow().running.as_ref().is_some_and(|r| r.broken);
            if broken {
                // The submit loop already closed the request with the "partial file" error.
                return false;
            }
            if self.cancelled() {
                self.push(self.refusal(rid, Family::File, frames::CONTEXT_CANCELED))
                    .await;
                return false;
            }
            let mut chunk = frames::FileChunk::new(rid, chunk_size);
            let mut filled = 0;
            if let Some(b) = ahead.take() {
                chunk.space()[0] = b;
                filled = 1;
            }
            let mut eof = false;
            let mut failure = None;
            while filled < chunk_size {
                match source.read(&mut chunk.space()[filled..]).await {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => filled += n.min(chunk_size - filled),
                    Err(e) => {
                        failure = Some(e);
                        break;
                    }
                }
            }
            if failure.is_none() && !eof {
                if total.is_some_and(|t| sent + filled as u64 >= t) {
                    eof = true;
                } else {
                    let mut one = [0u8; 1];
                    match source.read(&mut one).await {
                        Ok(0) => eof = true,
                        Ok(_) => ahead = Some(one[0]),
                        Err(e) => failure = Some(e),
                    }
                }
            }
            if let Some(e) = failure {
                self.push(self.refusal(rid, Family::File, &file_error_text(&e, path)))
                    .await;
                return false;
            }
            sent += filled as u64;
            if sent > self.cfg.max_download_bytes {
                let text = format!(
                    "The file grew beyond this device's {} transfer limit.",
                    human_size(self.cfg.max_download_bytes)
                );
                self.push(self.refusal(rid, Family::File, &text)).await;
                return false;
            }
            let bytes = chunk.finish(filled, seq, eof);
            self.push(OutFrame {
                rid: rid.clone(),
                bytes,
                closing: eof,
                family: Family::File,
                file: true,
                single: eof && seq == 0,
            })
            .await;
            self.emit(BrokerEvent::DownloadProgress { id, sent, total });
            if eof {
                return true;
            }
            seq += 1;
        }
    }
}
