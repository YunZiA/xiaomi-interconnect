//! identity responsibilities of the Xiaomi inbound service.
use super::constants::WIFI_LAN1_MEDIUM_TYPE;
use super::constants::WIFI_LAN_MEDIUM_GROUP;
use crate::continuity::auth::adv_key_store::AdvKeyStore;
use crate::continuity::auth::d2d_store::D2dKeyStore;
use crate::continuity::auth::peer_store::TrustedPeerStore;
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::x509::VerifiedXiaomiPeer;
use crate::continuity::wire::netbus_frame::DeviceInfo;
use crate::continuity::wire::netbus_frame::NetworkInfo;
use crate::continuity::wire::netbus_frame::OptionalBool;
use crate::continuity::wire::netbus_frame::WifiCapabilites;
use crate::continuity::wire::sync_frame::build_same_account_certificate_credential;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::sync_frame::TrustedGroupInfoFrame;
use crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE;
use crate::host::config::AppConfig;
use anyhow::bail;
use anyhow::Context;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

/// Account-scoped trust/key state used by both first-contact DeviceAuth and
/// phone-initiated quick connections. None of these types implement `Debug`, so
/// key or stable identity material cannot accidentally reach diagnostics.
pub(super) struct IdentityStores {
    pub(super) paths: BootstrapPaths,
    pub(super) trusted_peers: TrustedPeerStore,
    pub(super) d2d_keys: D2dKeyStore,
    pub(super) adv_keys: AdvKeyStore,
}

impl IdentityStores {
    pub(super) fn reload_from_disk(&mut self, identity: &DeviceIdentity) {
        if let Ok(trusted_peers) = TrustedPeerStore::load(&self.paths.trusted_peers, identity) {
            if let Ok(d2d_keys) = D2dKeyStore::load(&self.paths.d2d_keys, identity, &trusted_peers) {
                self.d2d_keys = d2d_keys;
            }
            self.trusted_peers = trusted_peers;
        }
        if let Ok(adv_keys) = AdvKeyStore::load_or_create(&self.paths.adv_keys, identity) {
            self.adv_keys = adv_keys;
        }
    }

    pub(super) fn load(paths: BootstrapPaths, identity: &DeviceIdentity) -> anyhow::Result<Self> {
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
        })
    }

    pub(super) fn record_device_auth(
        &mut self,
        identity: &DeviceIdentity,
        peer: &VerifiedXiaomiPeer,
        local_key_index: u32,
        peer_key_index: u32,
        shared_session_key: [u8; 32],
    ) -> anyhow::Result<()> {
        self.trusted_peers
            .record_account_pair(peer)
            .context("persist certificate-authenticated Xiaomi peer")?;
        // Reload after a possible certificate rotation so stale D2D records are
        // pruned before the newly authenticated key is committed.
        self.d2d_keys = D2dKeyStore::load(&self.paths.d2d_keys, identity, &self.trusted_peers)
            .context("refresh Xiaomi D2D key store after trust update")?;
        self.d2d_keys
            .record_device_auth(
                peer,
                local_key_index,
                peer_key_index,
                shared_session_key,
                &self.trusted_peers,
            )
            .context("persist authenticated Xiaomi D2D key context")?;
        println!(
            "同账号设备信任与 D2D 快速连接密钥已安全保存（可信设备 {}，可用密钥 {}）。",
            self.trusted_peers.len(),
            self.d2d_keys.len()
        );
        Ok(())
    }
}

pub(super) type SharedIdentityStores = Arc<Mutex<IdentityStores>>;

pub(super) fn lock_identity_stores(
    stores: &SharedIdentityStores,
) -> anyhow::Result<MutexGuard<'_, IdentityStores>> {
    stores
        .lock()
        .map_err(|_| anyhow::anyhow!("Xiaomi identity store lock is poisoned"))
}

/// Privacy-safe UI metadata learned from Xiaomi's physical/trusted device-info
/// exchanges. The authenticated certificate remains the source identity; this
/// record is only the human-readable label attached to clipboard history.
#[derive(Clone)]
pub(super) struct PeerDisplayInfo {
    pub(super) device_id: Option<String>,
    pub(super) device_name: Option<String>,
    pub(super) name_rank: u8,
    pub(super) device_type: Option<u32>,
}

