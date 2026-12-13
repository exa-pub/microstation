//! Response frames: queued, sent in Submit batches with the retry rules for closing frames,
//! and the keep-alives of requests that have nothing else to say.
use super::*;

/// The body of a Submit request, written frame by frame without assembling it.
pub(super) struct SubmitBody<'b> {
    head: Vec<u8>,
    frames: Vec<&'b [u8]>,
}

impl<'b> SubmitBody<'b> {
    pub(super) fn new(machine_id: &str, credential: &str, frames: Vec<&'b [u8]>) -> Self {
        let mut head = Vec::with_capacity(machine_id.len() + credential.len() + 8);
        put_str(&mut head, 1, machine_id);
        put_str(&mut head, 2, credential);
        Self { head, frames }
    }
}

impl RequestBody for SubmitBody<'_> {
    fn content_length(&self) -> Option<u64> {
        Some(
            (self.head.len()
                + self
                    .frames
                    .iter()
                    .map(|f| len_field_size(3, f.len()))
                    .sum::<usize>()) as u64,
        )
    }

    async fn write_to<W: BodyWrite>(&mut self, out: &mut W) -> Result<()> {
        out.write(&self.head).await?;
        for frame in &self.frames {
            let mut prefix = Vec::with_capacity(8);
            put_tag(&mut prefix, 3, 2);
            put_varint(&mut prefix, frame.len() as u64);
            out.write(&prefix).await?;
            out.write(frame).await?;
        }
        Ok(())
    }
}

impl<'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Broker<'a, C, T, M, S, P>
{
    /// Queues a response frame without waiting for room (refusals at admission, closing frames
    /// of cancelled work: small, and bounded by what a poll can deliver).
    pub(super) fn push_now(&self, frame: OutFrame) {
        {
            let mut st = self.st();
            st.outbox_bytes += frame.bytes.len();
            st.outbox.push_back(frame);
        }
        self.changed.notify();
    }

    /// Queues a response frame, waiting while the outbox is full (back-pressure on the worker).
    /// File chunks go one at a time: the next one waits until the previous one was accepted,
    /// and is dropped if that one was lost.
    pub(super) async fn push(&self, frame: OutFrame) {
        let size = frame.bytes.len();
        let cap = self.cfg.outbox_bytes;
        self.changed
            .until(|| {
                let st = self.st.borrow();
                let used = st.outbox_bytes + st.inflight_bytes;
                // One frame always fits, whatever its size.
                let file_pending =
                    frame.file && (st.file_inflight || st.outbox.iter().any(|f| f.file));
                ((used == 0 || used + size <= cap) && !file_pending).then_some(())
            })
            .await;
        if frame.file && self.st.borrow().running.as_ref().is_some_and(|r| r.broken) {
            return;
        }
        self.push_now(frame);
    }

    pub(super) fn frame(
        &self,
        rid: &Rid,
        bytes: Vec<u8>,
        closing: bool,
        family: Family,
    ) -> OutFrame {
        OutFrame {
            rid: rid.clone(),
            bytes,
            closing,
            family,
            file: false,
            single: false,
        }
    }

    /// The closing frame that tells the agent `text`, in the form of the request's kind.
    pub(super) fn refusal(&self, rid: &Rid, family: Family, text: &str) -> OutFrame {
        let bytes = match family {
            Family::Exec => frames::throw(rid, 0, text, false, None),
            Family::File => frames::file_error(rid, text),
            Family::Messages { draft_card } => {
                // For a draft card the desktop sends a code instead of the sentence.
                let code = match text {
                    frames::MESSAGES_OFF => Some("messages_disabled"),
                    frames::CANCELLED_BEFORE_START => Some("messages_send_cancelled"),
                    frames::STOPPED => Some("messages_local_exec_closing"),
                    frames::BUSY => Some("messages_local_exec_busy"),
                    _ => None,
                };
                frames::messages_error(rid, code.filter(|_| draft_card).unwrap_or(text))
            }
            Family::LocalTool => frames::local_tool_failed(rid, text),
            Family::Mcp => frames::desktop_mcp_error(rid, text),
        };
        self.frame(rid, bytes, true, family)
    }

