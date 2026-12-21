//! CrossDeviceMessenger 请求/响应信封与按 category 路由的跨设备消息服务。
//!
//! 对齐 HyperOS（`com.milink.service`）中的 `com.xiaomi.dist.messenger`：
//! - `Packet` protobuf 模型来自 `dist/messenger/proto/CrossDeviceData.java`
//! - 分类路由表对齐 `impl/CrossDeviceMessageManager.java`（按 `CATEG:<service>:<channel>`
//!   键路由 `MESSAGE` / `REQUEST` / `RESPONSE` 报文）
//!
//! 出站报文缓存在内部队列中（全局队列与按对端分桶队列），由传输适配器通过
//! `drain_outbound()` / `drain_outbound_for()` 取出并经由对端通道发送。

use anyhow::{bail, Context, Result};
use prost::Message;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
pub(crate) mod channel_adapter;
use tracing::warn;

use crate::services::{service_mask, InterconnectService};

/// `CrossDeviceProto.toPacket` 使用的线缆协议版本号（`protoVersion = 1`）。
pub const CROSS_DEVICE_PROTO_VERSION: i32 = 1;

/// `createCrossDeviceClient` 要求使用的分类前缀。
pub const CATEGORY_PREFIX: &str = "CATEG:";
/// 分类名称主体最大长度（对应校验正则 `CATEG:[\S]{1,120}`）。
pub const MAX_CATEGORY_BODY_LEN: usize = 120;


/// `CrossDeviceMessageManager` 使用的响应码常量（对应 `com.xiaomi.dist.common.DistCodes`）。
pub const DIST_CODE_UNKNOWN: i32 = 0;
pub const DIST_CODE_SUCC: i32 = 1;
/// 跨设备报文类型（对应 `CrossDeviceData.PacketType`）。
pub mod packet_type {
    pub const MESSAGE: i32 = 0;
    pub const REQUEST: i32 = 1;
    pub const RESPONSE: i32 = 2;
}

/// 跨设备消息通用信封（对齐 `com.xiaomi.dist.messenger.proto.CrossDeviceData.Packet`）。
#[derive(Clone, PartialEq, Message)]
pub struct Packet {
    #[prost(int32, tag = "1")]
    pub proto_version: i32,
    #[prost(string, tag = "2")]
    pub from_device: String,
    #[prost(int64, tag = "3")]
    pub timestamp: i64,
    #[prost(string, tag = "4")]
    pub category: String,
    #[prost(int32, tag = "5")]
    pub seq_id: i32,
    #[prost(int32, tag = "6")]
    pub r#type: i32,
    #[prost(int32, tag = "7")]
    pub response_code: i32,
    #[prost(bytes = "vec", tag = "8")]
    pub content: Vec<u8>,
}

impl Packet {
    /// 公共报文构造器（对应 `CrossDeviceProto.toPacket`）。
    fn build(
        packet_type: i32,
        seq_id: i32,
        category: &str,
        response_code: i32,
        local_device_id: &str,
        content: Vec<u8>,
    ) -> Self {
        Self {
            proto_version: CROSS_DEVICE_PROTO_VERSION,
            from_device: local_device_id.to_string(),
            timestamp: now_millis(),
            category: category.to_string(),
            seq_id,
            r#type: packet_type,
            response_code,
            content,
        }
    }

    /// 构造单向 `MESSAGE` 报文（对应 `toMessagePacket`）。
    pub fn message(category: &str, local_device_id: &str, content: Vec<u8>) -> Self {
        Self::build(
            packet_type::MESSAGE,
            0,
            category,
            0,
            local_device_id,
            content,
        )
    }

    /// 构造携带递增 `seq_id` 的 `REQUEST` 报文（对应 `toRequestPacket`）。
#[cfg(target_os = "linux")]
    pub fn request(
        category: &str,
        seq_id: i32,
        local_device_id: &str,
        content: Vec<u8>,
    ) -> Self {
        Self::build(
            packet_type::REQUEST,
            seq_id,
            category,
            0,
            local_device_id,
            content,
        )
    }

    /// 构造回显请求 `seq_id` 的 `RESPONSE` 报文（对应 `toResponsePacket`）。
    pub fn response(
        seq_id: i32,
        category: &str,
        response_code: i32,
        local_device_id: &str,
        content: Vec<u8>,
    ) -> Self {
        Self::build(
            packet_type::RESPONSE,
            seq_id,
            category,
            response_code,
            local_device_id,
            content,
        )
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    /// 从字节切片解码报文，格式非法时返回 `Err`（上游 `parseFrom` 会记录日志并返回 null）。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes).context("failed to decode CrossDeviceData.Packet")
    }

