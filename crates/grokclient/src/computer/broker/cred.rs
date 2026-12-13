//! The credential loop: privacy check, registration, credential issue, renewal and re-issue;
//! the permission pushed to the server.
use super::*;

async fn forever() -> Infallible {
    core::future::pending().await
}

impl<'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Broker<'a, C, T, M, S, P>
{
    pub(super) fn cred(&self) -> Option<Cred> {
        self.st.borrow().cred.clone()
    }

    pub(super) async fn wait_cred(&self) -> Cred {
        self.changed.until(|| self.cred()).await
    }

    /// The server refused this credential: drop it and ask for a new one.
    pub(super) fn reject_cred(&self, value: &Rc<str>) {
        {
            let mut st = self.st();
            if st
                .cred
                .as_ref()
                .is_some_and(|c| Rc::ptr_eq(&c.value, value))
            {
                let proven = st.cred.as_ref().is_some_and(|c| c.proven);
                if !proven {
                    st.unproven_rejections += 1;
                }
                st.cred = None;
                st.cred_wanted = true;
                st.status = BrokerStatus::Starting;
            }
        }
        self.changed.notify();
    }

    fn issue_delay(&self, failures: u32, retry_after: Option<u32>) -> Duration {
        let (first, cap) = self.timing().issue_backoff;
        let mut delay = first;
        for _ in 1..failures.min(16) {
            delay = (delay * 2).min(cap);
        }
        if let Some(secs) = retry_after {
            delay = delay.max(Duration::from_secs(u64::from(secs.min(15 * 60))));
        }
        // Up to 25 % jitter.
        delay + Duration::from_millis(delay.as_millis() / 4 * u64::from(self.rand() % 1000) / 1000)
    }

    fn is_fatal(&self, e: &Error) -> bool {
        e.needs_login() || *e == Error::ComputerRemoved
    }

    pub(super) async fn credential_loop(&self) -> Infallible {
        // Start-up: privacy check, registration, permission.
        let mut failures = 0u32;
        loop {
            match self.register().await {
                Ok(()) => break,
                Err(e) if self.is_fatal(&e) => {
                    self.fail(e);
                    match forever().await {}
                }
                Err(e) => {
                    failures += 1;
                    let delay = self.issue_delay(failures, None);
                    log::warn!(
                        "registration failed ({e}); next try in {} ms",
                        delay.as_millis()
                    );
                    Timer::after(delay).await;
                }
            }
        }
        failures = 0;
        loop {
            let now = self.now_ms();
            let (wanted, renew_in, dirty) = {
                let st = self.st.borrow();
                let renew_in = st.cred.as_ref().map(|c| c.renew_at_ms.saturating_sub(now));
                (
                    st.cred_wanted || st.cred.is_none(),
                    renew_in,
                    st.permission_dirty,
                )
            };
            if dirty {
                self.st().permission_dirty = false;
                self.push_permission().await;
                continue;
            }
            if !wanted && renew_in.is_some_and(|ms| ms > 0) {
                let sleep = Duration::from_millis(renew_in.unwrap_or(0).min(3_600_000));
                let _ = self
                    .changed
                    .until_timeout(sleep, || {
                        let st = self.st.borrow();
                        (st.cred_wanted || st.cred.is_none() || st.permission_dirty).then_some(())
                    })
                    .await;
                continue;
            }
            // A credential that never connected and was rejected counts as a failed issue.
            let unproven = core::mem::take(&mut self.st().unproven_rejections);
            if unproven > 0 {
                failures += 1;
                Timer::after(self.issue_delay(failures, None)).await;
            }
            let mut meta = CallMeta::default();
            match self.obtain_credential(wanted, &mut meta).await {
                Ok(()) => failures = 0,
                Err(e) => {
                    let removed = matches!(&e, Error::Rpc(r) if r.code == Code::FailedPrecondition && r.has_detail(type_names::COMPUTER_REMOVED));
                    if removed && self.st.borrow().had_cred {
                        // The user removed the computer while it was running: stop for good.
                        self.fail(Error::ComputerRemoved);
                        match forever().await {}
                    }
                    if e.needs_login() {
                        self.fail(e);
                        match forever().await {}
                    }
                    failures += 1;
                    let delay = self.issue_delay(failures, meta.retry_after);
                    log::warn!(
                        "credential issue failed ({e}); next try in {} ms",
                        delay.as_millis()
                    );
                    Timer::after(delay).await;
                }
            }
        }
    }

    async fn register(&self) -> Result<()> {
        let team_id = self
            .session
            .account()
            .and_then(|a| a.team_id)
            .filter(|t| *t > 0)
            .and_then(|t| i32::try_from(t).ok());
        let deadline = self.timing().setup_deadline;
        let privacy: pb::GetUserPrivacyModeResponse = self
            .session
            .unary(
                pb::dashboard_service::GET_USER_PRIVACY_MODE,
                &pb::GetUserPrivacyModeRequest {
                    inferred_privacy_mode: 0,
                    team_id,
                },
                deadline,
            )
            .await?;
        // NO_TRAINING and the two "training allowed" modes permit storage; NO_STORAGE and
        // unspecified do not, and registration is skipped (the server may then refuse the
        // computer).
        if matches!(privacy.privacy_mode, 2..=4) {
            let standing = self.st.borrow().standing;
            let register = pb::RegisterSandMachineRequest {
                label: self.cfg.label.clone(),
                local_tool_permission: Some(standing.as_str().into()),
                messages_enabled: None,
                kind: String::new(),
                replaced_machine_id: None,
            };
            let _: pb::RegisterSandMachineResponse = self
                .session
                .unary(
                    pb::dashboard_service::REGISTER_SAND_MACHINE,
                    &register,
                    deadline,
                )
                .await?;
            self.session.set_machine_registered(true);
            if self.cfg.push_permission {
                self.push_permission().await;
            }
        } else {
            log::warn!("the account's privacy mode does not allow storage; skipping registration");
        }
        Ok(())
    }

