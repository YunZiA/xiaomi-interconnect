//! account operations on an explicitly owned runtime.

use super::safe_error_chain;
use super::Runtime;
use crate::continuity::identity::bootstrap::bootstrap_account;
use crate::continuity::identity::bootstrap::BootstrapStage;
use crate::legacy::crypto::KeyManager;
use crate::runtime::sync_state::XIAOMI_ACCOUNT_SID;
use crate::continuity::identity::account::ServiceToken;
use anyhow::Context;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

/// State belongs to one Runtime instance; no process-global lookup.
pub(super) struct AccountState {
    pub(super) same_account_hash: Mutex<Option<[u8; 2]>>,
    pub(super) key_manager: Arc<KeyManager>,
    pub(super) credential: Mutex<Option<ServiceToken>>,
    pub(super) credential_update: Mutex<()>,
    pub(super) bootstrap_generation: AtomicU64,
}

pub(super) fn validate_credential(token: &ServiceToken) -> anyhow::Result<()> {
    if token.sid != XIAOMI_ACCOUNT_SID
        || token.user_id.is_empty()
        || token.c_user_id.is_empty()
        || token.ssecurity.is_empty()
        || token.service_token.is_empty()
        || token.service_token == "EXPIRED"
    {
        anyhow::bail!("incomplete Xiaomi miconnect credential")
    }
    Ok(())
}

pub(super) fn credentials_match(left: &ServiceToken, right: &ServiceToken) -> bool {
    left.sid == right.sid
        && left.service_token == right.service_token
        && left.user_id == right.user_id
        && left.c_user_id == right.c_user_id
        && left.ssecurity == right.ssecurity
        && left.pass_token == right.pass_token
        && left.user_name == right.user_name
}

impl Runtime {
    pub(crate) fn persist_refreshed_credential(
        self: &Arc<Self>,
        token: ServiceToken,
    ) -> anyhow::Result<()> {
        let app = self;
        validate_credential(&token)?;
        crate::host::credential_vault::system_vault(&app.config.device_id)
            .save(&app.history.db, &token)?;
        *app.account.credential.lock().unwrap() = Some(token);
        Ok(())
    }

    pub(crate) fn install_credential(
        self: &Arc<Self>,
        token: ServiceToken,
        persist: bool,
    ) -> anyhow::Result<()> {
        let app = self;
        let _credential_update = app.account.credential_update.lock().unwrap();
        self.install_credential_locked(token, persist)
    }

    pub(crate) fn install_credential_locked(
        self: &Arc<Self>,
        token: ServiceToken,
        persist: bool,
    ) -> anyhow::Result<()> {
        let app = self;
        if self.closed.load(Ordering::Acquire) {
            anyhow::bail!("runtime is closed");
        }
        validate_credential(&token)?;

        if persist {
            crate::host::credential_vault::system_vault(&app.config.device_id)
                .save(&app.history.db, &token)?;
        }

        // Opening a daemon-backed Flutter window calls `account.load` every time.
        // Loading the credential already held by the long-lived daemon must be a
        // read-only operation: restarting identity bootstrap here used to replace
        // MessageCenterReady with AwaitingTrustedIdentity while the authenticated
        // helper and its routes were still alive.
        let credential_changed = app
            .account
            .credential
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|current| !credentials_match(current, &token));
        if !credential_changed {
            return Ok(());
        }

        // A genuinely different account credential invalidates every route owned
        // by the previous account. Stop it before publishing the replacement so a
        // stale authenticated route cannot be reconciled as ready for the new one.
        if app.account.credential.lock().unwrap().is_some() {
            self.stop_xiaomi_inbound_process();
        }