    /// 在分派前校验信封版本、category 格式与报文类型合法性。
    pub fn validate(&self) -> Result<()> {
        if self.proto_version != CROSS_DEVICE_PROTO_VERSION {
            bail!("unsupported proto_version {}", self.proto_version);
        }
        let body = self
            .category
            .strip_prefix(CATEGORY_PREFIX)
            .ok_or_else(|| anyhow::anyhow!("category must start with {CATEGORY_PREFIX}"))?;
        if body.is_empty()
            || body.len() > MAX_CATEGORY_BODY_LEN
            || body.chars().any(char::is_whitespace)
        {
            bail!("invalid category body {:?}", body);
        }
        if self.r#type < packet_type::MESSAGE || self.r#type > packet_type::RESPONSE {
            bail!("unknown packet type {}", self.r#type);
        }
        Ok(())
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 按报文 category 注册的处理器，对应通过 `createCrossDeviceClient` 注册的客户端。
///
/// `on_message` 处理 `PacketType.MESSAGE`；`on_request` 处理 `PacketType.REQUEST`，
/// 并返回响应载荷与响应码（`DIST_CODE_SUCC = 1`，对应 `DistCodes.isSucc`）。
pub trait CategoryHandler: Send + Sync {
    fn on_message(&self, from_device: &str, content: &[u8]);
    fn on_request(&self, from_device: &str, content: &[u8]) -> (i32, Vec<u8>);
}

/// 入站报文未直接触发回调或作为响应匹配的内部事件记录。
#[derive(Debug)]
pub enum InboundEvent {
    /// 与本端发出的请求关联成功的 `RESPONSE` 报文。
    Response,
    /// 未匹配到已注册 category 处理器的报文。
    Unhandled,
}

/// 实现 `InterconnectService` 的 `CrossDeviceMessenger` 分类路由器。
///
/// Android 端由调用方通过 `CrossDeviceMessageManager(serviceName, ...)` 指定服务名；
/// 第一方 CrossDeviceMessenger 端点默认使用 `miMessenger`（与 `miHandoff` 命名惯例一致），
/// 其他业务可通过 [`MessengerService::with_service_name`] 覆写。
pub struct MessengerService {
    service_name: &'static str,
    local_device_id: String,
    handlers: Mutex<HashMap<String, Arc<dyn CategoryHandler>>>,
    pending_requests: Mutex<HashMap<i32, String>>,
    outbound: Mutex<std::collections::VecDeque<Vec<u8>>>,
    outbound_by_peer: Mutex<HashMap<String, std::collections::VecDeque<Vec<u8>>>>,
    inbound: Mutex<std::collections::VecDeque<InboundEvent>>,
}

impl Default for MessengerService {
    fn default() -> Self {
        Self::new("")
    }
}

impl MessengerService {
    /// 创建路由器，`local_device_id` 将填入出站 `Packet.fromDevice`。
    pub fn new(local_device_id: impl Into<String>) -> Self {
        Self::with_service_name("miMessenger", local_device_id)
    }

    /// 使用显式指定的 lyra 服务名创建路由器（对应 `LyraCrossDeviceSession(serviceName, ...)`）。
    pub fn with_service_name(
        service_name: &'static str,
        local_device_id: impl Into<String>,
    ) -> Self {
        Self {
            service_name,
            local_device_id: local_device_id.into(),
            handlers: Mutex::new(HashMap::new()),
            pending_requests: Mutex::new(HashMap::new()),
            outbound: Default::default(),
            outbound_by_peer: Default::default(),
            inbound: Mutex::new(std::collections::VecDeque::new()),
        }
    }

    /// 将一条单向 `MESSAGE` 帧加入全局出站队列（对应 `sendMessage`）。
    pub fn send_message(&self, category: &str, content: &[u8]) -> Result<()> {
        let packet = Packet::message(category, &self.local_device_id, content.to_vec());
        packet.validate()?;
        self.outbound.lock().unwrap().push_back(packet.encode_to_vec());
        Ok(())
    }

    pub fn send_message_for(&self, peer: &str, category: &str, content: &[u8]) -> Result<()> {
        let packet = Packet::message(category, &self.local_device_id, content.to_vec());
        packet.validate()?;
        self.enqueue_for(peer, packet.encode_to_vec());
        Ok(())
    }

    fn enqueue_for(&self, peer: &str, bytes: Vec<u8>) {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound_by_peer.lock().unwrap().entry(peer).or_default().push_back(bytes);
    }

    pub fn drain_outbound_for(&self, peer: &str) -> Vec<Vec<u8>> {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound_by_peer.lock().unwrap().remove(&peer).map_or_else(Vec::new, |queue| queue.into_iter().collect())
    }

    /// 取出待写入对端通道的已编码全局出站报文。
    pub fn drain_outbound(&self) -> Vec<Vec<u8>> {
        self.outbound.lock().unwrap().drain(..).collect()
    }

    /// SDK 队列背压时保留尚未成功投递的原始顺序。
    pub(crate) fn requeue_outbound_for(&self, peer: &str, packets: Vec<Vec<u8>>) {
        if packets.is_empty() {
            return;
        }
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        let mut queues = self.outbound_by_peer.lock().unwrap();
        let queue = queues.entry(peer).or_default();
        for packet in packets.into_iter().rev() {
            queue.push_front(packet);
        }
    }

    pub(crate) fn requeue_outbound(&self, packets: Vec<Vec<u8>>) {
        let mut queue = self.outbound.lock().unwrap();
        for packet in packets.into_iter().rev() {
            queue.push_front(packet);
        }
    }

    /// 会话分派器调用的同步入站处理入口（无异步上下文，对应 `on_payload_received`）。
    pub fn handle_payload(&self, peer_id: &str, payload: &[u8]) -> anyhow::Result<()> {
        let packet = Packet::decode(payload)
            .map_err(|error| anyhow::anyhow!("invalid messenger packet: {error}"))?;
        if let Err(err) = packet.validate() {
            warn!(?err, %peer_id, "dropping invalid messenger packet");
            return Ok(());
        }
        self.dispatch(peer_id, packet);
        Ok(())
    }

    fn dispatch(&self, peer_id: &str, packet: Packet) {
        match packet.r#type {
            packet_type::MESSAGE => {
                let handler = {
                    self.handlers
                        .lock()
                        .unwrap()
                        .get(&packet.category)
                        .cloned()
                };
                match handler {
                    Some(h) => h.on_message(&packet.from_device, &packet.content),
                    None => {
                        warn!(category = %packet.category, "no client to handle message");
                        self.inbound
                            .lock()
                            .unwrap()
                            .push_back(InboundEvent::Unhandled);
                    }
                }
            }
            packet_type::REQUEST => {
                let handler = {
                    self.handlers
                        .lock()
                        .unwrap()
                        .get(&packet.category)
                        .cloned()
                };
                match handler {
                    Some(h) => {
                        let (raw_code, body) =
                            h.on_request(&packet.from_device, &packet.content);
                        let code = if raw_code == DIST_CODE_UNKNOWN {
                            DIST_CODE_SUCC
                        } else {
                            raw_code
                        };
                        let resp = Packet::response(
                            packet.seq_id,
                            &packet.category,
                            code,
                            &self.local_device_id,
                            body,
                        );
                        self.enqueue_for(peer_id, resp.encode_to_vec());
                    }
                    None => {
                        warn!(category = %packet.category, "no client to handle request");
                        self.inbound
                            .lock()
                            .unwrap()
                            .push_back(InboundEvent::Unhandled);
                    }
                }
            }
            packet_type::RESPONSE => {
                let known = self
                    .pending_requests
                    .lock()
                    .unwrap()
                    .remove(&packet.seq_id)
                    .is_some();
                if known {
                    self.inbound
                        .lock()
                        .unwrap()
                        .push_back(InboundEvent::Response);
                } else {
                    warn!(
                        seq = packet.seq_id,
                        category = %packet.category,
                        "response handler not found for request"
                    );
                    self.inbound
                        .lock()
                        .unwrap()
                        .push_back(InboundEvent::Unhandled);
                }
            }
            _ => {}
        }
    }
}

impl InterconnectService for MessengerService {
    fn service_name(&self) -> &'static str {
        self.service_name
    }

    fn service_mask(&self) -> u32 {
        service_mask::MESSENGER
    }





}

