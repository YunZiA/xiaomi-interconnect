//! 从账号、证书和本机绑定的 D2D 记录恢复快速认证上下文。

use super::{identity::IdentityStores, protocol::InitialLogicalSync, route_validation::validate_quick_credential};
use crate::{
    auth::d2d_store::StoredD2dKey,
    domain::failure::{HandshakeError, HandshakeErrorKind, HandshakeRejectStage},
    identity::x509::{VerifiedXiaomiPeer, XiaomiCertificate},
    netbus::peer::ShortDeviceId,
    wire::{
        netbus_frame::LogiConnRequestFrame,
        sync_frame::{credential_feature_frame, validate_credential_feature_bytes, CredentialFeatureFrame, TrustedGroupInfoFrame, SAME_ACCOUNT_TRUSTED_TYPE, CERTIFICATE_CREDENTIAL_TYPE, CERTIFICATE_CHALLENGE_LEN},
    },
};
use anyhow::{bail, ensure, Context, Result};
use p256::ecdsa::{signature::Verifier, Signature, VerifyingKey};
use prost::Message;

mod outbound;
pub(super) use outbound::{OutboundQuick, PeerIdentityMismatchError, QuickProgress, validate_expected_peer, local_credential};

/// 两个加密字段必须由同一条唯一的可信 D2D 记录解密和验证。
/// 物理 DID 和线路选择器仅用于候选排序，不是认证证据。
pub struct ResolvedQuickRequest {
    pub key: StoredD2dKey,
    pub peer: VerifiedXiaomiPeer,
    pub request: LogiConnRequestFrame,
}

#[derive(Debug)]
pub(crate) struct QuickKeyUnavailable {
    candidates: usize,
    credential_auth: usize,
    credential_valid: usize,
    request_auth: usize,
    request_valid: usize,
}

impl std::fmt::Display for QuickKeyUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no authenticated Xiaomi D2D key matches the quick-connect request (candidates={}, credential_auth={}, credential_valid={}, request_auth={}, request_valid={})",
            self.candidates, self.credential_auth, self.credential_valid, self.request_auth, self.request_valid)
    }
}
impl std::error::Error for QuickKeyUnavailable {}

pub fn resolve_quick_request(
    initial: &InitialLogicalSync,
    peer_did_candidates: &[String],
    stores: &IdentityStores,
    decode_request: impl Fn(&[u8]) -> Result<LogiConnRequestFrame>,
) -> Result<ResolvedQuickRequest> {
    if initial.sync_info.device_key == 0 || initial.sync_info.encrypted_cred.is_empty()
        || initial.sync_info.field8_unknown.is_empty() {
        return Err(HandshakeError::local_gate(
            HandshakeErrorKind::AuthenticationFailed,
            HandshakeRejectStage::InvalidQuickCredential,
            "Xiaomi quick-connect key, credential or request is incomplete",
        )
        .into());
    }
    let mut candidates = stores.d2d_keys.inbound_authentication_candidates(initial.sync_info.device_key, &stores.trusted_peers);
    candidates.sort_by_key(|stored| {
        !peer_did_candidates.iter().any(|candidate| candidate == stored.peer_did())
    });
    let candidate_count = candidates.len();
    let mut credential_auth_count = 0usize;
    let mut credential_valid_count = 0usize;
    let mut request_auth_count = 0usize;
    let mut request_valid_count = 0usize;
    let mut authenticated = None;
    for stored in candidates {
        let Ok(credential) = stored.keys().open_inbound(&initial.sync_info.encrypted_cred) else { continue; };
        credential_auth_count += 1;
        if validate_quick_credential(&credential, true).is_err() { continue; }
        credential_valid_count += 1;
        let Ok(request_plaintext) = stored.keys().open_inbound(&initial.sync_info.field8_unknown) else { continue; };
        request_auth_count += 1;
        let Ok(request) = decode_request(&request_plaintext) else { continue; };
        request_valid_count += 1;
        let trusted = stores.trusted_peers.get(stored.peer_did())
            .context("quick-connect Xiaomi peer is absent from trusted-peer state")?;
        let peer = VerifiedXiaomiPeer {
            subject: trusted.subject()?,
            public_key: trusted.public_key_bytes()?,
        };
        if validate_peer_credential(&credential, &peer, false).is_err() { continue; }
        if authenticated.is_some() {
            bail!("multiple authenticated Xiaomi D2D keys match the quick-connect request");
        }
        authenticated = Some(ResolvedQuickRequest { key: stored, peer, request });
    }
    authenticated.ok_or_else(|| QuickKeyUnavailable {
        candidates: candidate_count,
        credential_auth: credential_auth_count,
        credential_valid: credential_valid_count,
        request_auth: request_auth_count,
        request_valid: request_valid_count,
    }.into())
}

