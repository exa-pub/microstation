//! Polling for queued requests and their admission: stream-parsed, checked against what is
//! known, uploads staged.
use super::*;

fn hash_id(id: &str) -> u64 {
    // FNV-1a
    id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
/// `kind` of a Messages / desktop-MCP operation, if the JSON is an object that names one.
fn op_kind(op_json: Option<&[u8]>) -> Option<String> {
    match json::extract(op_json?, &["kind"], 64).ok()?.pop()? {
        Some(Scalar::Str(kind)) => Some(kind),
        _ => None,
    }
}

const MESSAGES_KINDS: [&str; 8] = [
    "find-chats",
    "items",
    "search",
    "activity",
    "send",
    "check-permissions",
    "fetch-attachment",
    "find-contacts",
];
const MCP_KINDS: [&str; 3] = ["load_and_list", "call_tool", "read_resource"];
// ---------------------------------------------------------------------------------------------
// Admission of polled requests
// ---------------------------------------------------------------------------------------------

struct Staging<U> {
    rid: Rid,
    path: String,
    total: u64,
    received: u64,
    reported: u64,
    sink: Option<U>,
    error: Option<String>,
}

struct Admit<'b, 'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
{
    b: &'b Broker<'a, C, T, M, S, P>,
    server_mode: bool,
    /// Requests cancelled in this poll before they arrived.
    cancelled: Vec<String>,
    upload: Option<Staging<S::Upload>>,
}

impl<C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Admit<'_, '_, C, T, M, S, P>
{
    fn seen(&self, queue_id: &str) -> bool {
        self.b.st.borrow().seen.contains(&hash_id(queue_id))
    }

    /// Whether a request with this id would be queued (rules 4–6 of the admission order).
    fn admissible(&self, queue_id: &str, rid: &str) -> bool {
        !rid.is_empty()
            && !self.seen(queue_id)
            && !self.cancelled.iter().any(|c| c == rid)
            && !self.b.is_known(rid)
            && !self.b.is_full()
    }

    /// The poll response ended (or broke off): an upload that was arriving is abandoned.
    async fn finish(&mut self) {
        if let Some(staging) = self.upload.take() {
            self.b.close_request(&staging.rid);
            if let Some(sink) = staging.sink {
                sink.abort().await;
            }
        }
    }

    fn cancel(&mut self, rid: &str) -> Option<Pending<S::Upload>> {
        let mut st = self.b.st();
        if let Some(at) = st.waiting.iter().position(|p| &*p.rid == rid) {
            return st.waiting.remove(at);
        }
        match st.running.as_mut().filter(|r| &*r.rid == rid) {
            Some(running) => running.cancelled = true,
            None => self.cancelled.push(rid.into()),
        }
        None
    }

    async fn stage_empty(&self, path: &str) -> Staged<S::Upload> {
        match self.b.station.begin_upload(path, 0).await {
            Ok(sink) => Staged::Ready(sink),
            Err(e) => Staged::Failed(file_error_text(&e, path)),
        }
    }
}

impl<C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt> PollHandler
    for Admit<'_, '_, C, T, M, S, P>
{
    async fn upload_begin(
        &mut self,
        queue_id: &str,
        request_id: &str,
        path: &str,
        size: u64,
    ) -> bool {
        let b = self.b;
        let rid: Rid = Rc::from(request_id);
        let mut staging = Staging {
            rid: rid.clone(),
            path: path.into(),
            total: size,
            received: 0,
            reported: 0,
            sink: None,
            error: None,
        };
        let local_never = (!self.server_mode || b.cfg.never_is_final)
            && b.st.borrow().standing == Permission::Never;
        if !self.admissible(queue_id, request_id) || local_never {
            // Not going to be stored: let the bytes pass by.
            self.upload = Some(staging);
            return false;
        }
        if path.is_empty() {
            staging.error = Some("The upload arrived without a path and was not stored.".into());
        } else if size > b.cfg.max_upload_bytes {
            staging.error = Some(format!(
                "This device accepts files up to {}; this one is {}. Send a smaller file, or split it into parts.",
                human_size(b.cfg.max_upload_bytes),
                human_size(size)
            ));
        } else {
            // The request is alive from now on, although its frame is still arriving.
            b.open_request(&rid);
            match b.station.begin_upload(path, size).await {
                Ok(sink) => staging.sink = Some(sink),
                Err(e) => staging.error = Some(file_error_text(&e, path)),
            }
        }
        let wanted = staging.sink.is_some();
        self.upload = Some(staging);
        wanted
    }

    async fn upload_data(&mut self, data: &[u8]) -> bool {
        let Some(staging) = self.upload.as_mut() else {
            return false;
        };
        let Some(sink) = staging.sink.as_mut() else {
            return false;
        };
        if let Err(e) = sink.write(data).await {
            staging.error = Some(file_error_text(&e, &staging.path));
            if let Some(sink) = staging.sink.take() {
                sink.abort().await;
            }
            return false;
        }
        staging.received += data.len() as u64;
        if staging.received - staging.reported >= 64 * 1024 || staging.received == staging.total {
            staging.reported = staging.received;
            self.b.emit(BrokerEvent::UploadProgress {
                path: staging.path.clone(),
                received: staging.received,
                total: staging.total,
            });
        }
        true
    }

    async fn request(&mut self, incoming: Incoming) {
        let b = self.b;
        let staging = match &incoming.kind {
            IncomingKind::Upload { had_data: true, .. } => self.upload.take(),
            _ => None,
        };
        // Everything received is acknowledged by the next poll, repeats included.
        let repeat = {
            let mut st = b.st();
            st.acks.push(incoming.queue_id.clone());
            let hash = hash_id(&incoming.queue_id);
            let repeat = st.seen.contains(&hash);
            if !repeat {
                st.seen.push_back(hash);
                while st.seen.len() > b.cfg.dedup_window.max(1) {
                    st.seen.pop_front();
                }
            }
            repeat
        };
        let rid: Rid = Rc::from(incoming.request_id.as_str());
        let abandon = |staging: Option<Staging<S::Upload>>| async move {
            if let Some(s) = staging {
                if let Some(sink) = s.sink {
                    sink.abort().await;
                }
            }
        };
        if repeat {
            abandon(staging).await;
            return;
        }
        // 1. cancel  2. retire_approval
        match incoming.kind {
            IncomingKind::Cancel => {
                if let Some(pending) = self.cancel(&incoming.request_id) {
                    let family = work_family(&pending.work);
                    if let Work::Upload {
                        staged: Staged::Ready(sink),
                        ..
                    } = pending.work
                    {
                        sink.abort().await;
                    }
                    b.push_now(b.refusal(&pending.rid, family, frames::CANCELLED_BEFORE_START));
                } else {
                    b.changed.notify();
                }
                return;
            }
            IncomingKind::RetireApproval => return,
            _ => {}
        }
        // 3. frames this client does not understand
        let (family, unrecognized) = match &incoming.kind {
            IncomingKind::Unknown | IncomingKind::PutFileToUrl | IncomingKind::GetFileFromUrl => {
                (Family::Exec, true)
            }
            IncomingKind::Exec { .. } => (Family::Exec, false),
            IncomingKind::Upload { .. } | IncomingKind::Download { .. } => (Family::File, false),
            IncomingKind::DiscoverAiTool { source } => {
                (Family::File, source != "claude_code" && source != "codex")
            }
            IncomingKind::MessagesOp {
                op_json,
                draft_card,
            } => {
                let kind = op_kind(op_json.as_deref());
                (
                    Family::Messages {
                        draft_card: *draft_card,
                    },
                    !kind.is_some_and(|k| MESSAGES_KINDS.contains(&k.as_str())),
                )
            }
            IncomingKind::LocalTool { .. } => (Family::LocalTool, false),
            IncomingKind::DesktopMcpOp { op_json } => {
                let kind = op_kind(op_json.as_deref());
                (
                    Family::Mcp,
                    !kind.is_some_and(|k| MCP_KINDS.contains(&k.as_str())),
                )
            }
            IncomingKind::Cancel | IncomingKind::RetireApproval => return,
        };
        if incoming.request_id.is_empty() {
            abandon(staging).await;
            return;
        }
        if unrecognized {
            b.push_now(b.refusal(&rid, family, frames::UNKNOWN_FRAME));
            return;
        }
        // 4. cancelled earlier in the same poll
        if self.cancelled.contains(&incoming.request_id) {
            abandon(staging).await;
            b.push_now(b.refusal(&rid, family, frames::CANCELLED_BEFORE_START));
            return;
        }
        // 5. already waiting or running
        if b.is_known(&incoming.request_id) {
            abandon(staging).await;
            return;
        }
        // Kinds this computer never serves are answered at once.
        match &incoming.kind {
            IncomingKind::LocalTool { tool_id } => {
                b.push_now(b.refusal(&rid, family, &frames::no_local_tool(tool_id)));
                return;
            }
            IncomingKind::DesktopMcpOp { .. } => {
                b.push_now(b.refusal(&rid, family, frames::NO_MCP_HOST));
                return;
            }
            IncomingKind::MessagesOp { op_json, .. } => {
                // A send that would need consent is answered with a refused consent.
                let send = op_kind(op_json.as_deref()).as_deref() == Some("send");
                if send && !incoming.auth.has_approval_id {
                    b.push_now(b.frame(
                        &rid,
                        frames::messages_consent_refused(&rid, frames::MESSAGES_OFF),
                        true,
                        family,
                    ));
                } else {
                    b.push_now(b.refusal(&rid, family, frames::MESSAGES_OFF));
                }
                return;
            }
            _ => {}
        }
        // 6. no room
        if b.is_full() {
            abandon(staging).await;
            b.push_now(b.refusal(&rid, family, frames::BUSY));
            return;
        }
        // 7. queue it
        let work = match incoming.kind {
            IncomingKind::Exec { json: Some(json) } => match exec::parse_exec(&json) {
                Ok(call) => Work::Exec(call),
                Err(e) => Work::ExecInvalid(format!("The exec request could not be parsed: {e}")),
            },
            IncomingKind::Exec { json: None } => Work::ExecInvalid(format!(
                "The request is larger than this device accepts ({}); send a shorter command.",
                human_size(b.cfg.max_request_json as u64)
            )),
            IncomingKind::Upload {
                path,
                size,
                had_data,
            } => {
                let local_never = (!self.server_mode || b.cfg.never_is_final)
                    && b.st.borrow().standing == Permission::Never;
                let staged = match staging {
                    Some(Staging {
                        error: Some(text),
                        sink,
                        ..
                    }) => {
                        if let Some(sink) = sink {
                            sink.abort().await;
                        }
                        Staged::Failed(text)
                    }
                    Some(Staging {
                        sink: Some(sink), ..
                    }) => Staged::Ready(sink),
                    // Skipped because local tools are off: the gate refuses it anyway.
                    Some(_) => Staged::Failed("The upload was not stored.".into()),
                    None if had_data => Staged::Failed("The upload was not stored.".into()),
                    None if local_never => Staged::Failed("The upload was not stored.".into()),
                    None => self.stage_empty(&path).await,
                };
                Work::Upload { path, size, staged }
            }
            IncomingKind::Download { path } => Work::Download { path },
            IncomingKind::DiscoverAiTool { .. } => Work::Discover,
            _ => return,
        };
        b.open_request(&rid);
        b.st().waiting.push_back(Pending {
            rid,
            work,
            auth: incoming.auth,
            server_mode: self.server_mode,
        });
        b.changed.notify();
    }
}

impl<'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Broker<'a, C, T, M, S, P>
{
    pub(super) async fn poll_loop(&self) -> Infallible {
        let mut backoff = Backoff::new(self.timing().poll_backoff);
        let mut long_deadline = false;
        let mut retry_at: Option<Instant> = None;
        let mut safety_at = Instant::now() + self.timing().safety_poll;
        loop {
            let cred = self.wait_cred().await;
            // Wait for a reason to poll: asked for (even during a backoff), the backoff is
            // over, or the safety interval has passed.
            let due = retry_at.map_or(safety_at, |r| r.min(safety_at));
            let wait = due
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::from_ticks(0));
            let asked = self
                .changed
                .until_timeout(wait, || {
                    let st = self.st.borrow();
                    (st.poll_wanted || st.cred.is_none()).then_some(())
                })
                .await
                .is_some();
            if self.st.borrow().cred.is_none() {
                continue;
            }
            let _ = asked;
            let (acks, net_gen) = {
                let mut st = self.st();
                st.poll_wanted = false;
                (st.acks.clone(), st.net_gen)
            };
            let deadline = if long_deadline {
                self.timing().poll_long_deadline
            } else {
                self.timing().poll_deadline
            };
            let abandoned = self
                .changed
                .until(|| (self.st.borrow().net_gen != net_gen).then_some(()));
            let result = match select(self.poll_once(&cred, &acks, deadline), abandoned).await {
                Either::First(r) => r,
                Either::Second(()) => Err(Error::Cancelled),
            };
            safety_at = Instant::now() + self.timing().safety_poll;
            match result {
                Ok(delivered) => {
                    backoff.reset();
                    long_deadline = false;
                    retry_at = None;
                    let mut st = self.st();
                    // The acknowledgements were delivered with this poll.
                    st.acks.retain(|a| !acks.contains(a));
                    if delivered > 0 || !st.acks.is_empty() {
                        // Again at once: deliver the new acknowledgements and drain the queue.
                        st.poll_wanted = true;
                    }
                }
                Err(e) => {
                    if e.is_code(Code::Unauthenticated) {
                        self.reject_cred(&cred.value);
                        self.forget_cached().await;
                    }
                    // The poll after one that ran out of time gets the long deadline.
                    long_deadline = e == Error::Timeout || e.is_code(Code::DeadlineExceeded);
                    let delay = backoff.next();
                    log::info!("poll failed ({e}); next try in {} ms", delay.as_millis());
                    retry_at = Some(Instant::now() + delay);
                }
            }
        }
    }

    /// One poll. Returns how many queue items the response held.
    async fn poll_once(&self, cred: &Cred, acks: &[String], deadline: Duration) -> Result<u32> {
        let req = pb::PollGrokBotUserComputerRequestsRequest {
            machine_id: self.machine_id.clone(),
            credential: cred.value.to_string(),
            ack_ids: acks.to_vec(),
            limit: self.cfg.poll_limit,
        };
        let body = req.encode_to_vec();
        drop(req);
        let mut lease = self.session.pool().acquire().await;
        let opts = CallOpts {
            timeout: Some(deadline),
            ..CallOpts::default()
        };
        let path = pb::grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS;
        self.session
            .rpc()
            .open_unary(
                &mut lease,
                &Auth::Computer,
                path,
                &mut body.as_slice(),
                &opts,
                &mut CallMeta::default(),
            )
            .await?;
        drop(body);
        // From here on only the inactivity timeout applies: the response may carry a file.
        let limits = PollLimits {
            max_json: self.cfg.max_request_json,
            max_text: 1024,
        };
        let mut admit = Admit {
            b: self,
            server_mode: cred.server_authoritative,
            cancelled: Vec::new(),
            upload: None,
        };
        let walked = walk_poll(&mut *lease, &limits, &mut admit).await;
        if walked.is_err() {
            lease.close();
        }
        admit.finish().await;
        walked
    }

    // --- submit loop --------------------------------------------------------------------------
}
