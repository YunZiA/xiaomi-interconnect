//! BLE 入站认证与路由归属。平台连接标识只用于隔离会话，不能充当可信设备身份。

use crate::{
    auth::{
        adv_key_store::AdvKeyStore, d2d_cipher::DirectionalD2dKeys, d2d_store::D2dKeyStore,
        peer_store::TrustedPeerStore, trusted_auth::TrustedPeerCredential,
    },
    identity::x509::VerifiedXiaomiPeer,
    netbus::peer::{PeerIdentity, ShortDeviceId},
    wire::{
        logical_channel::{decode_typed_module_payload, PayloadModule},
        netbus_frame::{
            decode_phys_reuse_payload, decode_phys_reuse_payload_v2, LogiConnRequestFrame,
            LogiConnSyncInfoFrame, LogiConnUpgradeFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        },
    },
};
use crate::util::lock_policy::CriticalMutex;
use anyhow::{ensure, Result};
use std::{collections::HashMap, sync::Arc, time::{Duration, Instant}};

mod session;
pub use session::{GattAuthOutput, GattAuthSession};

const ROUTE_TTL: Duration = Duration::from_secs(120);
const MAX_ROUTES: usize = 256;

#[derive(Clone)]
pub struct AuthenticatedPeer {
    pub credential: TrustedPeerCredential,
    pub short_id: String,
}

impl AuthenticatedPeer {
    /// 仅由已验证证书或当前账号的可信存储提供凭据。
    pub fn from_credential(credential: TrustedPeerCredential) -> Option<Self> {
        let short_id = ShortDeviceId::from_cert_did(&credential.did)?.to_string();
        Some(Self { credential, short_id })
    }

    pub fn identity(&self) -> Option<PeerIdentity> {
        PeerIdentity::from_authenticated(Some(&self.short_id), &self.credential.did, None)
    }

    fn verified_peer(&self) -> Result<VerifiedXiaomiPeer> {
        Ok(VerifiedXiaomiPeer {
            subject: self.credential.subject()?,
            public_key: self.credential.public_key_bytes()?,
        })
    }
}

pub type KeyCandidate = (DirectionalD2dKeys, u32, AuthenticatedPeer);

pub fn stored_candidates(store: &D2dKeyStore, trusted: &TrustedPeerStore) -> Vec<KeyCandidate> {
    store.inbound_authentication_candidates(0, trusted).into_iter().filter_map(|record| {
        let peer = AuthenticatedPeer::from_credential(trusted.get(record.peer_did())?.clone())?;
        let index = record.local_key_index();
        Some((record.into_keys(), index, peer))
    }).collect()
}

/// 广播密钥的归属由已验证证书和存储绑定确定，不接受扫描得到的自报身份。
pub fn authenticated_adv_keys(store: &AdvKeyStore, trusted: &TrustedPeerStore) -> Vec<([u8; 32], AuthenticatedPeer)> {
    store.authenticated_remote_keys(trusted).into_iter()
        .filter_map(|(key, peer)| Some((key, AuthenticatedPeer::from_credential(peer)?)))
        .collect()
}

pub struct AuthenticatedQuickSync {
    pub candidate: KeyCandidate,
    pub request: LogiConnRequestFrame,
    pub upgrade: Option<LogiConnUpgradeFrame>,
}

/// BLE 的 MessageCenter 允许认证后带进一步确认的请求；此时必须等加密 ACK 才能进入业务态。
pub fn validate_ble_request(request: &LogiConnRequestFrame, service_allowed: impl Fn(&str) -> bool) -> Result<()> {
    let mut canonical = request.clone();
    if canonical.service_name == super::constants::MESSAGE_CENTER_SYNC_SERVICE {
        ensure!(canonical.request_conn_type == 2, "MessageCenter 未请求 BLE 介质");
        canonical.further_confirm = false;
    }
    super::route_validation::validate_request(&canonical, false, service_allowed)
        .map_err(|_| anyhow::anyhow!("BLE 逻辑 Request 与服务策略不匹配"))
}

