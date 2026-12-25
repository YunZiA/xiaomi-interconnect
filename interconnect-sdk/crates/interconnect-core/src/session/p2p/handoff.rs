//! 每条 BLE 物理连接独占一张交接表。等待 GO 参数期间只保存请求，避免提前占用端口。

use super::{inbound::Upgrade, P2pClient};
use crate::transport::p2p::P2P_MEDIUM_TYPE;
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
            response.upgrade = self.client.policy.p2p_query_response(
                (request.request_conn_type == P2P_MEDIUM_TYPE || query.is_some())
                    && self.client.policy.service_upgrade_allowed(&request.service_name, false),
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
            anyhow::ensure!(
                self.client.services.accepts(&pending.request.service_name)
                    && self.client.policy.service_upgrade_allowed(&pending.request.service_name, false),
                "P2P 服务已停用"
            );
            let config = available
                .server_config
                .and_then(|config| config.wifi_p2p_config)
                .ok_or_else(|| anyhow::anyhow!("缺少 Wi-Fi Direct 入组配置"))?;
            result.upgrade = Some(Upgrade {
                client: self.client.clone(),
                config,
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
}
