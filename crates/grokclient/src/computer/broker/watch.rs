//! The Watch stream: the hello, the stream's watchdogs and its reconnect rules.
use super::*;

enum WatchOutcome {
    /// Credential or hello changed: dial again at once.
    Replaced,
    /// The server ended the stream cleanly.
    Clean {
        connected: bool,
    },
    Unauthenticated,
    /// Nothing for the silence window after `connected`.
    Silent {
        heard: bool,
    },
    Failed(Error),
}

impl<'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Broker<'a, C, T, M, S, P>
{
    fn terminals_folder(&self) -> String {
        self.cfg
            .terminals_folder
            .clone()
            .unwrap_or_else(|| format!("{}/terminals", self.cfg.local_root.trim_end_matches('/')))
    }

    fn hello(&self, cred: &Cred) -> pb::GrokBotUserComputerHello {
        let standing = self.st.borrow().standing;
        pb::GrokBotUserComputerHello {
            label: self.cfg.label.clone(),
            local_root: self.cfg.local_root.clone(),
            terminals_folder: self.terminals_folder(),
            // Under a server-authoritative credential the local mode is irrelevant.
            standing: if cred.server_authoritative {
                String::new()
            } else {
                standing.as_str().into()
            },
            supervised: false,
            variant: "sand".into(),
            server_authoritative: cred.server_authoritative,
            capabilities: Some(pb::GrokBotUserComputerCapabilities {
                messages_op_generation: Some(4),
                ai_tool_setup: self.cfg.announce_ai_tool_setup.then_some(true),
                ..Default::default()
            }),
            kind: String::new(),
        }
    }

    pub(super) async fn watch_loop(&self) -> Infallible {
        let pool = self.session.pool();
        let mut conn = HttpConn::new(
            pool.connector(),
            pool.origin().clone(),
            ConnRole::Watch,
            self.cfg.watch_conn,
        );
        let mut backoff = Backoff::new(self.timing().watch_backoff);
        let mut silent_streak = 0u32;
        let mut not_before: Option<Instant> = None;
        loop {
            let cred = self.wait_cred().await;
            if let Some(at) = not_before.take() {
                Timer::at(at).await;
                // The credential may have been replaced while waiting.
                if !self
                    .cred()
                    .is_some_and(|c| Rc::ptr_eq(&c.value, &cred.value))
                {
                    continue;
                }
            }
            self.emit(BrokerEvent::Connecting);
            {
                let mut st = self.st();
                st.poll_wanted = true;
            }
            self.changed.notify();
            let mut connected = false;
            let outcome = self
                .watch_once(&mut conn, &cred, &mut connected, &mut backoff)
                .await;
            conn.close();
            {
                let mut st = self.st();
                if st.status == BrokerStatus::Online {
                    st.status = BrokerStatus::Connecting;
                }
            }
            let (delay, reason) = match outcome {
                WatchOutcome::Replaced => (Duration::from_ticks(0), "replaced"),
                // A stream the server ended after it had connected reached its lifetime.
                WatchOutcome::Clean { connected: true } => {
                    (Duration::from_ticks(0), "stream lifetime")
                }
                WatchOutcome::Unauthenticated => {
                    log::warn!("the computer credential was rejected");
                    self.reject_cred(&cred.value);
                    self.forget_cached().await;
                    (self.timing().channel_retry, "credential rejected")
                }
                WatchOutcome::Silent { heard } => {
                    // The network probably changed: drop the pooled connections and the poll
                    // in flight as well.
                    pool.reset();
                    {
                        let mut st = self.st();
                        st.net_gen = st.net_gen.wrapping_add(1);
                    }
                    self.changed.notify();
                    silent_streak = if heard { 0 } else { silent_streak + 1 };
                    let (base, cap) = self.timing().silent_backoff;
                    let mut window = base;
                    for _ in 0..silent_streak.min(16) {
                        window = (window * 2).min(cap);
                    }
                    (
                        Duration::from_millis(u64::from(self.rand()) % (window.as_millis() + 1)),
                        "stream went silent",
                    )
                }
                WatchOutcome::Clean { connected: false } => (backoff.next(), "stream ended early"),
                WatchOutcome::Failed(e) => {
                    log::info!("watch stream failed: {e}");
                    (backoff.next(), "stream failed")
                }
            };
            if delay.as_ticks() > 0 {
                self.emit(BrokerEvent::Reconnecting {
                    delay_ms: delay.as_millis(),
                    reason,
                });
                not_before = Some(Instant::now() + delay);
            }
        }
    }

