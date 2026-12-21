//! 入站与出站主连接共用的客户端剪贴板/共享通道子路由。
//! 具体方向只负责传输错误映射、认证凭据存储与诊断。

use super::bindings::SessionBindings;
use super::shared_routes::{
    spawn_client_subroute_kcp_worker, spawn_reverse_clipboard_receiver, ClipboardFetchTarget,
};
use crate::continuity::{
    auth::{
        chain::{SameAccountClientHandshake, SameAccountClientPhase},
        d2d_cipher::DirectionalD2dKeys,
    },
    channel_rpc::ChannelRpcClient,
    netbus::routes::{matches_logical_route, ClientRoutePhase, LogicalRouteMatch},
    wire::{
        logical_channel::{
            decode_connected_payload, decode_connected_raw_payload_v2,
            encode_protocol_miconnect_frame,
        },
        netbus_frame::{
            auth_handshake_inner_frame, request_inner_frame, AuthHandshakeFrame, LogiConnFrame,
            LogiConnRequestFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        },
    },
};
use std::{
    net::IpAddr,
    path::PathBuf,
    sync::{atomic::AtomicBool, Arc},
    time::Instant,
};

/// 两个方向的子路由拥有相同的握手阶段、传输完成标记与业务上下文。
pub(super) struct ClipboardSubroute {
    pub(super) local_id: u8,
    pub(super) peer_id: Option<u8>,
    pub(super) logi_conn_id: u32,
    pub(super) phase: ClientRoutePhase,
    pub(super) opened_at: Instant,
    pub(super) last_reject_status: Option<u32>,
    pub(super) last_disconnect_reason: String,
    pub(super) channel: ChannelRpcClient,
    pub(super) fallback_handshake: SameAccountClientHandshake,
    pub(super) fallback_local_key_index: u32,
    pub(super) fallback_peer_key_index: Option<u32>,
    pub(super) route_keys: Option<DirectionalD2dKeys>,
    pub(super) target: ClipboardFetchTarget,
    pub(super) peer_ip: IpAddr,
    pub(super) data_dir: PathBuf,
    pub(super) source_device_id: String,
    pub(super) source_device_name: String,
    pub(super) source_device_type: String,
    pub(super) transfer_done: Arc<AtomicBool>,
    route_alive: Arc<AtomicBool>,
    pub(super) disconnect_sent: bool,
    pub(super) service_name: String,
    pub(super) trust_level: u32,
    pub(super) shared_channel_payload: Option<Vec<u8>>,
    pub(super) plugin_sender: Option<crate::continuity::netbus::session_registry::PluginRouteGuard>,
}

pub(super) enum ChannelOpenError {
    WrongRoute,
    Decode(anyhow::Error),
}

pub(super) enum FallbackAuthError {
    NotStarted,
    ChangedKeyIndex,
}

impl ClipboardSubroute {
    pub(super) fn start_fallback(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        if self.fallback_handshake.phase() != SameAccountClientPhase::NotStarted {
            return Ok(None);
        }
        self.fallback_handshake.start().map(Some)
    }

