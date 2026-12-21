//! WLAN 与 BLE 同账号 MessageCenter 的主动快速认证状态。

use super::{expected_peer_context, validate_peer_credential, IdentityStores};
use crate::{
    auth::d2d_store::StoredD2dKey,
    identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer},
    netbus::peer::ShortDeviceId,
    session::{client_auth::ClientAuthSession, constants::{LOGICAL_SYNC_TIMEOUT_MS, MESSAGE_CENTER_SYNC_SERVICE, SAME_ACCOUNT_TRUST_LEVEL}, shared_routes::encode_client_subroute_open},
    wire::{logical_channel::decode_protocol_logical_frame, netbus_frame::{logi_conn_inner_frame::Frame, LogiConnFrame, LogiConnRequestFrame},
        sync_frame::{build_same_account_certificate_credential, TrustedDeviceInfoFrame, TrustedGroupInfoFrame, SAME_ACCOUNT_TRUSTED_TYPE}},
};
use anyhow::{bail, ensure, Result};

pub(in crate::session) struct OutboundQuick {
    pub(in crate::session) key: StoredD2dKey,
    pub(in crate::session) peer: VerifiedXiaomiPeer,
    peer_id: Option<u8>,
}

pub(in crate::session) enum QuickProgress {
    AwaitingResponse,
    Rejected(u8),
    Connected(u8),
}

impl OutboundQuick {
    pub(in crate::session) fn select(expected: Option<ShortDeviceId>, stores: &IdentityStores) -> Result<(Option<Self>, Option<String>)> {
        let Some(expected) = expected else { return Ok((None, None)); };
        let (peer, stored) = expected_peer_context(expected, stores)?;
        let expected_did = peer.as_ref().map(|peer| peer.subject.did.clone());
        let quick = peer.zip(stored).map(|(peer, key)| Self { key, peer, peer_id: None });
        Ok((quick, expected_did))
    }

    /// 只接受明确选择的 MessageCenter 媒介请求；回包验证保持与媒介无关。
    pub(in crate::session) fn initial(&self, auth: &ClientAuthSession, identity: &DeviceIdentity, request: LogiConnRequestFrame) -> Result<Vec<u8>> {
        ensure!(request.service_name == MESSAGE_CENTER_SYNC_SERVICE && request.trust_level == SAME_ACCOUNT_TRUST_LEVEL
            && request.timeout == LOGICAL_SYNC_TIMEOUT_MS && !request.further_confirm, "MessageCenter 快速请求参数不符合约定");
        let info = TrustedDeviceInfoFrame { trusted_group: Some(local_credential(identity)?), ..Default::default() };
        encode_client_subroute_open(auth.local_id, auth.logi_conn_id, self.key.peer_key_index(), &identity.uid,
            &info, request, self.key.keys())
    }

    pub(in crate::session) fn handle(&mut self, auth: &ClientAuthSession, logical: &LogiConnFrame, account_uid: &str) -> Result<QuickProgress> {
        let peer_id = u8::try_from(logical.local_id)?;
        ensure!(peer_id != 0 && logical.remote_id == u32::from(auth.local_id)
            && logical.logi_conn_id == auth.logi_conn_id, "快速连接逻辑路由不匹配");
        ensure!(self.peer_id.is_none_or(|expected| expected == peer_id), "快速连接对端路由 ID 变化");
        let inner = decode_protocol_logical_frame(logical, Some(self.key.keys()))?;
        ensure!(inner.upgrade.is_none(), "MessageCenter 快速连接不能隐式升级介质");
        match inner.frame {
            Some(Frame::SyncInfo(sync)) if self.peer_id.is_none() => {
                ensure!(sync.service_name == MESSAGE_CENTER_SYNC_SERVICE
                    && sync.trust_level == SAME_ACCOUNT_TRUST_LEVEL
                    && sync.timeout == LOGICAL_SYNC_TIMEOUT_MS
                    && sync.uid_feature.as_ref().is_some_and(|uid| uid.matches_account_uid(account_uid))
                    && sync.field8_unknown.is_empty(), "快速连接 SyncInfo 不匹配账号或服务");
                if sync.device_key == 0 && sync.encrypted_cred.is_empty() {
                    return Ok(QuickProgress::Rejected(peer_id));
                }
                ensure!(sync.device_key != 0 && !sync.encrypted_cred.is_empty(), "快速连接应答缺少密钥或凭据");
                // 真正的信任证据是保存的证书对应的 D2D AEAD，而非小型原生选择器。
                let credential = self.key.keys().open_inbound(&sync.encrypted_cred)?;
                validate_peer_credential(&credential, &self.peer, false)?;
                self.peer_id = Some(peer_id);
                Ok(QuickProgress::AwaitingResponse)
            }
            Some(Frame::Response(response)) if self.peer_id == Some(peer_id) => {
                ensure!(logical.encrypt && response.status == 0, "快速连接逻辑请求被拒绝");
                Ok(QuickProgress::Connected(peer_id))
            }
            _ => bail!("快速连接应答阶段不匹配"),
        }
    }
}

/// 无论快连还是证书回退，身份必须绑定到证书主体中的短 ID 与已知完整 DID。
pub(in crate::session) fn validate_expected_peer(peer: &VerifiedXiaomiPeer, expected: Option<ShortDeviceId>, expected_did: Option<&str>) -> Result<()> {
    ensure!(expected.is_none_or(|expected| ShortDeviceId::from_cert_did(&peer.subject.did) == Some(expected)),
        "已认证证书主体的短 ID 与预期对端不一致");
    ensure!(expected_did.is_none_or(|did| peer.subject.did == did), "证书回退验证的对端身份与原可信记录不一致");
    Ok(())
}

pub(in crate::session) fn local_credential(identity: &DeviceIdentity) -> Result<TrustedGroupInfoFrame> {
    Ok(TrustedGroupInfoFrame {
        trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
        same_account_credential: build_same_account_certificate_credential(identity)?,
        ..Default::default()
    })
}
