//! 已认证会话使用的本机身份、信任存储及对端显示属性。
use super::constants::WIFI_LAN1_MEDIUM_TYPE;
use crate::auth::adv_key_store::AdvKeyStore;
use crate::auth::d2d_store::D2dKeyStore;
use crate::auth::peer_store::TrustedPeerStore;
use crate::identity::bootstrap::BootstrapPaths;
use crate::identity::cert_enrol::DeviceIdentity;
use crate::identity::profile::LinuxDeviceProfile;
use crate::identity::x509::VerifiedXiaomiPeer;
use crate::wire::netbus_frame::DeviceInfo;
use crate::wire::netbus_frame::NetworkInfo;
use crate::wire::netbus_frame::OptionalBool;
use crate::wire::netbus_frame::WifiCapabilites;
use crate::wire::sync_frame::build_same_account_certificate_credential;
use crate::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::wire::sync_frame::TrustedGroupInfoFrame;
use crate::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE;
use crate::host_api::{HostAdapter, HostSnapshot};
use anyhow::bail;
use anyhow::Context;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::Digest;
use sha2::Sha256;
use crate::util::lock_policy::CriticalMutex;
use std::sync::{Arc, MutexGuard};

/// 首次 DeviceAuth 与快速连接共用的账号级信任/密钥存储，禁止通过 Debug 暴露。
pub struct IdentityStores {
    pub paths: BootstrapPaths,
    pub trusted_peers: TrustedPeerStore,
    pub d2d_keys: D2dKeyStore,
    pub adv_keys: AdvKeyStore,
    stop: crate::driver_api::StopToken,
}

impl IdentityStores {
    /// 可信证书与 D2D 记录必须整体刷新；读取失败时不允许使用混合代次的认证材料。
    pub fn reload_from_disk(&mut self, identity: &DeviceIdentity) -> anyhow::Result<()> {
        let stop = self.stop.clone();
        stop.with_running(|| {
            identity.verified_enrolled_material()?;
            let trusted_peers = TrustedPeerStore::load(&self.paths.trusted_peers, identity)?;
            let d2d_keys = D2dKeyStore::load(&self.paths.d2d_keys, identity, &trusted_peers)?;
            let adv_keys = AdvKeyStore::load_or_create(&self.paths.adv_keys, identity)?;
            self.trusted_peers = trusted_peers;
            self.d2d_keys = d2d_keys;
            self.adv_keys = adv_keys;
            Ok(())
        })
    }

    pub fn load(paths: BootstrapPaths, identity: &DeviceIdentity) -> anyhow::Result<Self> {
        Self::load_for_generation(paths, identity, Default::default())
    }

    pub fn load_for_generation(paths: BootstrapPaths, identity: &DeviceIdentity, stop: crate::driver_api::StopToken) -> anyhow::Result<Self> {
        stop.clone().with_running(|| {
        identity.verified_enrolled_material()?;
        let trusted_peers = TrustedPeerStore::load(&paths.trusted_peers, identity)
            .context("load Xiaomi trusted-peer store")?;
        let d2d_keys = D2dKeyStore::load(&paths.d2d_keys, identity, &trusted_peers)
            .context("load Xiaomi D2D key store")?;
        let adv_keys = AdvKeyStore::load_or_create(&paths.adv_keys, identity)
            .context("load Xiaomi advertising-key store")?;
        Ok(Self {
            paths,
            trusted_peers,
            d2d_keys,
            adv_keys,
            stop,
        })
        })
    }

