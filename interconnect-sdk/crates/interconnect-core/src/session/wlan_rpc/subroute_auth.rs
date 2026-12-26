//! WLAN 逻辑子路由的 D2D 密钥刷新、多候选入站解密与回退 `DeviceAuth` 状态机。
//!
//! 当 BLE 并发握手更新了本地 D2D 密钥库，或 HyperOS 在高信任等级子路由要求重新执行
//! `SameAccount` 握手时，本模块仅更新当前子路由自身的加密上下文，不改动物理根会话的
//! MessageCenter 密钥。

use super::super::{
    client_auth::handshake_alert,
    identity::IdentityStores,
    protocol::random_nonzero_u32,
    quick_auth::validate_peer_credential,
    wlan_auth::AuthenticatedWlan,
};
use crate::{
    auth::{
        chain::{SameAccountClientHandshake, SameAccountClientPhase},
        d2d_cipher::DirectionalD2dKeys,
    },
    driver_api::StopToken,
    identity::{bootstrap::BootstrapPaths, cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer},
    wire::{
        logical_channel::encode_protocol_miconnect_frame,
        netbus_frame::{auth_handshake_inner_frame, AuthHandshakeFrame, LogiConnSyncInfoFrame},
    },
};
use anyhow::{bail, ensure, Context, Result};

/// 供 `WlanRpcSession` 按同一运行代次安全加载最新可信存储与本机证书的只读上下文。
#[derive(Clone)]
pub(crate) struct SubrouteAuthContext {
    pub(crate) identity: DeviceIdentity,
    pub(crate) paths: BootstrapPaths,
}

pub(super) enum FallbackProgress {
    InProgress,
    Completed(DirectionalD2dKeys),
}

/// 单条出站子路由在收到 `device_key == 0` 应答后的 `AccountPair` 回退认证状态。
pub(super) struct FallbackAuthState {
    handshake: SameAccountClientHandshake,
    local_key_index: u32,
    peer_key_index: Option<u32>,
}

impl FallbackAuthState {
    pub(super) fn start(
        identity: &DeviceIdentity,
        local_id: u8,
        peer_id: u8,
        connection_id: u32,
    ) -> Result<(Self, Vec<u8>)> {
        let mut handshake = SameAccountClientHandshake::new(identity.clone(), Vec::new(), None)?;
        let first_payload = handshake.start()?;
        let local_key_index = random_nonzero_u32();
        let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: local_key_index,
            data: first_payload,
        });
        let outer = encode_protocol_miconnect_frame(local_id, peer_id, connection_id, &inner, None)?;
        Ok((
            Self {
                handshake,
                local_key_index,
                peer_key_index: None,
            },
            outer,
        ))
    }

    pub(super) fn advance(
        &mut self,
        auth_frame: AuthHandshakeFrame,
        expected_peer: &VerifiedXiaomiPeer,
        route_ids: (u8, u8, u32),
        auth_ctx: &SubrouteAuthContext,
        stop: &StopToken,
    ) -> Result<(Option<Vec<u8>>, FallbackProgress)> {
        if let Some(code) = handshake_alert(&auth_frame.data) {
            bail!("子路由设备认证收到 Alert 帧 ({code:?})");
        }
        let post_auth = matches!(
            self.handshake.phase(),
            SameAccountClientPhase::WaitAccountPairServerNotify
                | SameAccountClientPhase::WaitAccountPairServerFinished
        );
        if auth_frame.key_index != 0 {
            if self
                .peer_key_index
                .is_some_and(|prev| prev != auth_frame.key_index)
                && !post_auth
            {
                bail!("子路由回退认证对端密钥索引在中途变化");
            }
            self.peer_key_index = Some(auth_frame.key_index);
        }

        let reply_payload = self.handshake.handle_server_payload(&auth_frame.data)?;
        let reply_outer = if let Some(data) = reply_payload {
            let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
                key_index: self.local_key_index,
                data,
            });
            Some(encode_protocol_miconnect_frame(
                route_ids.0,
                route_ids.1,
                route_ids.2,
                &inner,
                None,
            )?)
        } else {
            None
        };

        if self.handshake.phase() == SameAccountClientPhase::Complete {
            let verified = self
                .handshake
                .peer()
                .context("子路由设备认证缺少对端证书")?;
            ensure!(
                verified == expected_peer,
                "子路由回退认证对端证书与物理会话不一致"
            );
            let session_key = *self
                .handshake
                .session_key()
                .context("子路由设备认证缺少会话密钥")?;
            let keys = DirectionalD2dKeys::from_shared_session_key(session_key);
            if let Some(peer_ki) = self.peer_key_index.filter(|&k| k != 0) {
                if let Err(error) = IdentityStores::load_for_generation(
                    auth_ctx.paths.clone(),
                    &auth_ctx.identity,
                    stop.clone(),
                )
                .and_then(|mut stores| {
                    stores.record_device_auth(
                        &auth_ctx.identity,
                        verified,
                        self.local_key_index,
                        peer_ki,
                        session_key,
                    )
                }) {
                    tracing::warn!(%error, peer_ki, "保存子路由回退认证 D2D 密钥失败");
                }
            }
            Ok((reply_outer, FallbackProgress::Completed(keys)))
        } else {
            Ok((reply_outer, FallbackProgress::InProgress))
        }
    }
}

