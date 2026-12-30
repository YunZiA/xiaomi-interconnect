//! WLAN 物理同步请求及发现端点排序；不读取业务配置或应用目录。

use super::constants::{WIFI_LAN1_MEDIUM_TYPE, WIFI_LAN_MEDIUM_GROUP};
use super::{identity::{local_device_info_with_uid, local_network_infos}, protocol::{linux_monotonic_ms, unix_timestamp_ms, random_nonzero_u32}};
use crate::discovery::mdns as discovery;
use crate::{
    identity::{cert_enrol::DeviceIdentity, profile::LinuxDeviceProfile},
    wire::{
        netbus_frame::{build_miconnect_physical_sync_request, build_miconnect_physical_sync_response,
            build_miconnect_physical_keep_alive_request, build_miconnect_physical_keep_alive_response,
            build_miconnect_physical_disconnect_response, decode_miconnect_frame, phys_conn_frame,
            PhysConnSyncDeviceInfoRequestFrame, PhysConnSyncDeviceInfoResponseFrame, DeviceInfo,
            OptionalBool, PhysConnExtOptions, PhysConnKeepAliveRequestFrame,
            PhysConnDisconnectionRequestFrame, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL},
        trans_packet::encode_trans_packet,
    }
};
use anyhow::Context;
use std::{collections::HashSet, net::{IpAddr, SocketAddr}};

pub fn make_physical_request(
    device_name: &str,
    physical_device_id: &str,
    device_type: u32,
    account_uid: &str,
    private_data: &[u8],
    peer_on_lan: Option<bool>,
    p2p: &crate::transport::p2p::P2pPolicy,
) -> anyhow::Result<PhysConnSyncDeviceInfoRequestFrame> {
    let uid_hash_hex = if !account_uid.is_empty() {
        hex::encode_upper(crate::identity::profile::account_hash_for_uid(
            account_uid,
        ))
    } else {
        String::new()
    };
    Ok(PhysConnSyncDeviceInfoRequestFrame {
        timestamp_ms: unix_timestamp_ms()?,
        device_info: Some(DeviceInfo {
            field1_unknown: 0,
            // 物理路由使用八位 Lyra 发现短 ID，原始 UUID 仅用于证书和受信设备身份。
            device_id: physical_device_id.to_owned(),
            has_temp_device_id: !uid_hash_hex.is_empty(),
            temp_device_id: uid_hash_hex,
            device_type,
            device_name: device_name.to_owned(),
            field7_unknown: 0,
            field8_unknown: String::new(),
            group_id: 0,
            wifi_capabilities: super::identity::wlan_capabilities(device_type, peer_on_lan, p2p),
            field11_unknown: None,
            field12_unknown: None,
            field13_unknown: 0,
            field14_unknown: 0,
            field15_unknown: String::new(),
            field16_unknown: String::new(),
        }),
        local_medium_type: WIFI_LAN1_MEDIUM_TYPE,
        conn_private_data: private_data.to_vec(),
        request_medium_group: WIFI_LAN_MEDIUM_GROUP,
        network_infos: local_network_infos(peer_on_lan, p2p),
        ext_options: Some(PhysConnExtOptions {
            exclusive_conn: Some(OptionalBool { value: false }),
        }),
    })
}

/// 完整主动 WLAN 物理同步帧。首次证书引导与加密快速引导共用同一物理协议。
pub fn encode_wlan_sync_request(
    device_name: &str, physical_device_id: &str, identity: &DeviceIdentity, private_data: &[u8],
    peer_on_lan: Option<bool>, p2p: &crate::transport::p2p::P2pPolicy,
) -> anyhow::Result<Vec<u8>> {
    let request = make_physical_request(device_name, physical_device_id, identity.device_type, &identity.uid, private_data, peer_on_lan, p2p)?;
    let outer = build_miconnect_physical_sync_request(random_nonzero_u32(), request)?;
    encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &outer)
}