    pub fn record_device_auth(
        &mut self,
        identity: &DeviceIdentity,
        peer: &VerifiedXiaomiPeer,
        local_key_index: u32,
        peer_key_index: u32,
        shared_session_key: [u8; 32],
    ) -> anyhow::Result<()> {
        let stop = self.stop.clone();
        stop.with_running(|| {
            // 多个网络握手各自持有快照。提交门禁内必须先合并同代次最新落盘记录，
            // 否则旧快照会覆盖另一条已完成认证的可信设备。
            let mut trusted_peers = TrustedPeerStore::load(&self.paths.trusted_peers, identity)?;
            trusted_peers.record_account_pair(peer)
                .context("persist certificate-authenticated Xiaomi peer")?;
            // 证书轮换后先清理旧的 D2D 记录，再写入已认证的新密钥。
            let mut d2d_keys = D2dKeyStore::load(&self.paths.d2d_keys, identity, &trusted_peers)
                .context("refresh Xiaomi D2D key store after trust update")?;
            d2d_keys.record_device_auth(
                peer, local_key_index, peer_key_index, shared_session_key, &trusted_peers,
            ).context("persist authenticated Xiaomi D2D key context")?;
            self.trusted_peers = trusted_peers;
            self.d2d_keys = d2d_keys;
            println!(
                "同账号设备信任与 D2D 快速连接密钥已安全保存（可信设备 {}，可用密钥 {}）。",
                self.trusted_peers.len(), self.d2d_keys.len()
            );
            Ok(())
        })
    }

    pub fn contains_verified_peer(&self, peer: &VerifiedXiaomiPeer) -> bool {
        self.trusted_peers.contains_verified_peer(peer)
    }

    /// 使用调用方预计算的公钥 SHA-256 指纹校验对端是否仍在当前可信集合中。
    pub(crate) fn contains_verified_peer_with_fingerprint(
        &self,
        peer: &VerifiedXiaomiPeer,
        fingerprint: &[u8; 32],
    ) -> bool {
        self.trusted_peers
            .contains_verified_peer_with_fingerprint(peer, fingerprint)
    }

    /// 在已认证的当前代次线路上接收远端 AdvKey 后合并落盘，旧证书或旧运行代次不能写入。
    pub fn record_authenticated_adv_key(
        &mut self,
        identity: &DeviceIdentity,
        peer: &VerifiedXiaomiPeer,
        key: [u8; 32],
    ) -> anyhow::Result<()> {
        let stop = self.stop.clone();
        stop.with_running(|| {
            let trusted_peers = TrustedPeerStore::load(&self.paths.trusted_peers, identity)?;
            anyhow::ensure!(trusted_peers.get(&peer.subject.did).is_some_and(|credential| {
                credential.subject().is_ok_and(|subject| subject == peer.subject)
                    && credential.public_key_bytes().is_ok_and(|public_key| public_key == peer.public_key)
            }), "广播密钥所属的可信证书已经失效");
            let d2d_keys = D2dKeyStore::load(&self.paths.d2d_keys, identity, &trusted_peers)?;
            let mut adv_keys = AdvKeyStore::load_or_create(&self.paths.adv_keys, identity)?;
            adv_keys.record_authenticated_remote(peer, key)?;
            self.trusted_peers = trusted_peers;
            self.d2d_keys = d2d_keys;
            self.adv_keys = adv_keys;
            Ok(())
        })
    }

    /// 使用过期握手快照完成的快速连接必须在交付前重新确认原 D2D 记录仍有效。
    pub(crate) fn validate_current_d2d(
        &mut self,
        identity: &DeviceIdentity,
        peer: &VerifiedXiaomiPeer,
        local_index: u32,
        peer_index: u32,
        keys: &crate::auth::d2d_cipher::DirectionalD2dKeys,
    ) -> anyhow::Result<()> {
        self.reload_from_disk(identity)?;
        anyhow::ensure!(self.contains_verified_peer(peer), "快速连接的可信证书已失效");
        let valid = self.d2d_keys.inbound_authentication_candidates(local_index, &self.trusted_peers)
            .into_iter().any(|stored| stored.peer_did() == peer.subject.did
                && stored.local_key_index() == local_index && stored.peer_key_index() == peer_index
                && stored.keys().inbound == keys.inbound && stored.keys().outbound == keys.outbound);
        anyhow::ensure!(valid, "快速连接的 D2D 记录已替换");
        Ok(())
    }
}

pub type SharedIdentityStores = Arc<CriticalMutex<IdentityStores>>;

#[cfg(test)]
mod store_tests {
    use super::*;
    use crate::{driver_api::StopToken, identity::{cert_enrol::local_test_identity::TestAuthority, x509::verify_xiaomi_leaf_at}};