    async fn watch_once(
        &self,
        conn: &mut HttpConn<'_, C>,
        cred: &Cred,
        connected: &mut bool,
        backoff: &mut Backoff,
    ) -> WatchOutcome {
        let hello_gen = self.st.borrow().hello_gen;
        let req = pb::WatchGrokBotUserComputerRequestsRequest {
            machine_id: self.machine_id.clone(),
            credential: cred.value.to_string(),
            hello: Some(self.hello(cred)),
            presence_token: self.presence_token.clone(),
        };
        let dialled = Instant::now();
        let path = pb::grok_bot_service::WATCH_GROK_BOT_USER_COMPUTER_REQUESTS;
        if let Err(e) = self
            .session
            .rpc()
            .open_stream(
                conn,
                &Auth::Computer,
                path,
                &req,
                self.timing().watch_connect,
            )
            .await
        {
            return if e.is_code(Code::Unauthenticated) {
                WatchOutcome::Unauthenticated
            } else {
                WatchOutcome::Failed(e)
            };
        }
        let mut heard = false;
        loop {
            let limit = if *connected {
                self.timing().watch_silence
            } else {
                match self.timing().watch_connect.checked_sub(dialled.elapsed()) {
                    Some(left) => left,
                    None => return WatchOutcome::Failed(Error::Timeout),
                }
            };
            let replaced = self.changed.until(|| {
                let st = self.st.borrow();
                (st.hello_gen != hello_gen
                    || !st
                        .cred
                        .as_ref()
                        .is_some_and(|c| Rc::ptr_eq(&c.value, &cred.value)))
                .then_some(())
            });
            let next = async {
                let head = connect::next_envelope(conn).await?;
                if head.is_end() {
                    connect::read_end(conn, head.len).await?;
                    return Ok(None);
                }
                connect::read_message::<_, pb::WatchGrokBotUserComputerRequestsEvent>(
                    conn, head.len, 4096,
                )
                .await
                .map(Some)
            };
            let event = match select(with_timeout(limit, next), replaced).await {
                Either::Second(()) => return WatchOutcome::Replaced,
                Either::First(Err(_)) => {
                    return if *connected {
                        WatchOutcome::Silent { heard }
                    } else {
                        WatchOutcome::Failed(Error::Timeout)
                    }
                }
                Either::First(Ok(Ok(None))) => {
                    return WatchOutcome::Clean {
                        connected: *connected,
                    }
                }
                Either::First(Ok(Err(e))) => {
                    return if e.is_code(Code::Unauthenticated) {
                        WatchOutcome::Unauthenticated
                    } else {
                        WatchOutcome::Failed(e)
                    }
                }
                Either::First(Ok(Ok(Some(event)))) => event,
            };
            if *connected {
                heard = true;
            }
            match event.event {
                Some(WatchEvent::Connected(_)) => {
                    *connected = true;
                    backoff.reset();
                    {
                        let mut st = self.st();
                        if let Some(c) = st
                            .cred
                            .as_mut()
                            .filter(|c| Rc::ptr_eq(&c.value, &cred.value))
                        {
                            c.proven = true;
                        }
                        st.unproven_rejections = 0;
                        st.status = BrokerStatus::Online;
                        st.poll_wanted = true;
                    }
                    self.emit(BrokerEvent::Connected);
                    self.changed.notify();
                }
                Some(WatchEvent::Notify(_)) => {
                    self.st().poll_wanted = true;
                    self.changed.notify();
                }
                Some(WatchEvent::Heartbeat(h)) if h.pending_request_count > 0 => {
                    self.st().poll_wanted = true;
                    self.changed.notify();
                }
                Some(WatchEvent::Heartbeat(_)) => {}
                None => {}
            }
        }
    }

    // --- poll loop ----------------------------------------------------------------------------
}
