//! 小米账号凭据刷新与 STS 会话处理。
//!
//! 参考: YuKongA/Updater-KMP LoginServiceImpl.kt
//!
//! clientSign = Base64(SHA1("nonce=$nonce&$ssecurity"))
pub const XIAOMI_ACCOUNT_SID: &str = "miconnect";

use serde::{Deserialize, Serialize};
#[cfg(feature = "account-enrol")]
use sha1::{Digest, Sha1};

#[cfg(feature = "account-enrol")]
mod online;
#[cfg(feature = "account-enrol")]
pub use online::{refresh_token, refresh_token_with_report, CUserIdSource, RefreshTokenOutcome};

/// 小米 `miconnect` 登录凭据。
#[derive(Clone, Serialize, Deserialize)]
pub struct ServiceToken {
    pub sid: String,
    pub service_token: String,
    pub user_id: String,
    pub c_user_id: String,
    pub ssecurity: String,
    pub pass_token: Option<String>,
    pub user_name: Option<String>,
}


/// clientSign 计算: Base64(SHA1("nonce=$nonce&$ssecurity"))
#[cfg(feature = "account-enrol")]
pub fn client_sign(nonce: &str, ssecurity: &str) -> String {
    let input = format!("nonce={nonce}&{ssecurity}");
    let digest = Sha1::digest(input.as_bytes());
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &digest)
}



impl ServiceToken {
    /// 检查凭据格式所必需的字段；认证仍需服务器校验。
    pub fn has_required_credential_fields(&self) -> bool {
        self.sid == XIAOMI_ACCOUNT_SID
            && !self.user_id.is_empty()
            && !self.c_user_id.is_empty()
            && !self.ssecurity.is_empty()
            && !self.service_token.is_empty()
    }

    pub fn validate_credential(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.has_required_credential_fields() && self.service_token != "EXPIRED",
            "incomplete Xiaomi miconnect credential"
        );
        Ok(())
    }
}