    pub(super) fn accept_fallback_key_index(
        &mut self,
        key_index: u32,
    ) -> Result<(), FallbackAuthError> {
        if self.fallback_handshake.phase() == SameAccountClientPhase::NotStarted {
            return Err(FallbackAuthError::NotStarted);
        }
        let post_auth = matches!(
            self.fallback_handshake.phase(),
            SameAccountClientPhase::WaitAccountPairServerNotify
                | SameAccountClientPhase::WaitAccountPairServerFinished
        );
        if key_index != 0 {
            if self
                .fallback_peer_key_index
                .is_some_and(|index| index != key_index)
                && !post_auth
            {
                return Err(FallbackAuthError::ChangedKeyIndex);
            }
            self.fallback_peer_key_index = Some(key_index);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        local_id: u8,
        logi_conn_id: u32,
        channel: ChannelRpcClient,
        fallback_handshake: SameAccountClientHandshake,
        fallback_local_key_index: u32,
        target: ClipboardFetchTarget,
        peer_ip: IpAddr,
        data_dir: PathBuf,
        source_device_id: String,
        source_device_name: String,
        source_device_type: String,
        service_name: String,
        trust_level: u32,
        shared_channel_payload: Option<Vec<u8>>,
    ) -> Self {
        Self {
            local_id,
            peer_id: None,
            logi_conn_id,
            phase: ClientRoutePhase::SyncSent,
            opened_at: Instant::now(),
            last_reject_status: None,
            last_disconnect_reason: String::new(),
            channel,
            fallback_handshake,
            fallback_local_key_index,
            fallback_peer_key_index: None,
            route_keys: None,
            target,
            peer_ip,
            data_dir,
            source_device_id,
            source_device_name,
            source_device_type,
            transfer_done: Arc::new(AtomicBool::new(false)),
            route_alive: Arc::new(AtomicBool::new(true)),
            disconnect_sent: false,
            service_name,
            trust_level,
            shared_channel_payload,
            plugin_sender: None,
        }
    }

    pub(super) fn matches_protocol_route(&self, logical: &LogiConnFrame) -> bool {
        matches_logical_route(
            logical,
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            LogicalRouteMatch::Opening,
        )
    }

    pub(super) fn active_keys<'a>(
        &'a self,
        root: &'a DirectionalD2dKeys,
    ) -> &'a DirectionalD2dKeys {
        self.route_keys.as_ref().unwrap_or(root)
    }

    pub(super) fn request(
        channel: &ChannelRpcClient,
        service_name: &str,
        trust_level: u32,
        shared_channel: bool,
    ) -> LogiConnRequestFrame {
        LogiConnRequestFrame {
            further_confirm: true,
            service_name: service_name.to_string(),
            private_data: if shared_channel {
                // 共享通道保留完整服务名，以便 Channel SDK 选择正确的平台类型。
                channel.connection_private_data_for_app(service_name)
            } else {
                channel.connection_private_data()
            },
            trust_level,
            timeout: super::shared_routes::SHARED_LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: 0x80,
            field7_enabled: true,
            options: Vec::new(),
        }
    }

    pub(super) fn encode_channel_request(
        &self,
        peer_id: u8,
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<Vec<u8>> {
        let request = request_inner_frame(Self::request(
            &self.channel,
            &self.service_name,
            self.trust_level,
            self.shared_channel_payload.is_some(),
        ));
        encode_protocol_miconnect_frame(
            self.local_id,
            peer_id,
            self.logi_conn_id,
            &request,
            Some(keys),
        )
    }

    pub(super) fn encode_fallback_auth(
        &self,
        peer_id: u8,
        payload: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        let auth = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.fallback_local_key_index,
            data: payload.to_vec(),
        });
        encode_protocol_miconnect_frame(self.local_id, peer_id, self.logi_conn_id, &auth, None)
    }

    /// 只有等待 Channel SDK 打开且目标逻辑 ID 一致的负载才能交给业务数据面。
    pub(super) fn decode_channel_open(
        &self,
        trans_data_type: u8,
        bytes: &[u8],
        keys: &DirectionalD2dKeys,
    ) -> Result<Vec<u8>, ChannelOpenError> {
        decode_open(
            self.phase,
            self.local_id,
            trans_data_type,
            bytes,
            self.active_keys(keys),
        )
    }

    /// 消费一次 Channel SDK 打开响应，启动共享通道或剪贴板文件/文本接收线程。
    pub(super) fn consume_channel_open(
        &mut self,
        plaintext: Vec<u8>,
        shared_worker_name: &str,
        direction: &'static str,
        receiver_name: &str,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        if let Some(payload) = self.shared_channel_payload.clone() {
            let sender = self.plugin_sender.take();
            let _ = spawn_client_subroute_kcp_worker(
                shared_worker_name,
                direction,
                self.channel.clone(),
                self.peer_ip,
                plaintext,
                payload,
                &self.source_device_id,
                self.service_name.clone(),
                sender,
                Arc::clone(&self.transfer_done),
                Arc::clone(&self.route_alive),
                bindings,
            );
        } else {
            spawn_reverse_clipboard_receiver(
                receiver_name,
                self.channel.clone(),
                self.peer_ip,
                plaintext,
                self.target.clone(),
                self.data_dir.clone(),
                self.source_device_id.clone(),
                self.source_device_name.clone(),
                self.source_device_type.clone(),
                Arc::clone(&self.transfer_done),
                Arc::clone(&self.route_alive),
                bindings,
            )?;
        }
        self.phase = ClientRoutePhase::ChannelOpenConsumed;
        Ok(())
    }
}

impl Drop for ClipboardSubroute {
    fn drop(&mut self) {
        self.route_alive.store(false, std::sync::atomic::Ordering::Release);
    }
}

fn decode_open(
    phase: ClientRoutePhase,
    local_id: u8,
    trans_data_type: u8,
    bytes: &[u8],
    keys: &DirectionalD2dKeys,
) -> Result<Vec<u8>, ChannelOpenError> {
    if phase != ClientRoutePhase::AwaitingChannelOpen {
        return Err(ChannelOpenError::WrongRoute);
    }
    let (destination, plaintext) = match trans_data_type {
        TRANS_DATA_TYPE_LOGICAL_PAYLOAD => decode_connected_payload(bytes, keys),
        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => decode_connected_raw_payload_v2(bytes, keys),
        _ => {
            return Err(ChannelOpenError::Decode(anyhow::anyhow!(
                "不支持的逻辑负载类型"
            )))
        }
    }
    .map_err(ChannelOpenError::Decode)?;
    if destination != local_id {
        return Err(ChannelOpenError::WrongRoute);
    }
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::wire::logical_channel::{
        encode_connected_payload, encode_connected_payload_v2,
    };

    #[test]
    fn channel_open_requires_expected_phase_and_destination() {
        let keys = DirectionalD2dKeys::from_shared_session_key([0x42; 32]);
        let bytes = b"test-channel-open";
        for (ty, packet) in [
            (
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
                encode_connected_payload(7, bytes, &keys).unwrap(),
            ),
            (
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                encode_connected_payload_v2(7, bytes, &keys).unwrap(),
            ),
        ] {
            let accepted =
                decode_open(ClientRoutePhase::AwaitingChannelOpen, 7, ty, &packet, &keys);
            assert!(matches!(accepted, Ok(ref payload) if payload.as_slice() == bytes));
            assert!(matches!(
                decode_open(ClientRoutePhase::AwaitingChannelOpen, 8, ty, &packet, &keys),
                Err(ChannelOpenError::WrongRoute)
            ));
            assert!(matches!(
                decode_open(ClientRoutePhase::ChannelOpenConsumed, 7, ty, &packet, &keys),
                Err(ChannelOpenError::WrongRoute)
            ));
        }
    }

    #[test]
    fn request_preserves_service_name_trust_and_medium() {
        let channel = ChannelRpcClient::new();
        let service = "com.example.test:shared_channel";
        let request = ClipboardSubroute::request(&channel, service, 0x28, true);
        assert_eq!(request.service_name, service);
        assert_eq!(request.trust_level, 0x28);
        assert_eq!(request.request_conn_type, 0x80);
        assert_eq!(
            request.timeout,
            super::super::shared_routes::SHARED_LOGICAL_SYNC_TIMEOUT_MS
        );
        assert!(request.further_confirm);
    }
}