/// 已有 D2D 密钥本身与可信证书绑定。若快速凭据显式携带证书，还必须验证为同一主体、公钥和签名。
/// 首次证书会话的业务子路由可以额外要求明确的证书凭据。
pub(crate) fn validate_peer_credential(bytes: &[u8], peer: &VerifiedXiaomiPeer, require_certificate: bool) -> Result<()> {
    validate_quick_credential(bytes, true).map_err(|_| {
        HandshakeError::local_gate(
            HandshakeErrorKind::AuthenticationFailed,
            HandshakeRejectStage::InvalidQuickCredential,
            "无效快速连接凭据",
        )
    })?;
    let feature = if validate_credential_feature_bytes(bytes).is_ok() {
        bytes.to_vec()
    } else {
        let group = TrustedGroupInfoFrame::decode(bytes)?;
        ensure!(group.trusted_types & SAME_ACCOUNT_TRUSTED_TYPE != 0, "缺少同账号凭据");
        group.same_account_credential
    };
    // 兼容旧版可信 D2D 的非证书凭据；但一旦显式声明证书类型或字段，
    // 格式错误不能被当成旧版不透明凭据而跳过其证书校验。
    let credential = match CredentialFeatureFrame::decode(feature.as_slice()) {
        Ok(credential) => credential,
        Err(_) if !require_certificate => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let claims_certificate = credential.credential_type == CERTIFICATE_CREDENTIAL_TYPE
        || credential.credential.is_some();
    if !claims_certificate {
        ensure!(!require_certificate, "证书认证会话缺少证书子路由凭据");
        return Ok(());
    }
    ensure!(credential.credential_type == CERTIFICATE_CREDENTIAL_TYPE, "快速证书凭据类型不匹配");
    validate_credential_feature_bytes(&feature)?;
    let Some(credential_feature_frame::Credential::Certificate(cert)) = credential.credential else {
        bail!("快速证书凭据缺少证书字段");
    };
    ensure!(cert.challenge.len() == CERTIFICATE_CHALLENGE_LEN, "快速证书挑战长度不匹配");
    let certificate = XiaomiCertificate::from_der(&cert.certificate_der)?;
    ensure!(certificate.matches_verified_peer(peer)?
        && certificate.is_valid_at(crate::util::clock::unix_seconds()),
        "子路由凭据不匹配已认证证书");
    let key = VerifyingKey::from_sec1_bytes(&peer.public_key)?;
    let signature = Signature::from_der(&cert.signature_der)?;
    key.verify(&cert.challenge, &signature)
        .map_err(|_| anyhow::anyhow!("子路由凭据签名不匹配"))
}

/// 主动连接的预期短标识只与证书 DID 比较。
/// 即使 D2D 记录不存在，已知唯一完整 DID 也必须继续绑定证书回退。
pub(crate) fn expected_peer_context(
    expected: ShortDeviceId,
    stores: &IdentityStores,
) -> Result<(Option<VerifiedXiaomiPeer>, Option<StoredD2dKey>)> {
    let mut trusted = stores.trusted_peers.credentials()
        .filter(|credential| ShortDeviceId::from_cert_did(&credential.did) == Some(expected));
    let Some(peer) = trusted.next() else { return Ok((None, None)); };
    ensure!(trusted.next().is_none(), "预期短设备 ID 对应多个可信证书主体");
    let stored = stores.d2d_keys.inbound_authentication_candidates(0, &stores.trusted_peers)
        .into_iter().find(|stored| stored.peer_did() == peer.did);
    Ok((Some(VerifiedXiaomiPeer {
        subject: peer.subject()?,
        public_key: peer.public_key_bytes()?,
    }), stored))
}
