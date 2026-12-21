//! 专用 BLE 剪贴板拉取仍可能携带 MessageCenter Networking 帧；仅经认证的帧可刷新可信广播密钥。

use super::{BleAuthentication, BleTopicServices, DeviceIdentity, DirectionalD2dKeys, decode_phys_reuse_payload_v2,
    parse_adv_key_exchange, parse_device_info_exchange, AdvKeyExchange, DeviceInfoExchange};
use crate::continuity::identity::{bootstrap::BootstrapPaths, x509::VerifiedXiaomiPeer};
use interconnect_core::sdk::protocol::session::identity::IdentityStores;
use std::path::Path;

pub(super) fn record_completed_auth(
    data_dir: &Path,
    identity: Option<&DeviceIdentity>,
    auth: &BleAuthentication,
    topics: &BleTopicServices,
) {
    let Some(identity) = identity else { return; };
    let Some((peer, session_key, local_key_index, peer_key_index)) = auth.completed_auth() else {
        return;
    };
    if let Err(error) = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(data_dir),
        identity,
        topics.stop.clone(),
    )
    .and_then(|mut stores| {
        stores.record_device_auth(identity, &peer, local_key_index, peer_key_index, session_key)
    }) {
        tracing::warn!(%error, "持久化 BLE 冷设备同账号认证与 D2D 密钥失败");
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_adv_key(data_dir: &Path, identity: Option<&DeviceIdentity>, auth: &BleAuthentication,
    initial: Option<&DirectionalD2dKeys>, topics: &BleTopicServices, payload: &[u8], clear: &[u8], body: &[u8]) {
    let Some(identity) = identity else { return; };
    let Some(keys) = auth.active_keys.as_ref() else { return; };
    let Ok((2, true, encrypted)) = decode_phys_reuse_payload_v2(payload) else { return; };
    if !keys.open_inbound(encrypted).is_ok_and(|decoded| decoded == clear) { return; }
    let key = match parse_device_info_exchange(body) {
        Ok(DeviceInfoExchange::Request { device } | DeviceInfoExchange::Reply { result: 0, device: Some(device) }) => {
            device.adv_key.as_slice().try_into().ok()
        }
        _ => match parse_adv_key_exchange(body) {
            Ok(AdvKeyExchange::Reply { advertised_key }) => Some(advertised_key),
            _ => None,
        },
    };
    let Some(key) = key else { return; };
    let result = (|| -> anyhow::Result<()> {
        let mut stores = IdentityStores::load_for_generation(BootstrapPaths::for_data_dir(data_dir), identity,
            topics.stop.clone())?;
        let verified = auth.completed_peer().zip(auth.completed_key()).and_then(|(peer, key)| {
            let candidate = DirectionalD2dKeys::from_shared_session_key(key);
            (candidate.inbound == keys.inbound && candidate.outbound == keys.outbound).then(|| peer.clone())
        }).or_else(|| {
            let expected = topics.cached_peer.as_ref()?;
            let initial = initial.filter(|initial| initial.inbound == keys.inbound && initial.outbound == keys.outbound)?;
            // 重新检查当前代次落盘的可信证书和 D2D 记录，不能用旧握手快照或设备自报 DID 更新密钥。
            let record = stores.d2d_keys.inbound_authentication_candidates(0, &stores.trusted_peers).into_iter().find(|record| {
                record.peer_did() == expected.cert_did && record.keys().inbound == initial.inbound && record.keys().outbound == initial.outbound
            })?;
            let credential = stores.trusted_peers.get(record.peer_did())?;
            Some(VerifiedXiaomiPeer { subject: credential.subject().ok()?, public_key: credential.public_key_bytes().ok()? })
        }).ok_or_else(|| anyhow::anyhow!("未确认 BLE Networking 真实对端"))?;
        stores.record_authenticated_adv_key(identity, &verified, key)
    })();
    if let Err(error) = result { tracing::debug!(%error, "专用 BLE 线路的广播密钥未通过可信存储校验"); }
}