/// 读取当前对端证书 DID 最新持久化的出站 D2D 密钥（例如刚由并发 BLE 握手轮换），
/// 若磁盘无更新记录则沿用物理根会话建链时的密钥上下文。
pub(super) fn latest_outbound_d2d(
    auth: &AuthenticatedWlan,
    auth_ctx: Option<&SubrouteAuthContext>,
    stop: &StopToken,
) -> Result<(u32, DirectionalD2dKeys)> {
    if let Some(ctx) = auth_ctx {
        let stores =
            IdentityStores::load_for_generation(ctx.paths.clone(), &ctx.identity, stop.clone())?;
        ensure!(
            stores.contains_verified_peer(auth.peer()),
            "已认证 WLAN 对端的可信凭据已失效"
        );
        if let Some(stored) = stores
            .d2d_keys
            .inbound_authentication_candidates(0, &stores.trusted_peers)
            .into_iter()
            .find(|stored| {
                stored.peer_did() == auth.peer().subject.did && stored.peer_key_index() != 0
            })
        {
            return Ok((stored.peer_key_index(), stored.into_keys()));
        }
    }
    Ok((auth.key_indices().1, auth.keys().clone()))
}

/// 入站子路由 `SyncInfo` 密钥解析结果：支持单阶段内嵌加密 `Request` 与两阶段后续加密 `Request`。
pub(super) enum InboundSyncResolution {
    EmbeddedRequest {
        local_key_index: u32,
        keys: DirectionalD2dKeys,
        clear: Vec<u8>,
    },
    AwaitingRequest {
        local_key_index: u32,
        keys: DirectionalD2dKeys,
    },
}

fn try_decrypt_inbound(
    keys: &DirectionalD2dKeys,
    peer: &VerifiedXiaomiPeer,
    sync: &LogiConnSyncInfoFrame,
) -> Result<Vec<u8>> {
    let clear = keys.open_inbound(&sync.field8_unknown)?;
    if !sync.encrypted_cred.is_empty() {
        let cred = keys.open_inbound(&sync.encrypted_cred)?;
        validate_peer_credential(&cred, peer, false)?;
    }
    Ok(clear)
}

fn try_verify_inbound_cred(
    keys: &DirectionalD2dKeys,
    peer: &VerifiedXiaomiPeer,
    sync: &LogiConnSyncInfoFrame,
) -> Result<()> {
    let cred = keys.open_inbound(&sync.encrypted_cred)?;
    validate_peer_credential(&cred, peer, false)
}