    #[test]
    fn independent_handshake_snapshots_merge_commits_in_one_running_generation() {
        let authority = TestAuthority::new();
        let (_, local) = authority.identity("fixture-account");
        let (_, first) = authority.identity("fixture-account");
        let (_, second) = authority.identity("fixture-account");
        let verified = |identity: &DeviceIdentity| {
            verify_xiaomi_leaf_at(&identity.leaf_certificate_der().unwrap(),
                &identity.level2_certificate_der().unwrap(), crate::util::clock::unix_seconds()).unwrap()
        };
        let first = verified(&first);
        let second = verified(&second);
        let root = std::env::temp_dir().join(format!("auth-store-fixture-{}", uuid::Uuid::new_v4()));
        let paths = BootstrapPaths::for_data_dir(&root);
        let stop = StopToken::default();
        let mut snapshot_a = IdentityStores::load_for_generation(paths.clone(), &local, stop.clone()).unwrap();
        let mut snapshot_b = IdentityStores::load_for_generation(paths.clone(), &local, stop.clone()).unwrap();
        assert_eq!(snapshot_a.trusted_peers.len(), 0);
        assert_eq!(snapshot_b.trusted_peers.len(), 0);
        snapshot_a.record_device_auth(&local, &first, 11, 12, [7; 32]).unwrap();
        snapshot_b.record_device_auth(&local, &second, 21, 22, [8; 32]).unwrap();
        snapshot_a.record_authenticated_adv_key(&local, &first, [17; 32]).unwrap();
        snapshot_b.record_authenticated_adv_key(&local, &second, [18; 32]).unwrap();
        let stored = IdentityStores::load_for_generation(paths.clone(), &local, stop.clone()).unwrap();
        assert!(stored.contains_verified_peer(&first));
        assert!(stored.contains_verified_peer(&second));
        assert_eq!(stored.d2d_keys.len(), 2);
        let remote_keys = stored.adv_keys.authenticated_remote_keys(&stored.trusted_peers);
        assert_eq!(remote_keys.len(), 2);
        assert!(remote_keys.iter().any(|(key, _)| *key == [17; 32]));
        assert!(remote_keys.iter().any(|(key, _)| *key == [18; 32]));
        stop.request_stop();
        assert!(snapshot_a.record_device_auth(&local, &first, 31, 32, [9; 32]).is_err());
        assert!(snapshot_b.record_authenticated_adv_key(&local, &second, [19; 32]).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stale_d2d_snapshot_preserves_other_commits() {
        let authority = TestAuthority::new();
        let (_, local) = authority.identity("fixture-account");
        let (_, remote) = authority.identity("fixture-account");
        let peer = verify_xiaomi_leaf_at(&remote.leaf_certificate_der().unwrap(),
            &remote.level2_certificate_der().unwrap(), crate::util::clock::unix_seconds()).unwrap();
        let root = std::env::temp_dir().join(format!("d2d-transaction-fixture-{}", uuid::Uuid::new_v4()));
        let paths = BootstrapPaths::for_data_dir(&root);
        let mut stores = IdentityStores::load(paths.clone(), &local).unwrap();
        stores.record_device_auth(&local, &peer, 11, 12, [7; 32]).unwrap();
        let mut stale = D2dKeyStore::load(&paths.d2d_keys, &local, &stores.trusted_peers).unwrap();
        assert!(D2dKeyStore::update_peer_key(&paths.d2d_keys, &peer.subject.did, [8; 32], 22, Some(21)));
        stale.record_device_auth(&peer, 31, 32, [9; 32], &stores.trusted_peers).unwrap();
        let committed = D2dKeyStore::load(&paths.d2d_keys, &local, &stores.trusted_peers).unwrap();
        assert_eq!(committed.len(), 3, "旧快照不得覆盖同一存储中其他已提交记录");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn identity_store_rejects_mismatched_local_certificate_metadata() {
        let authority = TestAuthority::new();
        let (_, mut identity) = authority.identity("fixture-account");
        assert!(identity.verified_enrolled_material().is_ok());
        identity.uid = "fixture-other-account".into();
        let root = std::env::temp_dir().join(format!("auth-invalid-local-fixture-{}", uuid::Uuid::new_v4()));
        assert!(IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&root), &identity, StopToken::default(),
        ).is_err());
        assert!(!root.exists());
    }

    #[test]
    fn fingerprint_peer_check_rejects_revocation_account_switch_and_stopped_generation() {
        let authority = TestAuthority::new();
        let (_, local) = authority.identity("fixture-account-a");
        let (_, remote) = authority.identity("fixture-account-a");
        let (_, other_account_local) = authority.identity("fixture-account-b");
        let peer = verify_xiaomi_leaf_at(
            &remote.leaf_certificate_der().unwrap(),
            &remote.level2_certificate_der().unwrap(),
            crate::util::clock::unix_seconds(),
        )
        .unwrap();
        let fingerprint: [u8; 32] = Sha256::digest(peer.public_key).into();

        let root_a = std::env::temp_dir().join(format!(
            "auth-fp-revoke-a-{}",
            uuid::Uuid::new_v4()
        ));
        let root_b = std::env::temp_dir().join(format!(
            "auth-fp-revoke-b-{}",
            uuid::Uuid::new_v4()
        ));
        let paths_a = BootstrapPaths::for_data_dir(&root_a);
        let paths_b = BootstrapPaths::for_data_dir(&root_b);
        let stop = StopToken::default();

        let mut stores =
            IdentityStores::load_for_generation(paths_a.clone(), &local, stop.clone()).unwrap();
        stores
            .record_device_auth(&local, &peer, 11, 12, [7; 32])
            .unwrap();

        let parses_before = crate::auth::trusted_auth::public_key_parse_calls();
        for _ in 0..1_000 {
            assert!(stores.contains_verified_peer_with_fingerprint(&peer, &fingerprint));
        }
        assert_eq!(
            crate::auth::trusted_auth::public_key_parse_calls() - parses_before,
            0,
            "重复校验同一已认证对端不应重复解析公钥"
        );

        // 换号后的新账号存储不得认可旧账号的可信凭据。
        let other_stores = IdentityStores::load_for_generation(
            paths_b,
            &other_account_local,
            StopToken::default(),
        )
        .unwrap();
        assert!(!other_stores.contains_verified_peer_with_fingerprint(&peer, &fingerprint));

        // 凭据撤销（移除文件并重载）后必须拒绝旧凭据。
        std::fs::remove_file(&paths_a.trusted_peers).unwrap();
        stores.reload_from_disk(&local).unwrap();
        assert!(!stores.contains_verified_peer_with_fingerprint(&peer, &fingerprint));

        // 运行代次停止后不得再刷新或提交旧代次认证材料。
        stop.request_stop();
        assert!(stores.reload_from_disk(&local).is_err());

        let _ = std::fs::remove_dir_all(root_a);
        let _ = std::fs::remove_dir_all(root_b);
    }
}

pub fn lock_identity_stores(
    stores: &SharedIdentityStores,
) -> anyhow::Result<MutexGuard<'_, IdentityStores>> {
    stores.lock()
}