    pub(super) async fn submit(&self, mut body: SubmitBody<'_>, timeout: Duration) -> Result<u32> {
        let mut lease = self.session.pool().acquire().await;
        let opts = CallOpts {
            timeout: Some(timeout),
            max_response: 1024,
            ..CallOpts::default()
        };
        let raw = self
            .session
            .rpc()
            .unary_bytes(
                &mut lease,
                &Auth::Computer,
                pb::grok_bot_service::SUBMIT_GROK_BOT_USER_COMPUTER_RESPONSES,
                &mut body,
                &opts,
                &mut CallMeta::default(),
            )
            .await?;
        let resp = pb::SubmitGrokBotUserComputerResponsesResponse::decode(raw.as_slice())
            .map_err(|_| Error::Protocol(crate::error::ProtocolError::BadProto))?;
        Ok(resp.accepted_count)
    }

    // --- credential loop ----------------------------------------------------------------------

    fn take_batch(&self) -> Vec<OutFrame> {
        let mut st = self.st();
        let mut batch = Vec::new();
        let mut bytes = 0usize;
        let mut has_file = false;
        while let Some(front) = st.outbox.front() {
            let size = front.bytes.len() + 8;
            // At most 256 frames, the configured size, and one file chunk per batch.
            if !batch.is_empty()
                && (batch.len() >= 256
                    || bytes + size > self.cfg.submit_max_bytes
                    || (front.file && has_file))
            {
                break;
            }
            has_file |= front.file;
            bytes += size;
            if let Some(frame) = st.outbox.pop_front() {
                st.outbox_bytes = st.outbox_bytes.saturating_sub(frame.bytes.len());
                st.inflight_bytes += frame.bytes.len();
                batch.push(frame);
            }
        }
        st.file_inflight = has_file;
        batch
    }

    fn accepted(&self, batch: &[OutFrame]) {
        let now = Instant::now();
        {
            let mut st = self.st();
            st.inflight_bytes = 0;
            st.file_inflight = false;
            for frame in batch {
                if frame.closing {
                    st.open.retain(|o| o.rid != frame.rid);
                } else if let Some(open) = st.open.iter_mut().find(|o| o.rid == frame.rid) {
                    open.heard = Some(now);
                }
            }
        }
        self.changed.notify();
    }

    pub(super) async fn submit_loop(&self) -> Infallible {
        loop {
            let cred = self
                .changed
                .until(|| {
                    let st = self.st.borrow();
                    if st.outbox.is_empty() {
                        None
                    } else {
                        st.cred.clone()
                    }
                })
                .await;
            // Let a few more frames join unless a closing frame is waiting.
            let hurry = {
                let st = self.st.borrow();
                st.outbox.len() >= 32 || st.outbox.iter().any(|f| f.closing || f.file)
            };
            if !hurry {
                Timer::after(self.timing().batch_delay).await;
            }
            let mut batch = self.take_batch();
            let mut round = 0;
            let mut failed_at: Option<Instant> = None;
            let mut pause = Backoff::new(self.timing().closing_retry);
            while !batch.is_empty() {
                let Some(cred) = self
                    .cred()
                    .filter(|c| Rc::ptr_eq(&c.value, &cred.value))
                    .or_else(|| self.cred())
                else {
                    // No credential right now: keep the frames and wait for one.
                    self.wait_cred().await;
                    continue;
                };
                let body = SubmitBody::new(
                    &self.machine_id,
                    &cred.value,
                    batch.iter().map(|f| f.bytes.as_slice()).collect(),
                );
                match self.submit(body, self.timing().submit_deadline).await {
                    Ok(accepted) => {
                        if (accepted as usize) < batch.len() {
                            // The server does not say which ones; resending could duplicate a
                            // closing frame.
                            log::warn!("the server accepted {accepted} of {} frames", batch.len());
                        }
                        self.accepted(&batch);
                        batch.clear();
                    }
                    Err(e) if e.is_code(Code::Unauthenticated) => {
                        // Keep the frames, get a new credential.
                        self.reject_cred(&cred.value);
                        self.forget_cached().await;
                        self.wait_cred().await;
                    }
                    Err(e) => {
                        round += 1;
                        log::info!("submit failed ({e}), attempt {round}");
                        if round < 3 {
                            Timer::after(self.timing().submit_retry).await;
                            continue;
                        }
                        // A failed round: only frames that end a request are worth more tries.
                        let since = *failed_at.get_or_insert_with(Instant::now);
                        self.drop_undeliverable(&mut batch, since.elapsed());
                        if !batch.is_empty() {
                            Timer::after(pause.next()).await;
                        }
                    }
                }
            }
            {
                let mut st = self.st();
                st.inflight_bytes = 0;
                st.file_inflight = false;
            }
            self.changed.notify();
        }
    }