impl PeerDisplayInfo {
    pub(super) fn from_physical(device: &DeviceInfo) -> Self {
        let trimmed = device.device_id.trim();
        let mut display = Self {
            device_id: (!trimmed.is_empty()).then(|| {
                trimmed
                    .chars()
                    .take(8)
                    .collect::<String>()
                    .to_ascii_uppercase()
            }),
            device_name: None,
            name_rank: 0,
            device_type: None,
        };
        display.update_name(&device.device_name, 3);
        display.update_device_type(device.device_type);
        display
    }

    pub(super) fn update_from_trusted(&mut self, device: &TrustedDeviceInfoFrame) {
        let short = device.device_id_short.trim();
        if !short.is_empty() {
            self.device_id = Some(short.to_ascii_uppercase());
        } else {
            let trimmed = device.device_id.trim();
            if !trimmed.is_empty() {
                self.device_id = Some(
                    trimmed
                        .chars()
                        .take(8)
                        .collect::<String>()
                        .to_ascii_uppercase(),
                );
            }
        }
        self.update_name(&device.market_name, 2);
        self.update_name(&device.model_name, 1);
        if device.device_type > 0 {
            self.update_device_type(device.device_type as u32);
        }
    }

    pub(super) fn update_name(&mut self, value: &str, rank: u8) {
        let Some(value) = sanitize_device_name(value) else {
            return;
        };
        if self.device_name.is_none() || rank > self.name_rank {
            self.device_name = Some(value);
            self.name_rank = rank;
        }
    }

    pub(super) fn update_device_type(&mut self, device_type: u32) {
        if device_type != 0 {
            self.device_type = Some(device_type);
        }
    }

    pub(super) fn source_type(&self, peer: &VerifiedXiaomiPeer) -> &'static str {
        xiaomi_source_device_type(self.device_type.unwrap_or(peer.subject.device_type))
    }

    pub(super) fn source_name(&self, peer: &VerifiedXiaomiPeer) -> String {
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

    pub(super) fn canonical_short_id(&self, peer: &VerifiedXiaomiPeer) -> String {
        if let Some(id) = self.device_id.as_deref() {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                return trimmed.to_ascii_uppercase();
            }
        }
        if let Ok(bytes) = URL_SAFE_NO_PAD.decode(peer.subject.did.trim()) {
            if bytes.len() >= 4 {
                return format!(
                    "{:02X}{:02X}{:02X}{:02X}",
                    bytes[0], bytes[1], bytes[2], bytes[3]
                );
            }
        }
        peer.subject.did.clone()
    }
}

pub(super) fn sanitize_device_name(value: &str) -> Option<String> {
    let candidate: String = value
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(128)
        .collect();
    let candidate = candidate.trim();
    (!candidate.is_empty()).then(|| candidate.to_owned())
}

pub(super) fn xiaomi_source_device_type(device_type: u32) -> &'static str {
    match device_type {
        1 => "phone",
        2 | 3 => "pad",
        4 => "pc",
        _ => "xiaomi",
    }
}