/// 优先用物理会话当前密钥（及根尚未锁定的 `fallback_keys`）解密入站子路由请求；若因对端已轮换
/// D2D 密钥而失败，仅在同证书 DID 的已持久化 D2D 候选中尝试解密，且磁盘候选绝不修改根会话密钥。
/// 当对端采用两阶段子路由握手（`field8_unknown` 为空）时，校验账号与可选凭据后返回 `AwaitingRequest`。
pub(super) fn resolve_inbound_sync(
    auth: &mut AuthenticatedWlan,
    account_uid: &str,
    sync: &LogiConnSyncInfoFrame,
    auth_ctx: Option<&SubrouteAuthContext>,
    stop: &StopToken,
) -> Result<InboundSyncResolution> {
    ensure!(sync.device_key != 0, "逻辑 SyncInfo 缺少非零密钥选择器");
    ensure!(
        sync.uid_feature
            .as_ref()
            .is_some_and(|uid| uid.matches_account_uid(account_uid)),
        "逻辑 SyncInfo 账号不匹配"
    );
    let peer = auth.peer().clone();
    if sync.field8_unknown.is_empty() {
        if sync.encrypted_cred.is_empty() {
            return Ok(InboundSyncResolution::AwaitingRequest {
                local_key_index: auth.key_indices().0,
                keys: auth.keys().clone(),
            });
        }
        match auth.promote_with(true, |keys| try_verify_inbound_cred(keys, &peer, sync)) {
            Ok(()) => {
                return Ok(InboundSyncResolution::AwaitingRequest {
                    local_key_index: auth.key_indices().0,
                    keys: auth.keys().clone(),
                });
            }
            Err(primary_err) => {
                let Some(ctx) = auth_ctx else {
                    return Err(primary_err);
                };
                let stores = IdentityStores::load_for_generation(
                    ctx.paths.clone(),
                    &ctx.identity,
                    stop.clone(),
                )?;
                ensure!(
                    stores.contains_verified_peer(&peer),
                    "已认证 WLAN 对端的可信凭据已失效"
                );
                for stored in stores
                    .d2d_keys
                    .inbound_authentication_candidates(sync.device_key, &stores.trusted_peers)
                {
                    if stored.peer_did() != peer.subject.did || stored.local_key_index() == 0 {
                        continue;
                    }
                    if try_verify_inbound_cred(stored.keys(), &peer, sync).is_ok() {
                        return Ok(InboundSyncResolution::AwaitingRequest {
                            local_key_index: stored.local_key_index(),
                            keys: stored.into_keys(),
                        });
                    }
                }
                return Err(primary_err);
            }
        }
    }
    match auth.promote_with(true, |keys| try_decrypt_inbound(keys, &peer, sync)) {
        Ok(clear) => Ok(InboundSyncResolution::EmbeddedRequest {
            local_key_index: auth.key_indices().0,
            keys: auth.keys().clone(),
            clear,
        }),
        Err(primary_err) => {
            let Some(ctx) = auth_ctx else {
                return Err(primary_err);
            };
            let stores =
                IdentityStores::load_for_generation(ctx.paths.clone(), &ctx.identity, stop.clone())?;
            ensure!(
                stores.contains_verified_peer(&peer),
                "已认证 WLAN 对端的可信凭据已失效"
            );
            for stored in stores
                .d2d_keys
                .inbound_authentication_candidates(sync.device_key, &stores.trusted_peers)
            {
                if stored.peer_did() != peer.subject.did || stored.local_key_index() == 0 {
                    continue;
                }
                if let Ok(clear) = try_decrypt_inbound(stored.keys(), &peer, sync) {
                    return Ok(InboundSyncResolution::EmbeddedRequest {
                        local_key_index: stored.local_key_index(),
                        keys: stored.into_keys(),
                        clear,
                    });
                }
            }
            Err(primary_err)
        }
    }
}

/// 校验出站子路由收到的快速回传 `SyncInfo`；`device_key == 0` 场景在调用方进入回退握手分支。
pub(super) fn validate_reciprocal_sync(
    keys: &DirectionalD2dKeys,
    peer: &VerifiedXiaomiPeer,
    account_uid: &str,
    sync: &LogiConnSyncInfoFrame,
) -> Result<()> {
    // 真实 HyperOS 设备的 SyncInfo.device_key 可能是本端索引、对端索引或小型非零选择器；
    // 真正的密码学认证由本子路由 D2D 密钥的 AEAD 解密与后续加密帧提供。
    ensure!(sync.device_key != 0, "逻辑 SyncInfo 缺少非零密钥选择器");
    ensure!(
        sync.uid_feature
            .as_ref()
            .is_some_and(|uid| uid.matches_account_uid(account_uid)),
        "逻辑 SyncInfo 账号不匹配"
    );
    if sync.encrypted_cred.is_empty() {
        return Ok(());
    }
    let credential = keys.open_inbound(&sync.encrypted_cred)?;
    validate_peer_credential(&credential, peer, false)
}