    /// Sets the machine's permission on the server. A failure is logged and ignored.
    async fn push_permission(&self) {
        let standing = self.st.borrow().standing;
        let req = pb::UpdateSandMachineLocalToolPermissionRequest {
            machine_id: self.machine_id.clone(),
            local_tool_permission: standing.as_str().into(),
        };
        let result: Result<pb::UpdateSandMachineLocalToolPermissionResponse> = self
            .session
            .unary(
                pb::dashboard_service::UPDATE_SAND_MACHINE_LOCAL_TOOL_PERMISSION,
                &req,
                self.timing().setup_deadline,
            )
            .await;
        match result {
            Ok(resp) => {
                let kept = resp
                    .machine
                    .and_then(|m| m.local_tool_permission)
                    .unwrap_or_default();
                if !kept.is_empty() && kept != standing.as_str() {
                    log::info!("the server keeps local tool permission {kept:?} (a team ceiling can lower it)");
                }
            }
            Err(e) => log::warn!("could not set the permission on the server: {e}"),
        }
    }

    fn adopt_cred(&self, value: &str, expires_at_ms: u64, server_authoritative: bool) {
        let now = self.now_ms();
        let margin = self.timing().credential_margin.as_millis();
        let lifetime = expires_at_ms.saturating_sub(now);
        // Renew five minutes before the end, or at half the lifetime if that is short.
        let renew_at_ms = if lifetime < 2 * margin {
            now + lifetime / 2
        } else {
            expires_at_ms - margin
        };
        {
            let mut st = self.st();
            st.cred = Some(Cred {
                value: Rc::from(value),
                expires_at_ms,
                renew_at_ms,
                server_authoritative,
                proven: false,
            });
            st.cred_wanted = false;
            st.had_cred = true;
            st.poll_wanted = true;
            st.status = BrokerStatus::Connecting;
        }
        self.changed.notify();
    }

    /// Gets a credential: the cached one if this is the first time and it is still good,
    /// otherwise a new one from the server.
    async fn obtain_credential(&self, rejected: bool, meta: &mut CallMeta) -> Result<()> {
        let scope = self.session.account_scope().ok_or(Error::NotLoggedIn)?;
        let backend = self.session.origin().base();
        let first_time = !self.st.borrow().had_cred;
        if first_time && !rejected
            || first_time
                && self.st.borrow().unproven_rejections == 0
                && self.st.borrow().cred.is_none()
        {
            if let Ok(Some(record)) = self.machines.load().await {
                if let Some(c) = record
                    .credential
                    .filter(|_| record.machine_id == self.machine_id)
                {
                    let margin = self.timing().credential_margin.as_millis();
                    let now = self.now_ms();
                    if c.account_scope == scope
                        && c.backend == backend
                        && !c.credential.is_empty()
                        && c.expires_at_ms > now + margin
                    {
                        log::info!("using the cached computer credential");
                        self.adopt_cred(&c.credential, c.expires_at_ms, c.server_authoritative);
                        return Ok(());
                    }
                }
            }
        }
        let req = pb::IssueGrokBotUserComputerCredentialRequest {
            machine_id: self.machine_id.clone(),
            credential: String::new(),
        };
        let opts = CallOpts {
            timeout: Some(self.timing().issue_deadline),
            ..CallOpts::default()
        };
        let resp: pb::IssueGrokBotUserComputerCredentialResponse = self
            .session
            .unary_with(
                pb::grok_bot_service::ISSUE_GROK_BOT_USER_COMPUTER_CREDENTIAL,
                &req,
                &opts,
                meta,
            )
            .await?;
        let expires_at_ms = u64::try_from(resp.expires_at_ms).unwrap_or(0);
        if resp.credential.is_empty() || expires_at_ms <= self.now_ms() {
            return Err(Error::Protocol(crate::error::ProtocolError::BadProto));
        }
        let record = MachineRecord {
            machine_id: self.machine_id.clone(),
            credential: Some(CachedCredential {
                credential: resp.credential.clone(),
                expires_at_ms,
                server_authoritative: resp.server_authoritative,
                account_scope: scope,
                backend,
            }),
        };
        if self.machines.save(&record).await.is_err() {
            log::warn!("could not cache the computer credential");
        }
        self.adopt_cred(&resp.credential, expires_at_ms, resp.server_authoritative);
        Ok(())
    }

    /// Forgets the cached credential (it was rejected).
    pub(super) async fn forget_cached(&self) {
        let record = MachineRecord {
            machine_id: self.machine_id.clone(),
            credential: None,
        };
        let _ = self.machines.save(&record).await;
    }

    // --- watch loop ---------------------------------------------------------------------------
}