/// 快速 SyncInfo 同时验证账号、信任级别、已认证的两个密文和嵌入请求的服务归属。
/// 候选选择器只起索引提示作用，不能替代密钥认证。
pub fn authenticate_quick_sync(
    sync: &LogiConnSyncInfoFrame,
    account_uid: &str,
    candidates: &[KeyCandidate],
    service_allowed: impl Fn(&str) -> bool,
) -> Result<Option<AuthenticatedQuickSync>> {
    ensure!(sync.uid_feature.as_ref().is_some_and(|uid| uid.matches_account_uid(account_uid)), "BLE SyncInfo 账号特征不匹配");
    ensure!(service_allowed(&sync.service_name) && matches!(sync.trust_level, 0x10 | 0x20 | 0x28 | 0x30)
        && sync.timeout != 0, "BLE SyncInfo 服务或信任声明不符合准入策略");
    ensure!(sync.device_key != 0 && !sync.encrypted_cred.is_empty() && !sync.field8_unknown.is_empty(),
        "BLE 快速连接缺少密钥、凭据或请求");
    let mut found: Option<AuthenticatedQuickSync> = None;
    for candidate in candidates {
        let peer = candidate.2.verified_peer()?;
        if !peer.subject.matches_account(account_uid) { continue; }
        let Ok(credential) = candidate.0.open_inbound(&sync.encrypted_cred) else { continue; };
        if super::quick_auth::validate_peer_credential(&credential, &peer, false).is_err() { continue; }
        let Ok(clear) = candidate.0.open_inbound(&sync.field8_unknown) else { continue; };
        let Ok((request, upgrade)) = super::route_validation::decode_request(&clear) else { continue; };
        if validate_ble_request(&request, |service| {
            service == sync.service_name && service_allowed(service)
        }).is_err() || request.trust_level != sync.trust_level || request.timeout != sync.timeout {
            continue;
        }
        if let Some(previous) = found.as_ref() {
            ensure!(is_same_candidate(&previous.candidate, candidate), "BLE 快速连接匹配多个不同认证记录");
        } else {
            found = Some(AuthenticatedQuickSync { candidate: candidate.clone(), request, upgrade });
        }
    }
    Ok(found)
}

#[derive(Clone)]
pub struct AuthorizedRoute {
    pub conn_id: u32,
    pub local_id: u8,
    pub peer_id: u8,
    pub keys: DirectionalD2dKeys,
    pub key_index: u32,
    pub peer: AuthenticatedPeer,
    pub service_name: Option<String>,
    generation: u64,
    last_seen: Instant,
    /// 即使同一逻辑 ID 和密钥再次出现，旧回调也不能沿新绑定应答。
    binding: Arc<()>,
}

pub struct AuthorizedRoutes(CriticalMutex<HashMap<(String, u8), AuthorizedRoute>>);

impl Default for AuthorizedRoutes {
    fn default() -> Self {
        Self(CriticalMutex::new(HashMap::new(), "BLE 已认证路由表"))
    }
}

/// 入/出站共用的物理连接复用头校验。目的逻辑 ID 仍须由当前认证路由匹配。
pub(crate) fn decode_ble_payload_header(data_type: u8, bytes: &[u8]) -> Result<(u8, bool, &[u8])> {
    match data_type {
        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => decode_phys_reuse_payload_v2(bytes),
        TRANS_DATA_TYPE_LOGICAL_PAYLOAD => {
            let (destination, body) = decode_phys_reuse_payload(bytes)?;
            Ok((destination, true, body))
        }
        _ => anyhow::bail!("不是 BLE 逻辑线路载荷"),
    }
}

/// 已匹配认证路由的正文门禁。明文只用于 Networking 兼容控制帧，不交付业务主题。
pub(crate) fn open_ble_payload_body(encrypted: bool, body: &[u8], keys: &DirectionalD2dKeys) -> Result<Vec<u8>> {
    if encrypted { return keys.open_inbound(body); }
    ensure!(decode_typed_module_payload(body).is_ok_and(|(module, _)| module == PayloadModule::Networking), "拒绝 BLE 明文业务载荷");
    Ok(body.to_vec())
}

impl AuthorizedRoutes {
    pub fn bind(&self, source: &str, conn_id: u32, local_id: u8, peer_id: u8, generation: u64, candidate: &KeyCandidate) -> bool {
        self.bind_service(source, conn_id, local_id, peer_id, generation, candidate, None)
    }

