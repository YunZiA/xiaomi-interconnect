//! 每条 BLE 物理连接独占一张交接表。等待 GO 参数期间只保存请求，避免提前占用端口。

use super::{inbound::Upgrade, P2pClient};
use crate::transport::p2p::{P2pPolicy, P2P_MEDIUM_TYPE};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    domain::peer::PeerIdentity,
    session::shared_routes::encode_quick_reciprocal_sync_info,
    wire::{
        logical_channel::{decode_protocol_logical_frame, encode_logical_transport_packet},
        netbus_frame::{
            decode_logi_conn_inner_frame, logi_conn_inner_frame::Frame, response_inner_frame,
            LogiConnFrame, LogiConnInnerFrame, LogiConnRequestFrame, LogiConnResponseFrame,
            LogiConnSyncInfoFrame, MAX_LOGI_CONN_FRAMES, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        },
        trans_packet::encode_trans_packet,
    },
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// 仅借用当前 BLE 认证代次的本机资料。凭据是已编码的 TrustedGroupInfoFrame。
pub struct P2pLocal<'a> {
    pub short_id: &'a str,
    pub device_type: u32,
    pub name: &'a str,
    pub ip: &'a str,
    pub account_uid: &'a str,
    pub credential: &'a [u8],
    pub key_index: u32,
}

struct Pending {
    since: Instant,
    peer_id: u8,
    keys: DirectionalD2dKeys,
    request: LogiConnRequestFrame,
    role_pair_types: Vec<i32>,
}

/// 只在同一条 GATT 链路上复用。请求在交接、断开、换密钥或会话结束时失效。
pub struct P2pHandoff {
    client: P2pClient,
    local_id: u8,
    pending: HashMap<u32, Pending>,
}

/// 先按顺序写回 BLE 应答，成功后才能消费本次升级。写入失败时直接丢弃。
struct P2pNegotiation {
    replies: Vec<Vec<u8>>,
    upgrade: Option<Upgrade>,
}

impl P2pNegotiation {
    /// 仅 ServerAvailable 会启动工作线程。准入拒绝或线程创建失败直接释放本次请求。
    fn start(self) -> anyhow::Result<()> {
        if let Some(upgrade) = self.upgrade {
            upgrade.spawn()?;
        }
        Ok(())
    }
}

impl P2pClient {
    /// local_id 是本机为对端主动开通的子路由预留的非零逻辑地址。
    pub fn handoff(&self, local_id: u8) -> P2pHandoff {
        P2pHandoff {
            client: self.clone(),
            local_id,
            pending: HashMap::new(),
        }
    }
}

pub(super) fn embedded_request(
    sync: &LogiConnSyncInfoFrame,
    keys: &DirectionalD2dKeys,
) -> Option<LogiConnInnerFrame> {
    let clear = keys.open_inbound(&sync.field8_unknown).ok()?;
    let inner = decode_logi_conn_inner_frame(&clear).ok()?;
    match &inner.frame {
        Some(Frame::Request(request))
            if sync.service_name.is_empty() || request.service_name == sync.service_name =>
        {
            Some(inner)
        }
        _ => None,
    }
}

pub(super) fn accepted_response() -> LogiConnInnerFrame {
    response_inner_frame(LogiConnResponseFrame {
        field3_enabled: true,
        ..Default::default()
    })
}

impl P2pHandoff {
    /// peer 只接受与当前密钥匹配的已验证身份。缺失身份时不赋予同账号权限。
    pub async fn handle_gatt(
        &mut self,
        client: &crate::ble_proto::GattClient,
        frame: &LogiConnFrame,
        keys: &DirectionalD2dKeys,
        peer: Option<&PeerIdentity>,
        local: P2pLocal<'_>,
    ) -> anyhow::Result<()> {
        let negotiation = self.negotiate(frame, keys, peer, local)?;
        for packet in &negotiation.replies {
            self.client.stop.check()?;
            if let Err(error) = client.write_payload(packet).await {
                self.pending.remove(&frame.logi_conn_id);
                return Err(error);
            }
        }
        negotiation.start()
    }