/// 从物理发现及可信设备信息交换获得的显示属性，不替代认证证书中的身份。
#[derive(Clone)]
pub struct PeerDisplayInfo {
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub name_rank: u8,
    pub device_type: Option<u32>,
}

impl PeerDisplayInfo {
    pub fn from_physical(device: &DeviceInfo) -> Self {
        let mut display = Self {
            device_id: crate::netbus::peer::ShortDeviceId::from_hex(&device.device_id).map(|id| id.to_string()),
            device_name: None,
            name_rank: 0,
            device_type: None,
        };
        display.update_name(&device.device_name, 3);
        display.update_device_type(device.device_type);
        display
    }

    pub fn update_from_trusted(&mut self, device: &TrustedDeviceInfoFrame) {
        use crate::netbus::peer::ShortDeviceId;
        if let Some(id) = ShortDeviceId::from_hex(&device.device_id_short).or_else(|| ShortDeviceId::from_hex(&device.device_id)) {
            self.device_id = Some(id.to_string());
        }
        self.update_name(&device.market_name, 2);
        self.update_name(&device.model_name, 1);
        if device.device_type > 0 {
            self.update_device_type(device.device_type as u32);
        }
    }

    pub fn update_name(&mut self, value: &str, rank: u8) {
        let Some(value) = sanitize_device_name(value) else {
            return;
        };
        if self.device_name.is_none() || rank > self.name_rank {
            self.device_name = Some(value);
            self.name_rank = rank;
        }
    }