pub(super) fn physical_peer_did_candidates(device: &DeviceInfo) -> anyhow::Result<Vec<String>> {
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

pub(super) fn build_local_trusted_device_info(
    config: &AppConfig,
    profile: &LinuxDeviceProfile,
    identity: &DeviceIdentity,
    local_adv_key: &[u8; 32],
) -> anyhow::Result<TrustedDeviceInfoFrame> {
    if identity.uid.is_empty() {
        bail!("Xiaomi account UID is unavailable for trusted-device sync");
    }
    let account_id = hex::encode(Sha256::digest(identity.uid.as_bytes()));
    let current_device_name = config.current_device_name();
    let device_name = if current_device_name.trim().is_empty() {
        crate::paths::default_device_name().to_owned()
    } else {
        current_device_name.chars().take(128).collect()
    };
    let same_account_credential = build_same_account_certificate_credential(identity)?;
    // 基数从 30000 提到 41000：让手机按“更新的设备信息”刷新缓存里的
    // medium_types（旧值里有 32，会一直触发 Wi-Fi Direct 询问）。
    let state_ver = 51000
        + ((std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            % 2700) as u32);
    let (wifi_mac, _) = crate::platform::wifi_p2p::local_wifi_mac_and_freq();
    let bt_mac = crate::platform::wifi_p2p::local_bluetooth_mac();
    let mut online_codes = std::collections::HashMap::new();
    for medium in crate::platform::wifi_p2p::advertised_online_media() {
        online_codes.insert(medium, state_ver);
    }
    Ok(TrustedDeviceInfoFrame {
        device_name,
        device_type: config.current_trusted_device_type(),
        device_id: profile.device_id_short_hex(),
        device_id_short: profile.device_id_short_hex(),
        br_mac: bt_mac.clone(),
        wifi_mac,
        softbus_features: 0xbfef,
        account_id,
        business_services: crate::continuity::wire::sync_frame::linux_pc_business_services_for(
            config.current_notification_relay_enabled(),
            config.current_mirror_relay_enabled(),
        ),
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
        market_name: crate::paths::default_device_name().to_owned(),
        medium_types: crate::platform::wifi_p2p::advertised_medium_types(
            WIFI_LAN_MEDIUM_GROUP | 32 | 2,
        ),
        model_name: crate::paths::default_device_name().to_owned(),
        wifi_switch: 1,
        wifi_connect_status: 1,
        ble_switch: 1,
        lyra_switch: 1,
        os_version: std::env::consts::OS.to_owned(),
        bond_ble_mac: bt_mac,
        origin_account_id: identity.uid.clone(),
        // The phone's channel layer resolves the peer address from these
        // fields; without them its channel request fails with 15011
        // ("logical conn no device link addr").
        kcp_port: u32::from(crate::continuity::discovery::mdns::FIXED_INBOUND_KCP_PORT),
        uid: identity.uid.parse::<u32>().unwrap_or(0),
        ip: crate::continuity::discovery::lan_ip::preferred_lan_ipv4().unwrap_or_default(),
        ssid: crate::continuity::discovery::lan_ip::preferred_lan_ssid().unwrap_or_default(),
        ..Default::default()
    })
}


pub(super) fn local_device_info_with_uid(
    app_config: &AppConfig,
    profile: &LinuxDeviceProfile,
    device_type: u32,
    account_uid: &str,
    peer_on_lan: Option<bool>,
) -> DeviceInfo {
    let device_type = if device_type == 0 {
        crate::continuity::identity::cert_enrol::XIAOMI_DEVICE_TYPE_PC
    } else {
        device_type
    };
    let uid_hash_hex = if !account_uid.is_empty() {
        hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(account_uid))
    } else {
        String::new()
    };
    DeviceInfo {
        field1_unknown: 0,
        // Physical routing must use the same eight-character ID advertised by
        // Lyra mDNS. Returning the profile's raw UUID here makes HyperOS replace
        // the discovered peer ID after physical sync, so later MessageCenter
        // sends cannot reuse this live connection.
        device_id: profile.device_id_short_hex(),
        has_temp_device_id: !uid_hash_hex.is_empty(),
        temp_device_id: uid_hash_hex,
        device_type,
        device_name: app_config.current_device_name(),
        field7_unknown: 0,
        field8_unknown: String::new(),
        group_id: 0,
        wifi_capabilities: Some(WifiCapabilites {
            value: crate::platform::wifi_p2p::wifi_capabilities(peer_on_lan),
        }),
        field11_unknown: None,
        field12_unknown: None,
        field13_unknown: 0,
        field14_unknown: 0,
        field15_unknown: String::new(),
        field16_unknown: String::new(),
    }
}

pub(super) fn local_network_infos(peer_on_lan: Option<bool>) -> Vec<NetworkInfo> {
    let mut infos = vec![NetworkInfo {
        medium_type: WIFI_LAN1_MEDIUM_TYPE,
        state: 0,
        connected: true,
        is_owner: Some(OptionalBool { value: false }),
    }];
    // 无法加入 Wi-Fi Direct 组的平台不声明 P2P 介质（见 `wifi_p2p` 的局域网优先策略）。
    if crate::platform::wifi_p2p::p2p_advertise_medium_for(peer_on_lan) {
        infos.push(NetworkInfo {
            medium_type: crate::platform::wifi_p2p::P2P_MEDIUM_TYPE,
            state: 0,
            connected: true,
            is_owner: Some(OptionalBool { value: false }),
        });
    }
    infos
}

#[cfg(test)]
mod tests {
    use super::local_network_infos;

    #[test]
    fn p2p_medium_is_only_advertised_when_supported() {
        let infos = local_network_infos(None);
        let declares_p2p = infos
            .iter()
            .any(|info| info.medium_type == crate::platform::wifi_p2p::P2P_MEDIUM_TYPE);
        assert_eq!(
            declares_p2p,
            crate::platform::wifi_p2p::p2p_advertise_medium_for(None)
        );
        assert!(infos.iter().any(|info| info.medium_type == 0x100));
    }
}