/// 解析物理协议中的初始同步请求。其他物理消息由所属会话阶段决定如何处理。
pub fn decode_wlan_sync_request(payload: &[u8]) -> anyhow::Result<Option<PhysConnSyncDeviceInfoRequestFrame>> {
    let physical = decode_miconnect_frame(payload)?.frame_v0.and_then(|v0| v0.phys_conn_frame)
        .context("物理同步缺少物理层正文")?;
    Ok(match physical.frame {
        Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(request)) => Some(request),
        _ => None,
    })
}

/// HyperOS 首联和快速连接都在物理请求中携带逻辑引导，接受端物理私有字段保持为空，
/// 其逻辑响应随后单独发送。介质能力仍取决于实际 P2P 驱动策略。
pub fn encode_wlan_sync_response(
    device_name: &str, profile: &LinuxDeviceProfile, identity: &DeviceIdentity,
    peer_on_lan: Option<bool>, p2p: &crate::transport::p2p::P2pPolicy,
) -> anyhow::Result<Vec<u8>> {
    let response = PhysConnSyncDeviceInfoResponseFrame {
        timestamp_ms: unix_timestamp_ms()?,
        device_info: Some(local_device_info_with_uid(device_name, profile, identity.device_type, &identity.uid, peer_on_lan, p2p)),
        local_medium_type: WIFI_LAN1_MEDIUM_TYPE,
        conn_private_data: Vec::new(),
        result_code: 0,
        network_infos: local_network_infos(peer_on_lan, p2p),
        field7_unknown: Vec::new(),
    };
    let outer = build_miconnect_physical_sync_response(random_nonzero_u32(), response)?;
    encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &outer)
}

fn heartbeat_timestamp() -> u64 {
    linux_monotonic_ms().unwrap_or_else(|| unix_timestamp_ms().unwrap_or(1))
}

pub fn encode_keepalive_request() -> anyhow::Result<Vec<u8>> {
    let outer = build_miconnect_physical_keep_alive_request(PhysConnKeepAliveRequestFrame {
        timestamp_ms: heartbeat_timestamp(),
        heartbeat_flags: 0,
        reference_timestamp_ms: 0,
        field4_unknown: 0,
    })?;
    encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &outer)
}

pub fn encode_keepalive_response(request: &PhysConnKeepAliveRequestFrame) -> anyhow::Result<Vec<u8>> {
    let outer = build_miconnect_physical_keep_alive_response(request, heartbeat_timestamp())?;
    encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &outer)
}