    pub fn update_device_type(&mut self, device_type: u32) {
        if device_type != 0 {
            self.device_type = Some(device_type);
        }
    }

    pub fn source_type(&self, peer: &VerifiedXiaomiPeer) -> &'static str {
        xiaomi_source_device_type(self.device_type.unwrap_or(peer.subject.device_type))
    }

    pub fn source_name(&self, peer: &VerifiedXiaomiPeer) -> String {
        if let Some(name) = &self.device_name {
            return name.clone();
        }
        match self.source_type(peer) {
            "phone" => "小米手机".to_owned(),
            "pad" => "小米平板".to_owned(),
            "pc" => "小米电脑".to_owned(),
            _ => "小米设备".to_owned(),
        }
    }

    pub fn canonical_short_id(&self, peer: &VerifiedXiaomiPeer) -> String {
        crate::netbus::peer::PeerIdentity::from_authenticated(
            self.device_id.as_deref(), &peer.subject.did, None,
        )
        .map(|identity| identity.short_id.to_string())
        .unwrap_or_else(|| peer.subject.did.clone())
    }
}

pub fn sanitize_device_name(value: &str) -> Option<String> {
    let candidate: String = value
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(128)
        .collect();
    let candidate = candidate.trim();
    (!candidate.is_empty()).then(|| candidate.to_owned())
}

pub fn xiaomi_source_device_type(device_type: u32) -> &'static str {
    crate::device_type::source_label(device_type)
}