        *app.account.same_account_hash.lock().unwrap() = None;
        *app.account.credential.lock().unwrap() = Some(token.clone());
        app.transport.client.lock().unwrap().mark_account_ready();
        self.schedule_identity_bootstrap(token);
        Ok(())
    }

    pub(crate) fn schedule_identity_bootstrap(self: &Arc<Self>, token: ServiceToken) {
        let generation = self
            .account
            .bootstrap_generation
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        self.transport
            .client
            .lock()
            .unwrap()
            .mark_identity_bootstrapping(BootstrapStage::LoadingLocalIdentity);

        let data_dir = self.config.data_dir.clone();
        let device_name = self.config.device_name.clone();
        let owner = Arc::clone(self);
        let spawn = std::thread::Builder::new()
            .name("xiaomi-identity".into())
            .spawn(move || {
                let runtime_owner = owner;
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        runtime_owner.finish_identity_bootstrap(
                            generation,
                            Err(anyhow::anyhow!("create Xiaomi identity runtime: {error}")),
                        );
                        return;
                    }
                };

                let result = runtime.block_on(bootstrap_account(
                    &token,
                    &data_dir,
                    &device_name,
                    |stage| runtime_owner.update_identity_bootstrap_stage(generation, stage),
                ));
                runtime_owner.finish_identity_bootstrap(generation, result);
            });

        if let Err(error) = spawn {
            self.finish_identity_bootstrap(
                generation,
                Err(anyhow::anyhow!("start Xiaomi identity worker: {error}")),
            );
        }
    }

    pub(crate) fn update_identity_bootstrap_stage(
        self: &Arc<Self>,
        generation: u64,
        stage: BootstrapStage,
    ) {
        let app = self;
        if self.is_closed()
            || app.account.bootstrap_generation.load(Ordering::Acquire) != generation
        {
            return;
        }
        app.transport
            .client
            .lock()
            .unwrap()
            .mark_identity_bootstrapping(stage);
    }

    pub(crate) fn finish_identity_bootstrap(
        self: &Arc<Self>,
        generation: u64,
        result: anyhow::Result<crate::continuity::identity::bootstrap::BootstrapResult>,
    ) {
        let app = self;
        let _credential_update = app.account.credential_update.lock().unwrap();
        if self.is_closed()
            || app.account.bootstrap_generation.load(Ordering::Acquire) != generation
        {
            return;
        }

        match result {
            Ok(mut result) if result.certificate_enrolled => {
                if let Some(token) = result.refreshed_credential.take() {
                    if let Err(error) = self
                        .persist_refreshed_credential(token)
                        .context("commit automatically refreshed Xiaomi credential")
                    {
                        let details = safe_error_chain(&error);
                        eprintln!("[clipboard-sync] {details}");
                        let reason = format!("Xiaomi identity bootstrap failed: {details}");
                        app.transport
                            .client
                            .lock()
                            .unwrap()
                            .mark_identity_failed(reason.clone());
                        *app.last_error.lock().unwrap() = Some(reason);
                        return;
                    }
                }
                *app.account.same_account_hash.lock().unwrap() = Some(result.account_hash);
                app.transport.client.lock().unwrap().mark_identity_ready();
                *app.last_error.lock().unwrap() = None;
                // Daemon startup begins before the asynchronous Xiaomi identity
                // bootstrap has completed. Start the realtime helper here as soon
                // as the identity becomes usable, rather than waiting for a
                // Flutter UI snapshot or a user toggling the sync switch again.
                if let Err(error) = self.ensure_realtime_service() {
                    self.set_last_error(format!(
                        "Start Xiaomi realtime service after identity bootstrap failed: {error}"
                    ));
                }
            }
            Ok(_) => {
                let reason = "Xiaomi identity bootstrap completed without an enrolled certificate";
                app.transport
                    .client
                    .lock()
                    .unwrap()
                    .mark_identity_failed(reason);
                *app.last_error.lock().unwrap() = Some(reason.into());
            }
            Err(error) => {
                // The transport deliberately excludes response bodies, headers,
                // cookies, and request forms from every error it creates. Keeping
                // the bounded cause chain here therefore exposes the failed stage
                // (DNS/TLS/HTTP/decryption/API code) without exposing credentials.
                let details = safe_error_chain(&error);
                eprintln!("[clipboard-sync] {details}");
                let reason = format!("Xiaomi identity bootstrap failed: {details}");
                app.transport
                    .client
                    .lock()
                    .unwrap()
                    .mark_identity_failed(reason.clone());
                *app.last_error.lock().unwrap() = Some(reason);
            }
        }
    }

    pub(crate) fn load_credential(self: &Arc<Self>) -> i32 {
        let app = self;
        let _credential_update = app.account.credential_update.lock().unwrap();
        if self.is_closed() {
            return -1;
        }
        // Attaching another UI must not prompt the keyring or repeat bootstrap.
        if self.is_logged_in() == 1 {
            return 1;
        }
        let loaded =
            crate::host::credential_vault::system_vault(&app.config.device_id).load(&app.history.db);
        match loaded {
            Ok(Some(token)) => match self.install_credential_locked(token, false) {
                Ok(()) => 1,
                Err(error) => {
                    self.set_last_error(format!("Xiaomi credential load failed: {error}"));
                    -1
                }
            },
            Ok(None) => 0,
            Err(error) => {
                self.set_last_error(format!("读取小米账号失败：{error}"));
                -1
            }
        }
    }

    pub(crate) fn is_logged_in(self: &Arc<Self>) -> i32 {
        match self.account.credential.lock().unwrap().as_ref() {
            Some(token) if token.sid == XIAOMI_ACCOUNT_SID && token.service_token != "EXPIRED" => 1,
            _ => 0,
        }
    }

    /// 退出登录: 清除内存与数据库中的小米账号凭证。
    /// 设备身份 (keys) 保留, 下次登录复用同一设备, 避免重复注册。
    pub(crate) fn logout(self: &Arc<Self>) -> i32 {
        let app = self;
        let _credential_update = app.account.credential_update.lock().unwrap();
        // Invalidate every in-flight identity bootstrap before clearing the
        // credential. Its completion callback must not reinstall a refreshed
        // token after the user has explicitly logged out.
        app.account
            .bootstrap_generation
            .fetch_add(1, Ordering::AcqRel);
        self.stop_unified_service();
        *app.account.same_account_hash.lock().unwrap() = None;
        *app.account.credential.lock().unwrap() = None;
        app.transport.client.lock().unwrap().mark_logged_out();
        match crate::host::credential_vault::system_vault(&app.config.device_id).clear(&app.history.db) {
            Ok(()) => {
                *app.last_error.lock().unwrap() = None;
                0
            }
            Err(error) => {
                self.set_last_error(format!("clear xiaomi credential failed: {error}"));
                -1
            }
        }
    }
}
