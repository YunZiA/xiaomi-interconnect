//! 每条 GATT 连接的首次逻辑开通。物理确认和复用超时只能触发一次，显式业务重发独立处理。

use super::{
    encode_logical_packet, optional_encrypted_sync_info, BleAuthentication, BleBusinessFrameReader,
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    ble_proto::GattPeerDisconnected,
    netbus::routes::NetBusSessionEngine,
    wire::netbus_frame::{
        decode_miconnect_frame, encode_logi_conn_inner_frame, logi_conn_inner_frame::Frame,
        phys_conn_frame, sync_info_inner_frame, LogiConnFrame, LogiConnInnerFrame,
        PhysConnFrameType,
    },
};
use prost::Message;
use std::time::Duration;

/// 快连材料不完整时的首包策略。信任级别和服务名始终取自本次请求。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BleOpening {
    /// 等待对端发起认证；无快连材料时直接发送 Request。
    Request,
    /// 优先内联证书握手，缺少身份时允许发送 Request。
    InlineAuth,
    /// 必须有 SyncInfo，允许对端在物理响应中直接携带逻辑帧。
    SyncOnly,
}

/// 一次物理同步和首条逻辑请求所共享的协议状态。分片读取允许业务在等待时抢占或取消。
pub struct BleBusinessLink {
    engine: NetBusSessionEngine,
    pub reader: BleBusinessFrameReader,
    private: Vec<u8>,
    opening: Option<Vec<u8>>,
    mode: BleOpening,
}

/// 同一控制帧可能同时返回物理确认和多个逻辑消息。先写 opening，再顺序消费消息。
pub struct BleControl<'a> {
    pub opening: Option<&'a [u8]>,
    pub frames: Vec<LogiConnFrame>,
}

impl BleBusinessLink {
    /// timeout_ms 是外层 SyncInfo 的超时，允许与内嵌服务请求的超时不同。
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        auth: &mut BleAuthentication,
        local_id: u8,
        connection_id: u32,
        request: &LogiConnInnerFrame,
        timeout_ms: u32,
        peer_key_index: Option<u32>,
        credential: Option<&(String, Vec<u8>)>,
        mode: BleOpening,
    ) -> anyhow::Result<Self> {
        let Some(Frame::Request(service)) = &request.frame else {
            anyhow::bail!("BLE 首包必须包含逻辑请求");
        };
        let bytes = encode_logi_conn_inner_frame(request)?;
        let keys = auth.active_keys.clone();
        let sync = if mode == BleOpening::InlineAuth
            || (mode == BleOpening::SyncOnly && credential.is_some())
        {
            auth.prepare_initial_sync_info(
                timeout_ms,
                service.trust_level,
                service.service_name.clone(),
                &bytes,
                keys.as_ref(),
                peer_key_index,
                credential,
            )?
        } else {
            optional_encrypted_sync_info(
                timeout_ms,
                service.trust_level,
                service.service_name.clone(),
                &bytes,
                keys.as_ref(),
                peer_key_index,
                credential,
            )?
        };
        let private = sync
            .as_ref()
            .map(Message::encode_to_vec)
            .unwrap_or_default();
        let first = sync.map(sync_info_inner_frame);
        let logical = first
            .as_ref()
            .or_else(|| (mode != BleOpening::SyncOnly).then_some(request));
        let opening = logical
            .map(|inner| encode_logical_packet(local_id, 0, connection_id, inner, None))
            .transpose()?;
        Ok(Self {
            engine: NetBusSessionEngine::default(),
            reader: BleBusinessFrameReader::new(),
            private,
            opening,
            mode,
        })
    }

    /// 仅物理同步请求可以取走这份私有数据，逻辑重发继续使用原来的认证首包。
    pub fn take_private_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.private)
    }

    pub fn wait_duration(&self, business_wait: impl FnOnce() -> Duration) -> Duration {
        self.engine.wait_duration(business_wait)
    }

    /// 返回 true 时物理链路按复用处理，业务可发送设备更新后写入 opening。
    pub fn on_timeout(&mut self) -> bool {
        self.engine.on_physical_sync_timeout()
    }

    /// SyncOnly 且缺少认证材料时返回 None，禁止降级为裸请求。
    pub fn opening(&self) -> Option<&[u8]> {
        self.opening.as_deref()
    }

    /// 非控制消息返回 None。物理断开使用独立错误类型，不能触发传输层自动重试。
    pub fn control(&mut self, payload: &[u8]) -> anyhow::Result<Option<BleControl<'_>>> {
        let Some(v0) = decode_miconnect_frame(payload)
            .ok()
            .and_then(|frame| frame.frame_v0)
        else {
            return Ok(None);
        };
        let mut frames = v0.logi_conn_frames;
        let mut opening = None;
        if let Some(physical) = v0.phys_conn_frame {
            if physical.frame_type == PhysConnFrameType::DisconnectRequest as i32 {
                return Err(GattPeerDisconnected.into());
            }
            if let Some(phys_conn_frame::Frame::SyncDeviceInfoResponse(response)) = physical.frame {
                anyhow::ensure!(
                    response.result_code == 0,
                    "对端拒绝 BLE 物理同步，状态码 {}",
                    response.result_code
                );
                let first = self.engine.on_physical_sync_response();
                if self.mode == BleOpening::SyncOnly {
                    if let Some(embedded) = decode_miconnect_frame(&response.conn_private_data)
                        .ok()
                        .and_then(|frame| frame.frame_v0)
                    {
                        frames.extend(embedded.logi_conn_frames);
                    }
                }
                if first && (self.mode != BleOpening::SyncOnly || frames.is_empty()) {
                    opening = self.opening();
                }
            }
        }
        Ok(Some(BleControl { opening, frames }))
    }
}