pub fn physical_peer_did_candidates(device: &DeviceInfo) -> anyhow::Result<Vec<String>> {
    let mut candidates = Vec::new();
    for raw in [
        Some(device.device_id.as_str()),
        device
            .has_temp_device_id
            .then_some(device.temp_device_id.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        if raw.is_empty() || raw.len() > 512 || raw.chars().any(char::is_control) {
            continue;
        }
        if !candidates.iter().any(|candidate| candidate == raw) {
            candidates.push(raw.to_owned());
        }
        let certificate_did = URL_SAFE_NO_PAD.encode(Sha256::digest(raw.as_bytes()));
        if !candidates
            .iter()
            .any(|candidate| candidate == &certificate_did)
        {
            candidates.push(certificate_did);
        }
    }
    if candidates.is_empty() {
        bail!("phone physical sync request omitted a usable device identity");
    }
    Ok(candidates)
}

/// 设备信息版本与 mDNS 的 16 位在线版本属于不同字段，避免回退到旧介质能力缓存。
pub(crate) fn current_device_info_state_version() -> u32 {
    51000 + ((std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_secs() % 2700) as u32)
}

/// 与小米原生 `OfflineAssistantManager::Startup` 对齐的子介质在线码键集合。
const LOCAL_ONLINE_CODE_MEDIA: [u32; 4] = [
    crate::wire::ble_constants::netbus_medium::BLE,
    crate::wire::ble_constants::netbus_medium::WIFI_LAN_ALT1,
    crate::wire::ble_constants::netbus_medium::ETHERNET,
    crate::wire::ble_constants::netbus_medium::WLAN_ON_P2P,
];

pub fn build_local_trusted_device_info(
    host: &dyn HostAdapter,
    snapshot: &HostSnapshot,
    profile: &LinuxDeviceProfile,
    identity: &DeviceIdentity,
    local_adv_key: &[u8; 32],
) -> anyhow::Result<TrustedDeviceInfoFrame> {
    if identity.uid.is_empty() {
        bail!("Xiaomi account UID is unavailable for trusted-device sync");
    }
    let account_id = hex::encode(Sha256::digest(identity.uid.as_bytes()));
    let local_device = &snapshot.local_device;
    let device_name = if local_device.device_name.trim().is_empty() {
        local_device.model_name.clone()
    } else {
        local_device.device_name.chars().take(128).collect()
    };
    let same_account_credential = build_same_account_certificate_credential(identity)?;
    // 使用 51000+ 基数并保持在 u16 范围内，确保每次同步的版本号高于历史缓存值。
    let state_ver = current_device_info_state_version();
    let network = host.local_network_identity();
    let mut online_codes = std::collections::HashMap::new();
    for medium in LOCAL_ONLINE_CODE_MEDIA {
        online_codes.insert(medium, state_ver);
    }
    Ok(TrustedDeviceInfoFrame {
        device_name,
        device_type: local_device.device_type as i32,
        os_type: host.local_os_type(local_device),
        device_id: profile.device_id_short_hex(),
        device_id_short: profile.device_id_short_hex(),
        br_mac: network.bluetooth_mac.clone(),
        wifi_mac: network.wifi_mac,
        softbus_features: 0xbfef,
        account_id,
        business_services: local_device.capabilities.business_services.iter().cloned().map(Into::into).collect(),
        adv_key: local_adv_key.to_vec(),
        trusted_group: Some(TrustedGroupInfoFrame {
            trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
            same_account_credential,
            ..Default::default()
        }),
        state_version: state_ver,
        mdns_online_code: state_ver,
        online_codes,
        build_region: "cn".to_owned(),
        market_name: local_device.model_name.clone(),
        // `medium_types`（tag 21）代表对端 `DevRepo` 中的当前在线介质集合，而非能力掩码；
        // 小米原生设备发 `0`，由接收方按真实连接追加（WLAN=128 / BLE=2），避免断网后残留幽灵在线态。
        medium_types: 0,
        model_name: local_device.model_name.clone(),
        wifi_switch: 1,
        wifi_connect_status: 1,
        ble_switch: if host.wlan_only_identity() { 0 } else { 1 },
        lyra_switch: 1,
        os_version: std::env::consts::OS.to_owned(),
        bond_ble_mac: network.bluetooth_mac,
        origin_account_id: identity.uid.clone(),
        // 省略端点字段会导致对端通道请求返回 15011（无法取得设备链接地址）。
        kcp_port: u32::from(crate::discovery::mdns::FIXED_INBOUND_KCP_PORT),
        uid: identity.uid.parse::<u32>().unwrap_or(0),
        ip: network.ip,
        ssid: network.ssid,
        ..Default::default()
    })
}


/// 独立局域网接收身份在主动与被动同步中都省略字段 10。仅清除 P2P 位仍会发出基础能力值。
/// 参照 mi-hyperconnect-lite 的 LAN-ONLY.md（c7d1cafd），保留其他身份的线路声明。
pub(super) fn wlan_capabilities(
    device_type: u32,
    peer_on_lan: Option<bool>,
    p2p: &crate::transport::p2p::P2pPolicy,
) -> Option<WifiCapabilites> {
    use crate::device_type::DeviceKind;
    if DeviceKind::from_lyra_type(device_type) == DeviceKind::OtherPc
        && p2p.p2p_preference() == crate::transport::p2p::P2pPreference::Never
    {
        return None;
    }
    Some(WifiCapabilites { value: p2p.wifi_capabilities(peer_on_lan) })
}

pub fn local_device_info_with_uid(
    device_name: &str,
    profile: &LinuxDeviceProfile,
    device_type: u32,
    account_uid: &str,
    peer_on_lan: Option<bool>,
    p2p: &crate::transport::p2p::P2pPolicy,
) -> DeviceInfo {
    let device_type = if device_type == 0 {
        crate::identity::cert_enrol::XIAOMI_DEVICE_TYPE_PC
    } else {
        device_type
    };
    let uid_hash_hex = if !account_uid.is_empty() {
        hex::encode_upper(crate::identity::profile::account_hash_for_uid(account_uid))
    } else {
        String::new()
    };
    DeviceInfo {
        field1_unknown: 0,
        // 物理同步使用与 mDNS 相同的八位短 ID；原始 UUID 会导致后续路由缓存不一致。
        device_id: profile.device_id_short_hex(),
        has_temp_device_id: !uid_hash_hex.is_empty(),
        temp_device_id: uid_hash_hex,
        device_type,
        device_name: device_name.to_owned(),
        field7_unknown: 0,
        field8_unknown: String::new(),
        group_id: 0,
        wifi_capabilities: wlan_capabilities(device_type, peer_on_lan, p2p),
        field11_unknown: None,
        field12_unknown: None,
        field13_unknown: 0,
        field14_unknown: 0,
        field15_unknown: String::new(),
        field16_unknown: String::new(),
    }
}

pub fn local_network_infos(peer_on_lan: Option<bool>, p2p: &crate::transport::p2p::P2pPolicy) -> Vec<NetworkInfo> {
    let mut infos = vec![NetworkInfo {
        medium_type: WIFI_LAN1_MEDIUM_TYPE,
        state: 0,
        connected: true,
        is_owner: Some(OptionalBool { value: false }),
    }];
    // 无法加入 Wi-Fi Direct 组的平台不声明 P2P 介质（见 `wifi_p2p` 的局域网优先策略）。
    if p2p.p2p_advertise_medium_for(peer_on_lan) {
        infos.push(NetworkInfo {
            medium_type: crate::transport::p2p::P2P_MEDIUM_TYPE,
            state: 0,
            connected: true,
            is_owner: Some(OptionalBool { value: false }),
        });
    }
    infos
}

#[cfg(test)]
mod tests {
    use super::build_local_trusted_device_info;
    use crate::{
        domain::{hardware::HardwareDescriptor, peer::ShortDeviceId},
        host_api::{
            HostAdapter, HostSnapshot, LocalCapabilities, LocalDeviceDescriptor,
            LocalInterfaceInfo, LocalNetworkIdentity,
        },
        identity::cert_enrol::local_test_identity::TestAuthority,
        wire::{
            ble_constants::netbus_medium,
            sync_frame::{build_device_info_sync, parse_device_info_exchange, DeviceInfoExchange},
        },
    };
    use std::collections::BTreeSet;

    struct FixtureHost;
    impl HostAdapter for FixtureHost {
        fn snapshot(&self) -> HostSnapshot {
            HostSnapshot {
                revision: 1,
                identity_revision: 1,
                local_device: LocalDeviceDescriptor {
                    device_id: "CAFEBABE".into(),
                    device_name: "Demo-PC".into(),
                    device_type: 4,
                    local_ble_short_id: ShortDeviceId::from_hex("CAFEBABE").unwrap(),
                    model_name: "Demo Model".into(),
                    capabilities: LocalCapabilities {
                        business_services: Vec::new(),
                        mdns_extensions: Vec::new(),
                    },
                },
                account: None,
            }
        }
        fn hardware_descriptor(&self) -> HardwareDescriptor {
            ["fixture", "fixture", "fixture", "fixture"]
                .map(String::from)
                .into()
        }
        fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
            Vec::new()
        }
        fn local_network_identity(&self) -> LocalNetworkIdentity {
            LocalNetworkIdentity {
                ip: "192.0.2.10".into(),
                ssid: "DemoWifi".into(),
                wifi_mac: "02:00:00:00:00:01".into(),
                bluetooth_mac: "02:00:00:00:00:02".into(),
            }
        }
    }

    #[test]
    fn local_trusted_device_info_omits_phantom_online_mediums() {
        let authority = TestAuthority::new();
        let (profile, identity) = authority.identity("12345678");
        let host = FixtureHost;
        let snapshot = host.snapshot();
        let info = build_local_trusted_device_info(&host, &snapshot, &profile, &identity, &[0xAB; 32])
            .expect("build local trusted device info");

        assert_eq!(
            info.medium_types, 0,
            "SyncDeviceInfo 的 medium_types 必须恒为 0，避免向对端 DevRepo 注入幽灵在线介质"
        );
        let keys: BTreeSet<u32> = info.online_codes.keys().copied().collect();
        let expected: BTreeSet<u32> = [
            netbus_medium::BLE,
            netbus_medium::WIFI_LAN_ALT1,
            netbus_medium::ETHERNET,
            netbus_medium::WLAN_ON_P2P,
        ]
        .into_iter()
        .collect();
        assert_eq!(keys, expected);
        assert!(!info.online_codes.contains_key(&netbus_medium::WIFI_P2P));
        assert!(!info.online_codes.contains_key(&netbus_medium::WIFI_LAN));

        let wire = build_device_info_sync(info).expect("encode local trusted device info");
        match parse_device_info_exchange(&wire).expect("decode local trusted device info") {
            DeviceInfoExchange::Request { device } => assert_eq!(device.medium_types, 0),
            _ => panic!("expected DeviceInfoExchange::Request"),
        }
    }
}
