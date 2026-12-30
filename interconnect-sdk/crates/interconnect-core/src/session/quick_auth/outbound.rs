//! WLAN 与 BLE 同账号 MessageCenter 的主动快速认证状态。

use super::{expected_peer_context, validate_peer_credential, IdentityStores};
use crate::{
    auth::d2d_store::StoredD2dKey,
    domain::failure::{HandshakeError, HandshakeErrorKind, HandshakeRejectStage},
    identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer},
    netbus::peer::ShortDeviceId,
    session::{
        client_auth::ClientAuthSession,
        constants::{LOGICAL_SYNC_TIMEOUT_MS, MESSAGE_CENTER_SYNC_SERVICE, SAME_ACCOUNT_TRUST_LEVEL},
        route_validation::{
            is_accepted_message_center_timeout, is_accepted_message_center_trust_level,
        },
        shared_routes::encode_client_subroute_open,
    },
    wire::{
        logical_channel::decode_protocol_logical_frame,
        netbus_frame::{
            decode_sync_info_embedded_frame, logi_conn_inner_frame::Frame, AuthHandshakeFrame,
            LogiConnFrame, LogiConnRequestFrame,
        },
        sync_frame::{
            build_same_account_certificate_credential, TrustedDeviceInfoFrame,
            TrustedGroupInfoFrame, SAME_ACCOUNT_TRUSTED_TYPE,
        },
    },
};
use anyhow::{bail, ensure, Result};

pub(in crate::session) struct OutboundQuick {
    pub(in crate::session) key: StoredD2dKey,
    pub(in crate::session) peer: VerifiedXiaomiPeer,
    peer_id: Option<u8>,
}

pub(in crate::session) enum QuickProgress {
    AwaitingResponse,
    Rejected {
        peer_id: u8,
        embedded_auth: Option<AuthHandshakeFrame>,
    },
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
        let route_id_ok = logical.remote_id == u32::from(auth.local_id)
            || (self.peer_id.is_none() && logical.remote_id == 0);
        ensure!(
            peer_id != 0 && route_id_ok && logical.logi_conn_id == auth.logi_conn_id,
            "快速连接逻辑路由不匹配 (peer_id={}, remote_id={}, expected_local_id={})",
            peer_id,
            logical.remote_id,
            auth.local_id
        );
        ensure!(self.peer_id.is_none_or(|expected| expected == peer_id), "快速连接对端路由 ID 变化");
        let inner = decode_protocol_logical_frame(logical, Some(self.key.keys()))?;
        ensure!(inner.upgrade.is_none(), "MessageCenter 快速连接不能隐式升级介质");
        match inner.frame {
            Some(Frame::SyncInfo(sync)) if self.peer_id.is_none() => {
                if !sync.uid_feature.as_ref().is_some_and(|uid| uid.matches_account_uid(account_uid)) {
                    return Err(HandshakeError::local_gate(
                        HandshakeErrorKind::AuthenticationFailed,
                        HandshakeRejectStage::AccountMismatch,
                        format!("快速连接 SyncInfo 账号不匹配 (sync_svc={})", sync.service_name),
                    )
                    .into());
                }
                if !(sync.service_name.is_empty() || sync.service_name == MESSAGE_CENTER_SYNC_SERVICE) {
                    return Err(HandshakeError::local_gate(
                        HandshakeErrorKind::NotSupported,
                        HandshakeRejectStage::ServiceNotAdmitted,
                        format!("快速连接 SyncInfo 服务不匹配 (sync_svc={})", sync.service_name),
                    )
                    .into());
                }
                if sync.device_key == 0 && sync.encrypted_cred.is_empty() {
                    let embedded_auth = match decode_sync_info_embedded_frame(&sync)? {
                        Some(embedded) => match embedded.frame {
                            Some(Frame::AuthHandshake(auth_frame)) => Some(auth_frame),
                            _ => bail!("快速连接拒绝内嵌了未知握手帧"),
                        },
                        None => None,
                    };
                    return Ok(QuickProgress::Rejected {
                        peer_id,
                        embedded_auth,
                    });
                }
                if sync.device_key == 0 {
                    return Err(HandshakeError::local_gate(
                        HandshakeErrorKind::AuthenticationFailed,
                        HandshakeRejectStage::InvalidQuickCredential,
                        format!(
                            "快速连接应答缺少密钥索引 (device_key={}, cred_len={})",
                            sync.device_key,
                            sync.encrypted_cred.len()
                        ),
                    )
                    .into());
                }
                if !(is_accepted_message_center_trust_level(sync.trust_level, true)
                    && is_accepted_message_center_timeout(sync.timeout)
                    && sync.field8_unknown.is_empty())
                {
                    return Err(HandshakeError::local_gate(
                        HandshakeErrorKind::InvalidArgument,
                        HandshakeRejectStage::SyncInfoMismatch,
                        format!(
                            "快速连接 SyncInfo 参数不匹配 (sync_svc={}, sync_trust={}, sync_timeout={}, device_key={}, f8_len={})",
                            sync.service_name,
                            sync.trust_level,
                            sync.timeout,
                            sync.device_key,
                            sync.field8_unknown.len()
                        ),
                    )
                    .into());
                }
                // 真正的信任证据是保存的证书对应的 D2D AEAD（以及后续加密 Response），而非小型原生选择器；
                // HyperOS 部分快连回包会省略 encrypted_cred，仅在后续 Frame::Response 开启 D2D 加密。
                if !sync.encrypted_cred.is_empty() {
                    let credential = self.key.keys().open_inbound(&sync.encrypted_cred)?;
                    validate_peer_credential(&credential, &self.peer, false)?;
                }
                self.peer_id = Some(peer_id);
                Ok(QuickProgress::AwaitingResponse)
            }
            Some(Frame::Response(response)) if self.peer_id == Some(peer_id) => {
                if response.status != 0 {
                    return Err(HandshakeError::wire_reject(
                        HandshakeErrorKind::AuthenticationFailed,
                        response.status,
                        format!("快速连接逻辑请求被拒绝 (status={})", response.status),
                    )
                    .into());
                }
                if !logical.encrypt {
                    return Err(HandshakeError::local_gate(
                        HandshakeErrorKind::AuthenticationFailed,
                        HandshakeRejectStage::InvalidQuickCredential,
                        "快速连接逻辑应答未加密",
                    )
                    .into());
                }
                Ok(QuickProgress::Connected(peer_id))
            }
            _ => bail!("快速连接应答阶段不匹配"),
        }
    }
}