pub fn encode_disconnect_response(request: &PhysConnDisconnectionRequestFrame) -> anyhow::Result<Vec<u8>> {
    let outer = build_miconnect_physical_disconnect_response(request)?;
    encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &outer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_receiver_omits_wifi_field_in_both_directions_without_changing_pc() {
        use crate::{driver_api::wifi_p2p::NoWifiP2pDriver, transport::p2p::{P2pPreference, P2pPolicy}};
        let policy = P2pPolicy::new(std::sync::Arc::new(NoWifiP2pDriver), P2pPreference::Never);
        let profile = LinuxDeviceProfile::create(&["fixture"; 4].map(String::from).into()).unwrap();
        for kind in [4, 14, 21] {
            let req = make_physical_request("示例", &profile.device_id_short_hex(), kind, "", b"", None, &policy).unwrap();
            let reply = local_device_info_with_uid("示例", &profile, kind, "", None, &policy);
            assert_eq!(req.request_medium_group, 128);
            assert_eq!(req.network_infos.len(), 1);
            assert_eq!(req.network_infos[0].medium_type, 256);
            for info in [req.device_info.unwrap(), reply] {
                assert_eq!(info.device_type, kind);
                assert_eq!(info.wifi_capabilities.is_none(), kind == 21);
            }
        }
    }

    /// 平台支持 P2P 时，物理同步帧即使在同一局域网也保留 P2P 能力位与 medium 32；无驱动时则不宣告。
    #[test]
    fn physical_info_advertises_p2p_medium_and_capabilities_only_when_driver_supports_it() {
        use crate::driver_api::wifi_p2p::{
            P2pAssociation, P2pCapabilities, P2pJoinConfig, WifiInterfaceInfo, WifiP2pDriver,
        };
        use crate::transport::p2p::{P2pPolicy, P2pPreference, P2P_MEDIUM_TYPE};
        use std::sync::Arc;

        struct ReadyP2pDriver;
        impl WifiP2pDriver for ReadyP2pDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: true,
                    host_autonomous_go: false,
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                None
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: crate::driver_api::StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
        }

        let no_p2p = P2pPolicy::default();
        let req_without = make_physical_request("示例设备", "DEV12345", 14, "", b"", Some(true), &no_p2p)
            .expect("request without p2p");
        assert_eq!(req_without.device_info.as_ref().unwrap().device_type, 14);
        assert!(
            !req_without.network_infos.iter().any(|e| e.medium_type == P2P_MEDIUM_TYPE),
            "无 P2P 驱动时不得宣告 medium 32"
        );
        assert!(req_without.network_infos.iter().any(|e| e.medium_type == WIFI_LAN1_MEDIUM_TYPE));

        let with_p2p = P2pPolicy::new(Arc::new(ReadyP2pDriver), P2pPreference::Auto);
        let req_with = make_physical_request("示例设备", "DEV12345", 4, "", b"", Some(true), &with_p2p)
            .expect("request with p2p");
        assert!(
            req_with.network_infos.iter().any(|e| e.medium_type == P2P_MEDIUM_TYPE),
            "支持 P2P 时即使同网也应保留 medium 32"
        );
        let caps = req_with
            .device_info
            .and_then(|info| info.wifi_capabilities)
            .expect("wifi capabilities")
            .value;
        assert_eq!(caps, with_p2p.wifi_capabilities(Some(true)));
        assert_ne!(caps, no_p2p.wifi_capabilities(Some(true)));
    }
}

pub fn unique_kcp_endpoints(
    devices: &[discovery::DiscoveredXiaomiDevice],
    target_ip: Option<IpAddr>,
) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    // 同设备的实时 mDNS AppData 优先于可能保留旧端口的 BLE 缓存；
    // mDNS 缺少可用地址时仍保留缓存回退。
    let live_peers: HashSet<_> = devices
        .iter()
        .filter(|device| device.protocol == discovery::DiscoveryProtocol::XiaomiLyraMdns)
        .filter(|device| {
            device.kcp_socket_addresses().iter().any(|endpoint| {
                endpoint.is_ipv4()
                    && endpoint.port() != 0
                    && target_ip.map_or(true, |target| endpoint.ip() == target)
            })
        })
        .map(|device| device.device_id.to_ascii_lowercase())
        .collect();
    for endpoint in devices
        .iter()
        .filter(|device| {
            device.protocol != discovery::DiscoveryProtocol::XiaomiBle
                || !live_peers.contains(&device.device_id.to_ascii_lowercase())
        })
        .flat_map(discovery::DiscoveredXiaomiDevice::kcp_socket_addresses)
    {
        // HyperOS 4 也会在 IPv6 上广播相同的 KCP 端口，但其原生传输层将该路由归类为
        // `wifi_lan`（0x80）而非广播声明的 `wifi_lan1`（0x100），导致手机端以 16037
        // 拒绝物理同步。Lyra 可用的剪贴板路由为 IPv4 `wifi_lan1` 端点，故跳过注定失败的 IPv6 尝试。
        if endpoint.is_ipv6() || endpoint.port() == 0 {
            continue;
        }
        if target_ip.is_some_and(|target| endpoint.ip() != target) {
            continue;
        }
        if seen.insert(endpoint) {
            endpoints.push(endpoint);
        }
    }
    endpoints.sort_by_key(|endpoint| endpoint.is_ipv6());
    endpoints
}