    pub fn bind_service(
        &self, source: &str, conn_id: u32, local_id: u8, peer_id: u8, generation: u64,
        candidate: &KeyCandidate, service_name: Option<String>,
    ) -> bool {
        if source.is_empty() || conn_id == 0 || local_id == 0 || peer_id == 0 || candidate.1 == 0 {
            return false;
        }
        let Ok(mut routes) = self.0.lock() else { return false; };
        routes.retain(|_, route| route.generation == generation && route.last_seen.elapsed() < ROUTE_TTL);
        if routes.len() >= MAX_ROUTES && !routes.contains_key(&(source.into(), local_id)) {
            return false;
        }
        routes.retain(|(owner, _), route| !(owner == source && route.conn_id == conn_id));
        routes.insert((source.into(), local_id), AuthorizedRoute {
            conn_id, local_id, peer_id, keys: candidate.0.clone(), key_index: candidate.1,
            peer: candidate.2.clone(), service_name, generation, last_seen: Instant::now(), binding: Arc::new(()),
        });
        true
    }

    pub fn by_conn(&self, source: &str, conn_id: u32, generation: u64) -> Option<AuthorizedRoute> {
        self.0.lock().ok()?.iter().find(|((owner, _), route)| {
            owner == source && route.conn_id == conn_id && route.generation == generation
                && route.last_seen.elapsed() < ROUTE_TTL
        }).map(|(_, route)| route.clone())
    }

    pub fn candidates(&self, source: &str, generation: u64) -> Vec<KeyCandidate> {
        self.0.lock().map(|routes| routes.iter().filter(|((owner, _), route)| {
            owner == source && route.generation == generation && route.last_seen.elapsed() < ROUTE_TTL
        }).map(|(_, route)| (route.keys.clone(), route.key_index, route.peer.clone())).collect())
            .unwrap_or_default()
    }

    fn by_local(&self, source: &str, local_id: u8, generation: u64) -> Option<AuthorizedRoute> {
        let route = self.0.lock().ok()?.get(&(source.into(), local_id))?.clone();
        (route.generation == generation && route.last_seen.elapsed() < ROUTE_TTL).then_some(route)
    }

    pub fn is_current(&self, source: &str, expected: &AuthorizedRoute, generation: u64) -> bool {
        self.by_local(source, expected.local_id, generation)
            .is_some_and(|route| Arc::ptr_eq(&route.binding, &expected.binding))
    }

    pub fn revoke(&self, source: &str, conn_id: Option<u32>) {
        self.0.teardown(|routes| {
            routes.retain(|(owner, _), route| {
                owner != source || conn_id.is_some_and(|conn| conn != route.conn_id)
            });
        });
    }

    pub fn expire(&self, generation: u64) {
        if let Ok(mut routes) = self.0.lock() {
            routes.retain(|_, route| route.generation == generation && route.last_seen.elapsed() < ROUTE_TTL);
        }
    }

    /// 明文只允许沿已认证路由传递 Networking 控制消息，业务正文必须经过 D2D AEAD。
    pub fn decode(&self, source: &str, generation: u64, data_type: u8, bytes: &[u8]) -> Option<(AuthorizedRoute, Vec<u8>)> {
        let (dest, encrypted, body) = decode_ble_payload_header(data_type, bytes).ok()?;
        let route = self.by_local(source, dest, generation)?;
        let plaintext = open_ble_payload_body(encrypted, body, &route.keys).ok()?;
        let mut routes = self.0.lock().ok()?;
        let current = routes.get_mut(&(source.into(), dest))?;
        if !Arc::ptr_eq(&current.binding, &route.binding)
            || current.generation != generation || current.last_seen.elapsed() >= ROUTE_TTL {
            return None;
        }
        current.last_seen = Instant::now();
        Some((route, plaintext))
    }
}

pub fn is_same_candidate(a: &KeyCandidate, b: &KeyCandidate) -> bool {
    a.2.credential == b.2.credential && a.0.inbound == b.0.inbound && a.0.outbound == b.0.outbound
}

/// 如果多个匹配记录代表不同的密钥或可信证书，拒绝歧义。
pub fn unique_candidate(candidates: &[KeyCandidate], mut matches: impl FnMut(&KeyCandidate) -> bool) -> Option<&KeyCandidate> {
    let mut found = None;
    for candidate in candidates.iter().filter(|candidate| matches(candidate)) {
        if let Some(previous) = found {
            if !is_same_candidate(previous, candidate) { return None; }
        }
        found = Some(candidate);
    }
    found
}

#[cfg(test)]
pub(crate) mod tests;
