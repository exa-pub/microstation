//! The worker: one request at a time through the permission gate to the station; shell
//! commands and their output.
use super::*;

fn clip(text: &str, max: usize) -> String {
    let mut out = String::new();
    for c in text.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > max {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}
enum Gate {
    Allow,
    Refuse(&'static str),
    Cancelled,
}
// ---------------------------------------------------------------------------------------------
// Output of a shell command
// ---------------------------------------------------------------------------------------------

struct Output<'b, 'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
{
    b: &'b Broker<'a, C, T, M, S, P>,
    rid: &'b Rid,
    exec_id: u32,
    started: Instant,
    streams: [Utf8Stream; 2],
    sent: [u64; 2],
}

impl<C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Output<'_, '_, C, T, M, S, P>
{
    async fn send(&mut self, which: usize, text: &str) {
        let piece = self.b.cfg.output_piece;
        let mut rest = text;
        while !rest.is_empty() {
            // At most 1 MiB per stream (by default); the rest is dropped.
            let room = self.b.cfg.max_output_bytes.saturating_sub(self.sent[which]);
            if room == 0 || self.b.cancelled() {
                return;
            }
            let mut take = rest
                .len()
                .min(piece)
                .min(usize::try_from(room).unwrap_or(usize::MAX));
            while take > 0 && !rest.is_char_boundary(take) {
                take -= 1;
            }
            if take == 0 {
                return;
            }
            let (now, later) = rest.split_at(take);
            rest = later;
            self.sent[which] += take as u64;
            let json = exec::shell_output(
                self.exec_id,
                self.started.elapsed().as_millis(),
                which == 1,
                now,
            );
            self.b.client(self.rid, json).await;
        }
    }

    async fn feed(&mut self, which: usize, data: &[u8]) {
        let mut text = String::new();
        self.streams[which].push(data, &mut text);
        self.send(which, &text).await;
    }

    async fn finish(&mut self) {
        for which in 0..2 {
            let mut text = String::new();
            self.streams[which].finish(&mut text);
            self.send(which, &text).await;
        }
    }
}

impl<C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt> ShellOutput
    for Output<'_, '_, C, T, M, S, P>
{
    async fn stdout(&mut self, data: &[u8]) {
        self.feed(0, data).await;
    }

    async fn stderr(&mut self, data: &[u8]) {
        self.feed(1, data).await;
    }
}

impl<'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Broker<'a, C, T, M, S, P>
{
    pub(super) fn cancelled(&self) -> bool {
        self.st
            .borrow()
            .running
            .as_ref()
            .is_some_and(|r| r.cancelled)
    }

    // --- run ------------------------------------------------------------------------------------

    pub(super) async fn worker_loop(&self) -> Infallible {
        loop {
            let job = self
                .changed
                .until(|| {
                    let mut st = self.st();
                    let job = st.waiting.pop_front()?;
                    st.running = Some(Running {
                        rid: job.rid.clone(),
                        family: work_family(&job.work),
                        cancelled: false,
                        broken: false,
                    });
                    if let Some(open) = st.open.iter_mut().find(|o| o.rid == job.rid) {
                        open.running = true;
                    }
                    Some(job)
                })
                .await;
            self.serve(job).await;
            self.st().running = None;
            self.changed.notify();
        }
    }

    /// Completes when the running request is cancelled.
    pub(super) async fn until_cancelled(&self) {
        self.changed.until(|| self.cancelled().then_some(())).await;
    }

    async fn gate(&self, job: &Pending<S::Upload>, kind: RequestKind, description: &str) -> Gate {
        if self.cfg.never_is_final && self.st.borrow().standing == Permission::Never {
            // The local veto: whatever the server authorised.
            return Gate::Refuse(frames::TURNED_OFF);
        }
        if job.server_mode {
            // Run exactly what the server authorised; the local mode is irrelevant.
            return if job.auth.authorized() {
                Gate::Allow
            } else {
                Gate::Refuse(frames::NOT_APPROVED)
            };
        }
        match self.st.borrow().standing {
            Permission::Never => return Gate::Refuse(frames::TURNED_OFF),
            Permission::Always => return Gate::Allow,
            Permission::Ask => {}
        }
        if description.is_empty() {
            // Nothing sensible to ask about (an exec case without a handler).
            return Gate::Refuse(frames::NOT_APPROVED);
        }
        let request = PermissionRequest { kind, description };
        let asked = with_timeout(self.cfg.prompt_timeout, self.prompt.ask(&request));
        match select(asked, self.until_cancelled()).await {
            Either::Second(()) => Gate::Cancelled,
            Either::First(Ok(Decision::AllowOnce)) => Gate::Allow,
            Either::First(Ok(Decision::AllowAlways)) => {
                self.set_permission(Permission::Always);
                Gate::Allow
            }
            Either::First(Ok(Decision::Deny)) | Either::First(Err(_)) => {
                Gate::Refuse(frames::NOT_APPROVED)
            }
        }
    }

    async fn serve(&self, job: Pending<S::Upload>) {
        let family = work_family(&job.work);
        let (kind, description) = describe(&job.work);
        let id = {
            let mut st = self.st();
            st.serve_counter += 1;
            st.serve_counter
        };
        self.emit(BrokerEvent::RequestStarted {
            id,
            kind,
            description: clip(&description, 96),
        });
        // A request starts only under the mode it arrived under.
        let still_serving = self
            .cred()
            .is_some_and(|c| c.server_authoritative == job.server_mode);
        let prompt_text = if matches!(
            job.work,
            Work::Exec(ExecCall::Unsupported(_)) | Work::ExecInvalid(_)
        ) {
            String::new()
        } else {
            description
        };
        let gate = if !still_serving {
            Gate::Refuse(frames::STOPPED)
        } else {
            self.gate(&job, kind, &prompt_text).await
        };
        let rid = job.rid.clone();
        let ok = match gate {
            Gate::Allow if self.cancelled() => {
                self.close_cancelled(job, family).await;
                false
            }
            Gate::Allow => self.execute(job, id).await,
            Gate::Refuse(text) => {
                if let Work::Upload {
                    staged: Staged::Ready(sink),
                    ..
                } = job.work
                {
                    sink.abort().await;
                }
                self.push(self.refusal(&rid, family, text)).await;
                false
            }
            Gate::Cancelled => {
                self.close_cancelled(job, family).await;
                false
            }
        };
        self.emit(BrokerEvent::RequestFinished { id, ok });
    }

    /// Closes a request that was cancelled after the worker took it but before it ran.
    async fn close_cancelled(&self, job: Pending<S::Upload>, family: Family) {
        let rid = job.rid.clone();
        if let Work::Upload {
            staged: Staged::Ready(sink),
            ..
        } = job.work
        {
            sink.abort().await;
        }
        let frame = match family {
            Family::Exec => self.frame(&rid, frames::stream_close(&rid, 0), true, family),
            _ => self.refusal(&rid, family, frames::CONTEXT_CANCELED),
        };
        self.push(frame).await;
    }

    async fn execute(&self, job: Pending<S::Upload>, id: u32) -> bool {
        let rid = job.rid;
        match job.work {
            Work::ExecInvalid(text) => {
                self.push(self.refusal(&rid, Family::Exec, &text)).await;
                false
            }
            Work::Exec(call) => self.exec(&rid, call).await,
            Work::Upload { staged, path, .. } => {
                let result = match staged {
                    Staged::Ready(sink) => {
                        sink.commit().await.map_err(|e| file_error_text(&e, &path))
                    }
                    Staged::Failed(text) => Err(text),
                };
                match result {
                    Ok(()) => {
                        self.push(OutFrame {
                            rid: rid.clone(),
                            bytes: frames::file(&rid, &[], 0, true),
                            closing: true,
                            family: Family::File,
                            file: false,
                            single: true,
                        })
                        .await;
                        true
                    }
                    Err(text) => {
                        self.push(self.refusal(&rid, Family::File, &text)).await;
                        false
                    }
                }
            }
            Work::Download { path } => self.download(&rid, &path, id).await,
            Work::Discover => {
                self.push(self.refusal(
                    &rid,
                    Family::File,
                    "This device has no AI tool setup to report.",
                ))
                .await;
                false
            }
        }
    }

    // --- exec ---------------------------------------------------------------------------------

    async fn exec(&self, rid: &Rid, call: ExecCall) -> bool {
        let exec_id = {
            let mut st = self.st();
            st.exec_counter += 1;
            st.exec_counter
        };
        let started = Instant::now();
        let heartbeats = async {
            loop {
                Timer::after(self.timing().exec_heartbeat).await;
                self.push(self.frame(rid, frames::heartbeat(rid, exec_id), false, Family::Exec))
                    .await;
            }
        };
        let work = async {
            match &call {
                ExecCall::Shell(args) => self.shell(rid, exec_id, started, args).await,
                ExecCall::Background(args) => self.background(rid, exec_id, started, args).await,
                ExecCall::Read(args) => self.read(rid, exec_id, started, args).await,
                ExecCall::Ls(args) => self.ls(rid, exec_id, started, args).await,
                ExecCall::Unsupported(case) => Err((exec::unsupported_text(case), false)),
            }
        };
        let result = match select(work, heartbeats).await {
            Either::First(r) => r,
            Either::Second(never) => never,
        };
        match result {
            Ok(()) => {
                self.push(self.frame(rid, frames::stream_close(rid, exec_id), true, Family::Exec))
                    .await;
                true
            }
            Err((text, traced)) => {
                let cwd_state = match &call {
                    ExecCall::Shell(a) => Some(self.cwd_state(&a.working_directory).await),
                    ExecCall::Background(a) => Some(self.cwd_state(&a.working_directory).await),
                    _ => Some("unset"),
                };
                let unsupported = matches!(call, ExecCall::Unsupported(_));
                // A case without a handler: a throw without stack trace, then also a close.
                self.push(self.frame(
                    rid,
                    frames::throw(rid, exec_id, &text, traced, cwd_state),
                    !unsupported,
                    Family::Exec,
                ))
                .await;
                if unsupported {
                    self.push(self.frame(
                        rid,
                        frames::stream_close(rid, exec_id),
                        true,
                        Family::Exec,
                    ))
                    .await;
                }
                false
            }
        }
    }

    async fn cwd_state(&self, dir: &str) -> &'static str {
        if dir.is_empty() || self.station.dir_exists(dir).await {
            "exists"
        } else {
            "missing"
        }
    }

    pub(super) async fn client(&self, rid: &Rid, json: Vec<u8>) {
        self.push(self.frame(rid, frames::client(rid, &json), false, Family::Exec))
            .await;
    }

    async fn shell(
        &self,
        rid: &Rid,
        exec_id: u32,
        started: Instant,
        args: &exec::ShellArgs,
    ) -> core::result::Result<(), (String, bool)> {
        let ms = || started.elapsed().as_millis();
        if args.has_denylist {
            // The denylist cannot be evaluated against the station's shell dialect, and a
            // command that cannot be checked reliably must be rejected.
            let reason = "This computer cannot check commands against the administrator's denylist, so the command was not run.";
            self.client(
                rid,
                exec::shell_rejected(
                    exec_id,
                    ms(),
                    false,
                    &args.command,
                    &args.working_directory,
                    reason,
                ),
            )
            .await;
            return Ok(());
        }
        if let Some(policy) = args.sandbox.filter(|p| p.is_workspace()) {
            // Never run a sandboxed request unsandboxed.
            self.client(
                rid,
                exec::sandbox_unsupported(
                    exec_id,
                    ms(),
                    false,
                    &args.command,
                    &args.working_directory,
                    policy,
                ),
            )
            .await;
            return Ok(());
        }
        let with_policy =
            !(args.skip_approval && args.sandbox.is_none_or(|p| p == Sandbox::Unspecified));
        self.client(rid, exec::shell_start(exec_id, ms(), with_policy))
            .await;
        let positive = |v: i64| {
            u64::try_from(v)
                .ok()
                .filter(|v| *v > 0)
                .map(Duration::from_millis)
        };
        let hard_timeout = args.hard_timeout_ms.and_then(positive);
        let timeout = match positive(args.timeout_ms) {
            Some(t) => Some(t),
            None if args.is_background
                || args.timeout_behavior == TimeoutBehavior::Background
                || hard_timeout.is_some() =>
            {
                None
            }
            None => Some(self.cfg.shell_timeout),
        };
        let request = ShellRequest {
            exec_id,
            command: &args.command,
            cwd: (!args.working_directory.is_empty()).then_some(args.working_directory.as_str()),
            env: &[("CURSOR_AGENT", "1"), ("SAND_AGENT", "1")],
            timeout,
            on_timeout: if args.timeout_behavior == TimeoutBehavior::Background {
                OnTimeout::Background
            } else {
                OnTimeout::Cancel
            },
            hard_timeout,
            description: (!args.description.is_empty()).then_some(args.description.as_str()),
        };
        let mut out = Output {
            b: self,
            rid,
            exec_id,
            started,
            streams: [Utf8Stream::default(), Utf8Stream::default()],
            sent: [0, 0],
        };
        let give_up = async {
            self.until_cancelled().await;
            self.station.cancel(exec_id);
            Timer::after(self.timing().cancel_grace).await;
        };
        let exit = match select(self.station.exec_shell(&request, &mut out), give_up).await {
            Either::First(exit) => Some(exit),
            Either::Second(()) => None,
        };
        out.finish().await;
        let json = match exit {
            Some(exit) => match exit.outcome {
                ShellOutcome::Exited(code) => {
                    exec::shell_exit(exec_id, ms(), code, &exit.cwd, None)
                }
                ShellOutcome::Aborted(reason) => {
                    exec::shell_exit(exec_id, ms(), u32::MAX, &exit.cwd, Some(reason))
                }
                ShellOutcome::Backgrounded(job) => exec::shell_backgrounded(
                    exec_id,
                    ms(),
                    job.shell_id,
                    &args.command,
                    &job.cwd,
                    job.pid,
                    ms(),
                ),
            },
            // The command did not stop in time; its future is gone.
            None => exec::shell_exit(
                exec_id,
                ms(),
                u32::MAX,
                &self.cfg.local_root,
                Some(AbortReason::User),
            ),
        };
        self.client(rid, json).await;
        Ok(())
    }

    async fn background(
        &self,
        rid: &Rid,
        exec_id: u32,
        started: Instant,
        args: &exec::BackgroundArgs,
    ) -> core::result::Result<(), (String, bool)> {
        let ms = || started.elapsed().as_millis();
        if args.has_denylist {
            let reason = "This computer cannot check commands against the administrator's denylist, so the command was not run.";
            self.client(
                rid,
                exec::shell_rejected(
                    exec_id,
                    ms(),
                    true,
                    &args.command,
                    &args.working_directory,
                    reason,
                ),
            )
            .await;
            return Ok(());
        }
        if let Some(policy) = args.sandbox.filter(|p| p.is_workspace()) {
            self.client(
                rid,
                exec::sandbox_unsupported(
                    exec_id,
                    ms(),
                    true,
                    &args.command,
                    &args.working_directory,
                    policy,
                ),
            )
            .await;
            return Ok(());
        }
        let request = BackgroundRequest {
            command: &args.command,
            cwd: (!args.working_directory.is_empty()).then_some(args.working_directory.as_str()),
            description: (!args.description.is_empty()).then_some(args.description.as_str()),
        };
        let json = match self.station.spawn_background(&request).await {
            Ok(job) => exec::background_success(
                exec_id,
                ms(),
                job.shell_id,
                &args.command,
                &job.cwd,
                job.pid,
            ),
            Err(error) => exec::background_error(
                exec_id,
                ms(),
                &args.command,
                &args.working_directory,
                &error,
            ),
        };
        self.client(rid, json).await;
        Ok(())
    }
}