pub(in crate::session) use crate::domain::failure::PeerIdentityMismatchError;

/// 无论快连还是证书回退，身份必须绑定到证书主体中的短 ID 与已知完整 DID。
pub(in crate::session) fn validate_expected_peer(peer: &VerifiedXiaomiPeer, expected: Option<ShortDeviceId>, expected_did: Option<&str>) -> Result<()> {
    if !expected.is_none_or(|expected| ShortDeviceId::from_cert_did(&peer.subject.did) == Some(expected)) {
        return Err(PeerIdentityMismatchError("已认证证书主体的短 ID 与预期对端不一致").into());
    }
    if !expected_did.is_none_or(|did| peer.subject.did == did) {
        return Err(PeerIdentityMismatchError("证书回退验证的对端身份与原可信记录不一致").into());
    }
    Ok(())
}

pub(in crate::session) fn local_credential(identity: &DeviceIdentity) -> Result<TrustedGroupInfoFrame> {
    Ok(TrustedGroupInfoFrame {
        trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
        same_account_credential: build_same_account_certificate_credential(identity)?,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::d2d_cipher::DirectionalD2dKeys,
        identity::{bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority, x509::verify_xiaomi_leaf_at},
        wire::{
            logical_channel::encode_protocol_miconnect_frame,
            netbus_frame::{decode_miconnect_frame, response_inner_frame, sync_info_inner_frame, LogiConnResponseFrame, LogiConnSyncInfoFrame, UidFeatureInfo},
        },
    };

    fn test_quick(account: &str) -> (DeviceIdentity, ClientAuthSession, OutboundQuick, DirectionalD2dKeys, std::path::PathBuf) {
        let authority = TestAuthority::new();
        let (_, local) = authority.identity(account);
        let (_, remote) = authority.identity(account);
        let peer = verify_xiaomi_leaf_at(
            &remote.leaf_certificate_der().unwrap(),
            &remote.level2_certificate_der().unwrap(),
            crate::util::clock::unix_seconds(),
        )
        .unwrap();
        let root = std::env::temp_dir().join(format!("sdk-outbound-quick-{}", uuid::Uuid::new_v4()));
        let mut stores = IdentityStores::load(BootstrapPaths::for_data_dir(&root), &local).unwrap();
        let shared = [0x42; 32];
        stores.record_device_auth(&local, &peer, 11, 22, shared).unwrap();
        let expected = ShortDeviceId::from_cert_did(&remote.did).unwrap();
        let (quick, _) = OutboundQuick::select(Some(expected), &stores).unwrap();
        let auth = ClientAuthSession::new(&local, None).unwrap();
        let peer_keys = DirectionalD2dKeys::from_shared_session_key(shared);
        (local, auth, quick.unwrap(), peer_keys, root)
    }

    #[test]
    fn quick_sync_accepts_omitted_fields_and_requires_encrypted_response() {
        let account = "fixture-account";
        let (local, auth, mut quick, peer_keys, root) = test_quick(account);
        let sync_frame = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 0,
            trust_level: 0,
            device_key: 22,
            service_name: String::new(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&local.uid).unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        });
        let sync_outer = encode_protocol_miconnect_frame(7, auth.local_id, auth.logi_conn_id, &sync_frame, None).unwrap();
        let sync_logi = decode_miconnect_frame(&sync_outer).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
        assert!(matches!(quick.handle(&auth, &sync_logi, account).unwrap(), QuickProgress::AwaitingResponse));

        // 未加密的成功 Response 必须拒绝。
        let resp_inner = response_inner_frame(LogiConnResponseFrame {
            status: 0,
            private_data: Vec::new(),
            field3_enabled: true,
            tunnel_capacity: None,
            description: String::new(),
        });
        let plain_outer = encode_protocol_miconnect_frame(7, auth.local_id, auth.logi_conn_id, &resp_inner, None).unwrap();
        let plain_logi = decode_miconnect_frame(&plain_outer).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
        assert!(quick.handle(&auth, &plain_logi, account).is_err());

        // 加密且 status == 0 的 Response 才能完成快连。
        let enc_outer = encode_protocol_miconnect_frame(7, auth.local_id, auth.logi_conn_id, &resp_inner, Some(&peer_keys)).unwrap();
        let enc_logi = decode_miconnect_frame(&enc_outer).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
        assert!(matches!(quick.handle(&auth, &enc_logi, account).unwrap(), QuickProgress::Connected(7)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn quick_sync_rejects_tampered_encrypted_credential() {
        let account = "fixture-account";
        let (local, auth, mut quick, _, root) = test_quick(account);
        let sync_frame = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 0,
            trust_level: 0,
            device_key: 22,
            service_name: MESSAGE_CENTER_SYNC_SERVICE.into(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&local.uid).unwrap()),
            encrypted_cred: vec![0xAA; 32],
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        });
        let sync_outer = encode_protocol_miconnect_frame(7, auth.local_id, auth.logi_conn_id, &sync_frame, None).unwrap();
        let sync_logi = decode_miconnect_frame(&sync_outer).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
        assert!(quick.handle(&auth, &sync_logi, account).is_err());

        // 账号不匹配的 SyncInfo 同样必须被拒绝。
        let bad_account = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 0,
            trust_level: 0,
            device_key: 22,
            service_name: String::new(),
            uid_feature: Some(UidFeatureInfo::for_account_uid("other-account").unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        });
        let bad_outer = encode_protocol_miconnect_frame(7, 0, auth.logi_conn_id, &bad_account, None).unwrap();
        let bad_logi = decode_miconnect_frame(&bad_outer).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
        assert!(quick.handle(&auth, &bad_logi, account).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn quick_sync_accepts_hyperos_shared_trust_level_while_requiring_encrypted_response() {
        let account = "fixture-account";
        let (local, auth, mut quick, peer_keys, root) = test_quick(account);
        let sync_frame = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x28,
            device_key: 22,
            service_name: String::new(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&local.uid).unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        });
        let sync_outer = encode_protocol_miconnect_frame(7, auth.local_id, auth.logi_conn_id, &sync_frame, None).unwrap();
        let sync_logi = decode_miconnect_frame(&sync_outer).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
        assert!(matches!(quick.handle(&auth, &sync_logi, account).unwrap(), QuickProgress::AwaitingResponse));

        let resp_inner = response_inner_frame(LogiConnResponseFrame {
            status: 0,
            private_data: Vec::new(),
            field3_enabled: true,
            tunnel_capacity: None,
            description: String::new(),
        });
        let plain_outer = encode_protocol_miconnect_frame(7, auth.local_id, auth.logi_conn_id, &resp_inner, None).unwrap();
        let plain_logi = decode_miconnect_frame(&plain_outer).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
        assert!(quick.handle(&auth, &plain_logi, account).is_err());

        let enc_outer = encode_protocol_miconnect_frame(7, auth.local_id, auth.logi_conn_id, &resp_inner, Some(&peer_keys)).unwrap();
        let enc_logi = decode_miconnect_frame(&enc_outer).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
        assert!(matches!(quick.handle(&auth, &enc_logi, account).unwrap(), QuickProgress::Connected(7)));
        let _ = std::fs::remove_dir_all(root);
    }
}