    /// After a failed Submit round: drops what is not a closing frame, and closing frames whose
    /// retry budget is used up. A download that lost a chunk is closed with an error instead.
    fn drop_undeliverable(&self, batch: &mut Vec<OutFrame>, failing_for: Duration) {
        let budgets = self.timing().closing_budgets;
        let mut kept = Vec::new();
        for frame in batch.drain(..) {
            if frame.file && !frame.single {
                // A chunk of a longer copy is lost: the copy cannot be completed.
                {
                    let mut st = self.st();
                    if let Some(r) = st.running.as_mut().filter(|r| r.rid == frame.rid) {
                        r.broken = true;
                    }
                    let before = st.outbox.len();
                    st.outbox.retain(|f| !(f.rid == frame.rid && f.file));
                    if st.outbox.len() != before {
                        st.outbox_bytes = st.outbox.iter().map(|f| f.bytes.len()).sum();
                    }
                }
                kept.push(self.refusal(&frame.rid, Family::File, frames::PARTIAL_FILE));
            } else if frame.closing && failing_for < budgets[frame.family.budget()] {
                kept.push(frame);
            } else if frame.closing {
                log::warn!("giving up on the closing frame of request {}", frame.rid);
                self.close_request(&frame.rid);
            }
        }
        let mut st = self.st();
        st.file_inflight = kept.iter().any(|f| f.file);
        st.inflight_bytes = kept.iter().map(|f| f.bytes.len()).sum();
        drop(st);
        *batch = kept;
        self.changed.notify();
    }

    // --- keep-alive loop ----------------------------------------------------------------------

    pub(super) async fn keepalive_loop(&self) -> Infallible {
        let t = *self.timing();
        loop {
            Timer::after(t.keepalive_tick).await;
            let Some(cred) = self.cred() else { continue };
            let now = Instant::now();
            // Requests due within one and a half ticks ride along.
            let ahead = t.keepalive_tick * 3;
            let due: Vec<Rid> = {
                let st = self.st.borrow();
                st.open
                    .iter()
                    .filter(|o| {
                        let since_heard = o.heard.map(|h| now.saturating_duration_since(h));
                        if o.running {
                            // A running request speaks through its heartbeats and results; only
                            // if those are stuck does it need a keep-alive.
                            since_heard.unwrap_or_else(|| now.saturating_duration_since(o.since))
                                >= t.keepalive_interval * 2
                        } else {
                            match since_heard {
                                Some(d) => d + ahead >= t.keepalive_interval,
                                None => {
                                    now.saturating_duration_since(o.since) + ahead
                                        >= t.keepalive_first
                                }
                            }
                        }
                    })
                    .take(256)
                    .map(|o| o.rid.clone())
                    .collect()
            };
            if due.is_empty() {
                continue;
            }
            let encoded: Vec<Vec<u8>> = due.iter().map(|rid| frames::keep_alive(rid)).collect();
            let body = SubmitBody::new(
                &self.machine_id,
                &cred.value,
                encoded.iter().map(Vec::as_slice).collect(),
            );
            match self.submit(body, t.keepalive_deadline).await {
                Ok(_) => {
                    let now = Instant::now();
                    let mut st = self.st();
                    for open in st.open.iter_mut().filter(|o| due.contains(&o.rid)) {
                        open.heard = Some(now);
                    }
                }
                Err(e) if e.is_code(Code::ResourceExhausted) => {
                    Timer::after(t.keepalive_pause).await
                }
                Err(e) if e.is_code(Code::Unauthenticated) => {
                    self.reject_cred(&cred.value);
                    self.forget_cached().await;
                }
                Err(e) => log::debug!("keep-alive failed: {e}"),
            }
        }
    }

    // --- worker -------------------------------------------------------------------------------
}
