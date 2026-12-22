use super::{client::AccountApi, events::Domain, AccountState, AppClient, AppError, AppResult};
use crate::services::micloud::{self, XiaomiLoginCredential};
use std::sync::{Arc, Mutex};

/// 一个弹窗持有一次登录流程。验证码挑战和会话 Cookie 只在后台任务中使用。
#[derive(Clone)]
pub(crate) struct LoginSession {
    client: AppClient,
    generation: u64,
    state: Arc<Mutex<micloud::PassportLoginSession>>,
}

pub(crate) enum LoginAction {
    SignIn,
    Verify(String),
    Resend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerifyChannel {
    Sms,
    Email,
}

pub(crate) enum LoginOutcome {
    Authenticated,
    CodeSent {
        channel: VerifyChannel,
        cooldown_secs: u32,
        rate_limited: bool,
    },
}

impl LoginSession {
    pub(crate) async fn submit(
        &self,
        action: LoginAction,
        account: String,
        secret: String,
        remember: bool,
    ) -> AppResult<LoginOutcome> {
        let session = self.clone();
        self.client
            .run(move |rt| {
                let mut guard = session
                    .state
                    .lock()
                    .map_err(|_| AppError::Internal("login_session".into()))?;
                if session.generation != rt.account_session_generation() {
                    return Err(AppError::Cancelled);
                }
                let outcome = match action {
                    LoginAction::SignIn => guard.login_blocking(&account, &secret)?,
                    LoginAction::Verify(code) => guard.verify_code_blocking(&code)?,
                    LoginAction::Resend => match guard.send_code_blocking() {
                        Err(_) if !account.trim().is_empty() && !secret.is_empty() => {
                            guard.login_blocking(&account, &secret)?
                        }
                        result => result?,
                    },
                };
                match outcome {
                    micloud::LoginStepOutcome::Authenticated(cred) => {
                        let api = session.client.account();
                        api.store_credential(&cred, session.generation)?;
                        if let Err(error) =
                            api.save_login_credentials(account.trim(), &secret, remember)
                        {
                            tracing::warn!(%error, "无法在系统密钥环保存登录凭据");
                        }
                        Ok(LoginOutcome::Authenticated)
                    }
                    micloud::LoginStepOutcome::CodeSent {
                        cooldown_secs,
                        rate_limited,
                    } => {
                        let channel = match guard.channel {
                            Some(micloud::VerifyChannel::Email) => VerifyChannel::Email,
                            Some(micloud::VerifyChannel::Sms) | None => VerifyChannel::Sms,
                        };
                        Ok(LoginOutcome::CodeSent {
                            channel,
                            cooldown_secs,
                            rate_limited,
                        })
                    }
                }
            })
            .await
    }
}

impl AccountApi<'_> {
    pub(crate) fn login_session(&self) -> LoginSession {
        LoginSession {
            client: self.0.clone(),
            generation: self.generation(),
            state: Arc::new(Mutex::new(micloud::PassportLoginSession::new())),
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.0.runtime.account_session_generation()
    }

    pub(crate) fn snapshot(&self) -> AccountState {
        let runtime = &self.0.runtime;
        let logged_in = runtime.is_logged_in() == 1;
        let uid = runtime
            .current_credential()
            .filter(|_| logged_in)
            .map(|cred| cred.user_id)
            .unwrap_or_default();
        let (nickname, avatar) = self.0.profile.get(&uid);
        AccountState {
            logged_in,
            account_user_id: uid,
            account_nickname: nickname,
            account_avatar_path: avatar,
        }
    }

    /// 资料刷新独立于快照，后台请求结束后只唤醒账号订阅。
    pub(crate) fn refresh_profile(&self) {
        if let Some(credential) = self.0.runtime.current_credential() {
            let changes = self.0.runtime.changes.clone();
            self.0.profile.request(
                self.0.runtime.config.data_dir.clone(),
                credential.user_id,
                move || changes.notify(Domain::Account),
            );
        } else {
            self.0.profile.clear();
        }
    }

    pub(crate) async fn logout(&self) -> AppResult<()> {
        self.0.run(|rt| Ok(rt.logout_account()?)).await
    }

    /// 登录握手与凭据提交在同一个后台任务内执行，不能把凭据写入换代后的账号。
    fn store_credential(&self, cred: &XiaomiLoginCredential, generation: u64) -> AppResult<()> {
        let runtime = self.0.active_runtime()?;
        runtime.install_login(
            generation,
            interconnect_core::sdk::identity_provider::ServiceToken {
                sid: crate::runtime::sync_state::XIAOMI_ACCOUNT_SID.into(),
                user_id: cred.user_id.clone(),
                service_token: cred.service_token.clone(),
                c_user_id: cred.c_user_id.clone(),
                ssecurity: cred.ssecurity.clone(),
                pass_token: (!cred.pass_token.is_empty()).then(|| cred.pass_token.clone()),
                user_name: Some(cred.user_id.clone()),
            },
        )?;
        if runtime.cross_device_flow_enabled() {
            if let Err(error) = runtime.start_unified_service() {
                runtime.set_last_error(format!("启动互联服务失败：{error}"));
            }
        }
        Ok(())
    }

    pub(crate) async fn migrate_saved_login(&self) -> AppResult<()> {
        self.0
            .run(|rt| Ok(micloud::migrate_saved_login(&rt.config.data_dir)?))
            .await
    }

    pub(crate) fn load_saved_login_metadata(&self) -> (String, bool) {
        micloud::load_saved_login_metadata(&self.0.runtime.config.data_dir)
    }

    pub(crate) async fn load_saved_login_credentials(&self) -> AppResult<(String, String, bool)> {
        self.0
            .run(|rt| Ok(micloud::load_saved_login_credentials(&rt.config.data_dir)))
            .await
    }

    pub(crate) async fn forget_saved_password(&self, account: String) -> AppResult<()> {
        self.0
            .run(move |rt| {
                Ok(micloud::save_login_credentials(
                    &rt.config.data_dir,
                    account.trim(),
                    "",
                    false,
                )?)
            })
            .await
    }

    fn save_login_credentials(&self, account: &str, secret: &str, remember: bool) -> AppResult<()> {
        Ok(micloud::save_login_credentials(
            &self.0.active_runtime()?.config.data_dir,
            account,
            secret,
            remember,
        )?)
    }
}