    fn negotiate(
        &mut self,
        frame: &LogiConnFrame,
        keys: &DirectionalD2dKeys,
        peer: Option<&PeerIdentity>,
        local: P2pLocal<'_>,
    ) -> anyhow::Result<P2pNegotiation> {
        self.client.stop.check()?;
        let id = frame.logi_conn_id;
        if local.device_type == 0 {
            self.pending.remove(&id);
            anyhow::bail!("蓝牙升级缺少本机认证设备类型");
        }
        anyhow::ensure!(
            id != 0
                && self.local_id != 0
                && (frame.remote_id == 0 || frame.remote_id == u32::from(self.local_id)),
            "P2P 子路由地址不匹配"
        );
        let assigned = u8::try_from(frame.local_id)?;
        let peer_id = assigned.max(1);
        // 换密钥后即使本帧来自旧会话、解码失败，也必须先撤销旧请求。
        self.pending.retain(|_, entry| {
            entry.since.elapsed() < Duration::from_secs(120)
                && entry.keys.inbound == keys.inbound
                && entry.keys.outbound == keys.outbound
        });
        let inner = decode_protocol_logical_frame(frame, Some(keys))?;
        let mut result = P2pNegotiation {
            replies: Vec::new(),
            upgrade: None,
        };
        let request = match &inner.frame {
            Some(Frame::Disconnect(_)) => {
                self.pending.remove(&id);
                return Ok(result);
            }
            Some(Frame::SyncInfo(sync)) => {
                self.pending.remove(&id);
                let request = embedded_request(sync, keys);
                anyhow::ensure!(
                    sync.field8_unknown.is_empty() || request.is_some(),
                    "P2P 快连请求无效"
                );
                anyhow::ensure!(
                    sync.service_name.is_empty()
                        || self.client.services.accepts(&sync.service_name),
                    "未注册的 P2P 服务"
                );
                let reciprocal = encode_quick_reciprocal_sync_info(
                    self.local_id,
                    peer_id,
                    id,
                    local.account_uid,
                    &sync.service_name,
                    local.key_index.max(1),
                    local.credential,
                    keys,
                    sync.timeout,
                    sync.trust_level,
                )?;
                result.replies.push(encode_trans_packet(
                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                    &reciprocal,
                )?);
                request
            }
            Some(Frame::Request(_)) => Some(inner.clone()),
            _ => None,
        };
        if let Some(LogiConnInnerFrame {
            frame: Some(Frame::Request(request)),
            upgrade,
            ..
        }) = request
        {
            self.pending.remove(&id);
            anyhow::ensure!(
                self.client.services.accepts(&request.service_name),
                "未注册的 P2P 服务"
            );
            anyhow::ensure!(
                self.pending.len() < MAX_LOGI_CONN_FRAMES,
                "待交接 P2P 路由已满"
            );
            let query = upgrade
                .as_ref()
                .and_then(|value| value.server_query.as_ref());
            let mut response = accepted_response();
            response.upgrade = self.client.policy.p2p_query_response_for_named_service(
                &request.service_name,
                false,
                request.request_conn_type == P2P_MEDIUM_TYPE || query.is_some(),
                query,
                local.ip,
                false,
            );
            result.replies.push(encode_logical_transport_packet(
                self.local_id,
                peer_id,
                id,
                &response,
                Some(keys),
            )?);
            // 拒绝过升级或仅接受了普通业务请求时，迟到的 ServerAvailable 不能创建入组任务。
            if response.upgrade.is_none() {
                return Ok(result);
            }
            // 首个请求可尚未分配对端地址，临时回复地址 1 不参与后续匹配。
            self.pending.insert(
                id,
                Pending {
                    since: Instant::now(),
                    peer_id: assigned,
                    keys: keys.clone(),
                    request,
                    role_pair_types: P2pPolicy::client_role_pair_types_in_reply(
                        response.upgrade.as_ref().expect("已确认客户端角色应答"),
                    ),
                },
            );
        }
        if let Some(available) = inner.upgrade.and_then(|upgrade| upgrade.server_available) {
            let pending = self
                .pending
                .remove(&id)
                .ok_or_else(|| anyhow::anyhow!("P2P 请求已失效"))?;
            anyhow::ensure!(
                pending.peer_id == 0 || pending.peer_id == assigned,
                "P2P 对端逻辑地址已改变"
            );
            let (config, role_pair_type) = P2pPolicy::extract_server_offer(&available)?;
            anyhow::ensure!(
                pending.role_pair_types.contains(&role_pair_type),
                "ServerAvailable 选择了未协商的 Wi-Fi 直连角色 {role_pair_type}"
            );
            anyhow::ensure!(
                self.client.services.accepts(&pending.request.service_name)
                    && self
                        .client
                        .policy
                        .service_upgrade_allowed(&pending.request.service_name, false)
                    && self
                        .client
                        .policy
                        .allow_client_join_for_service_with_role(
                            &pending.request.service_name,
                            false,
                            role_pair_type,
                        ),
                "P2P 服务已停用或当前策略禁止客户端入组"
            );
            result.upgrade = Some(Upgrade {
                client: self.client.clone(),
                config,
                p2p_required_on_lan: false,
                wire_service: pending.request.service_name.clone(),
                local_id: self.local_id,
                peer_id,
                id,
                short_id: local.short_id.into(),
                name: local.name.into(),
                local_device_type: local.device_type,
                uid: local.account_uid.into(),
                credential: local.credential.to_vec(),
                keys: pending.keys,
                peer: peer.cloned(),
                request: pending.request,
                role_pair_type,
            });
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{client, frame, keys, policy, request};
    use super::*;
    use crate::wire::netbus_frame::{
        disconnect_inner_frame, request_inner_frame, upgrade_inner_frame,
        ConnectMediumServerConfig, KcpConfig, LogiConnServerAvailableFrame, LogiConnUpgradeFrame,
        WifiP2pConfig,
    };

    fn local() -> P2pLocal<'static> {
        P2pLocal {
            short_id: "AABBCCDD",
            device_type: 14,
            name: "fixture",
            ip: "192.0.2.2",
            account_uid: "fixture",
            credential: b"fixture",
            key_index: 2,
        }
    }

    fn offer() -> LogiConnFrame {
        frame(
            8,
            3,
            77,
            upgrade_inner_frame(LogiConnUpgradeFrame {
                frame_type: 2,
                server_available: Some(LogiConnServerAvailableFrame {
                    server_config: Some(ConnectMediumServerConfig {
                        medium_type: P2P_MEDIUM_TYPE,
                        wifi_p2p_config: Some(WifiP2pConfig {
                            kcp_server: Some(KcpConfig {
                                ip_addr: "192.0.2.1".into(),
                                port: 12345,
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
    }

    fn begin(handoff: &mut P2pHandoff, remote: u8) {
        handoff.client.policy = std::sync::Arc::new(policy(Default::default()));
        let mut req = request("fixture.primary", br#"{"fixture":true}"#.to_vec());
        req.request_conn_type = P2P_MEDIUM_TYPE;
        let inner = request_inner_frame(req);
        let pending = handoff
            .negotiate(&frame(remote, 0, 77, inner), &keys(), None, local())
            .unwrap();
        assert_eq!(pending.replies.len(), 1);
        assert!(pending.upgrade.is_none());
    }

    #[test]
    fn handoff_is_per_gatt_and_consumed_even_if_the_worker_cannot_start() {
        let mut first = client().handoff(3);
        let mut other = client().handoff(3);
        begin(&mut first, 0);
        assert!(other.negotiate(&offer(), &keys(), None, local()).is_err());
        begin(&mut other, 8);
        let ready = first.negotiate(&offer(), &keys(), None, local()).unwrap();
        let upgrade = ready.upgrade.as_ref().unwrap();
        assert_eq!(upgrade.peer_id, 8);
        assert_eq!(upgrade.local_device_type, 14);
        assert_eq!(upgrade.request.private_data, br#"{"fixture":true}"#);
        first.client.stop.request_stop();
        assert!(ready.start().is_err());
        assert!(first.negotiate(&offer(), &keys(), None, local()).is_err());
        assert!(other
            .negotiate(&offer(), &keys(), None, local())
            .unwrap()
            .upgrade
            .is_some());
    }

    #[test]
    fn missing_local_identity_invalidates_the_pending_offer() {
        let mut handoff = client().handoff(3);
        begin(&mut handoff, 8);
        let missing = P2pLocal { device_type: 0, ..local() };
        assert!(handoff.negotiate(&offer(), &keys(), None, missing).is_err());
        assert!(handoff.negotiate(&offer(), &keys(), None, local()).is_err());
    }

    #[test]
    fn declined_or_unrequested_upgrade_cannot_accept_late_offer() {
        for medium in [128, P2P_MEDIUM_TYPE] {
            let mut handoff = client().handoff(3);
            let mut req = request("fixture.primary", Vec::new());
            req.request_conn_type = medium;
            let inner = request_inner_frame(req);
            handoff.negotiate(&frame(8, 0, 77, inner), &keys(), None, local()).unwrap();
            assert!(handoff.pending.is_empty());
            assert!(handoff.negotiate(&offer(), &keys(), None, local()).is_err());
        }
    }

    #[test]
    fn quick_open_rejects_mismatched_outer_and_inner_service_names() {
        let mut handoff = client().handoff(3);
        let request = request_inner_frame(request("fixture.primary", vec![]));
        let data = crate::wire::netbus_frame::encode_logi_conn_inner_frame(&request).unwrap();
        let sync = crate::session::ble_business::encrypted_sync_info(
            10_000,
            0x30,
            "fixture.secondary".into(),
            2,
            &keys(),
            "fixture",
            b"credential",
            &data,
        )
        .unwrap();
        let mismatched = frame(
            8,
            3,
            77,
            crate::wire::netbus_frame::sync_info_inner_frame(sync),
        );
        assert!(handoff
            .negotiate(&mismatched, &keys(), None, local())
            .is_err());
        assert!(handoff.pending.is_empty());
    }

    #[test]
    fn stale_disconnected_or_rekeyed_request_cannot_be_handed_off() {
        let mut handoff = client().handoff(3);
        begin(&mut handoff, 8);
        handoff.pending.get_mut(&77).unwrap().since -= Duration::from_secs(121);
        assert!(handoff.negotiate(&offer(), &keys(), None, local()).is_err());
        begin(&mut handoff, 8);
        let close = frame(8, 3, 77, disconnect_inner_frame(Default::default()));
        handoff.negotiate(&close, &keys(), None, local()).unwrap();
        assert!(handoff.negotiate(&offer(), &keys(), None, local()).is_err());
        begin(&mut handoff, 8);
        let rotated = DirectionalD2dKeys::from_shared_session_key([9; 32]);
        assert!(handoff
            .negotiate(&offer(), &rotated, None, local())
            .is_err());
        assert!(handoff.pending.is_empty());
        begin(&mut handoff, 9);
        assert!(handoff.negotiate(&offer(), &keys(), None, local()).is_err());
        begin(&mut handoff, 8);
        handoff.client.stop.request_stop();
        assert!(handoff.negotiate(&offer(), &keys(), None, local()).is_err());
    }

    #[test]
    fn go_only_concurrent_mode_never_declares_client_capability_on_phone_initiated_ble_handoff() {
        use crate::driver_api::{
            wifi_p2p::{
                CapabilityState, P2pAssociation, P2pCapabilities, P2pJoinConfig,
                WifiConcurrencyCapabilities, WifiConnectionState, WifiDirectMode,
                WifiInterfaceInfo, WifiP2pDriver,
            },
            StopToken,
        };
        use crate::transport::p2p::{P2pPolicy, P2pPreference};
        use crate::wire::{
            netbus_frame::{decode_miconnect_frame, LogiConnServerQueryFrame},
            trans_packet::decode_trans_packet,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        struct GoOnlyConcurrentDriver {
            wifi_connected: AtomicBool,
        }

        impl WifiP2pDriver for GoOnlyConcurrentDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: true,
                    host_autonomous_go: true,
                }
            }
            fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
                WifiConcurrencyCapabilities {
                    sta_go: CapabilityState::Advertised,
                    sta_gc: CapabilityState::Unsupported,
                    ..Default::default()
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: if self.wifi_connected.load(Ordering::Acquire) {
                        WifiConnectionState::Connected
                    } else {
                        WifiConnectionState::Disconnected
                    },
                    ..Default::default()
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
        }

        struct ConcurrentOnlyHost;
        impl crate::host_api::HostAdapter for ConcurrentOnlyHost {
            fn snapshot(&self) -> crate::host_api::HostSnapshot {
                unreachable!()
            }
            fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor {
                unreachable!()
            }
            fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> {
                Vec::new()
            }
            fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity {
                Default::default()
            }
            fn wifi_direct_mode(&self) -> WifiDirectMode {
                WifiDirectMode::ConcurrentOnly
            }
            fn allow_p2p_upgrade(&self, service: &str, _: bool) -> bool {
                service == "fixture.primary"
            }
        }

        let driver = Arc::new(GoOnlyConcurrentDriver {
            wifi_connected: AtomicBool::new(true),
        });
        let policy = Arc::new(
            P2pPolicy::new(driver.clone(), P2pPreference::Auto)
                .with_host(Arc::new(ConcurrentOnlyHost)),
        );
        assert!(policy.allow_host_autonomous_go("fixture.primary", false));
        assert!(!policy.allow_client_join_for_service("fixture.primary", false));

        let mut handoff = client().handoff(3);
        handoff.client.policy = Arc::clone(&policy);
        let mut req = request("fixture.primary", br#"{"fixture":true}"#.to_vec());
        req.request_conn_type = P2P_MEDIUM_TYPE;
        let mut inner = request_inner_frame(req);
        inner.upgrade = Some(LogiConnUpgradeFrame {
            frame_type: 1,
            server_query: Some(LogiConnServerQueryFrame {
                can_be_server: true,
                can_be_client: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        });

        // 场景 1：仅允许本地 GO 建组时，手机主动发起 BLE 升级不得回发 can_be_client = true。
        let negotiated = handoff
            .negotiate(&frame(8, 0, 77, inner.clone()), &keys(), None, local())
            .unwrap();
        assert_eq!(negotiated.replies.len(), 1);
        let trans = decode_trans_packet(&negotiated.replies[0]).unwrap();
        let miconnect = decode_miconnect_frame(trans.payload).unwrap();
        let logi = &miconnect.frame_v0.unwrap().logi_conn_frames[0];
        let decoded_reply = decode_protocol_logical_frame(logi, Some(&keys())).unwrap();
        assert!(
            decoded_reply.upgrade.is_none(),
            "仅允许 GO 建组时绝不能回发携带 can_be_client=true 的 upgrade 帧"
        );
        assert!(handoff.pending.is_empty());
        assert!(handoff.negotiate(&offer(), &keys(), None, local()).is_err());

        // 场景 2：初次查询时 Wi-Fi 空闲允许客户端入组，但在 ServerAvailable 到达前用户连上主 Wi-Fi，
        // 必须拒绝后续 ServerAvailable 交接。
        driver.wifi_connected.store(false, Ordering::Release);
        let idle_negotiated = handoff
            .negotiate(&frame(8, 0, 77, inner), &keys(), None, local())
            .unwrap();
        let idle_trans = decode_trans_packet(&idle_negotiated.replies[0]).unwrap();
        let idle_miconnect = decode_miconnect_frame(idle_trans.payload).unwrap();
        let idle_reply = decode_protocol_logical_frame(
            &idle_miconnect.frame_v0.unwrap().logi_conn_frames[0],
            Some(&keys()),
        )
        .unwrap();
        assert!(idle_reply.upgrade.is_some());
        driver.wifi_connected.store(true, Ordering::Release);
        assert!(handoff.negotiate(&offer(), &keys(), None, local()).is_err());
    }
}