impl BleAuthentication {
    /// 返回普通逻辑确认包。需要附加升级参数的线路仍自行构建带 Upgrade 的确认。
    pub fn ack_packet(&self, route: (u8, u8, u32)) -> anyhow::Result<Vec<u8>> {
        encode_logical_packet(
            route.0,
            route.1,
            route.2,
            &crate::netbus::routes::accepted_response_ack(),
            self.active_keys.as_ref(),
        )
    }

    /// 先确认逻辑响应。只有已接受且有密钥的 MessageCenter 线路才应传入设备资料。
    pub async fn acknowledge(
        &self,
        client: &crate::ble_proto::GattClient,
        route: (u8, u8, u32),
        device: Option<&crate::wire::sync_frame::TrustedDeviceInfoFrame>,
    ) -> anyhow::Result<()> {
        client.write_payload(&self.ack_packet(route)?).await?;
        if let (Some(info), Some(keys)) = (device, self.active_keys.as_ref()) {
            let body = crate::wire::sync_frame::build_device_info_sync(info.clone())?;
            client
                .write_payload(&super::encode_networking_packet(route.1, &body, keys)?)
                .await?;
        }
        Ok(())
    }

    /// 统一处理直接和内嵌认证包。返回值仅为认证应答，认证后的业务请求由调用方选择。
    pub fn handshake_reply(
        &mut self,
        frame: &Frame,
        route: (u8, u8, u32),
        restart_completed: bool,
    ) -> Option<Vec<u8>> {
        match frame {
            Frame::AuthHandshake(auth) => self.receive_reply_packet(auth, route),
            Frame::SyncInfo(sync) => self.handle_sync_info_packet(sync, restart_completed, route),
            _ => None,
        }
    }

    /// 认证完成后以新密钥封装首次业务请求，写入成功才切换后续载荷的密钥。
    pub async fn open_authenticated(
        &mut self,
        client: &crate::ble_proto::GattClient,
        route: (u8, u8, u32),
        request: &LogiConnInnerFrame,
    ) -> anyhow::Result<()> {
        let key = self
            .pending_open_key()
            .ok_or_else(|| anyhow::anyhow!("没有待开通的 BLE 认证会话"))?;
        let keys = DirectionalD2dKeys::from_shared_session_key(key);
        let packet = encode_logical_packet(route.0, route.1, route.2, request, Some(&keys))?;
        client.write_payload(&packet).await?;
        self.install_opened_keys(keys);
        Ok(())
    }

    pub(crate) fn install_opened_keys(&mut self, keys: DirectionalD2dKeys) {
        self.active_keys = Some(keys);
        self.opened = true;
    }
}
