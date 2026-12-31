//! 按设备维护的通知接收端握手状态机。同一手机的所有已认证路由共享该状态，
//! 包括重试截止时间与最终订阅结果。

use std::time::{Duration, Instant};

use super::*;

const RETRY_DELAY: Duration = Duration::from_secs(3);
const MAX_ATTEMPTS: u8 = 5;
const PERMISSION_ATTEMPTS: u8 = 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientPhase {
    #[default]
    Disconnected,
    ExchangingKey,
    Subscribing,
    Ready,
    PermissionDenied,
    SwitchOff,
    Failed,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionDelivery {
    Queued, Claimed, Submitted, NotSent, OutcomeUnknown, Confirmed,
}

impl From<interconnect_core::sdk::DeliveryState> for SubscriptionDelivery {
    fn from(value: interconnect_core::sdk::DeliveryState) -> Self {
        use interconnect_core::sdk::DeliveryState::*;
        match value {
            Queued => Self::Queued, Claimed => Self::Claimed, Submitted => Self::Submitted,
            NotSent => Self::NotSent, OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

impl ClientPhase {
    pub fn description(self) -> &'static str {
        match self {
            Self::Disconnected => "等待手机连接",
            Self::ExchangingKey => "正在与手机协商通知密钥",
            Self::Subscribing => "正在订阅手机应用通知",
            Self::Ready => "手机通知流转已就绪",
            Self::PermissionDenied => "等待手机授予通知流转权限，授权后将继续协商",
            Self::SwitchOff => "手机通知流转开关已关闭，请在手机上开启",
            Self::Failed => "手机拒绝了通知流转请求",
            Self::TimedOut => "手机未回应通知流转请求，请检查手机权限后重新连接",
        }
    }
}

/// 对外暴露的诊断状态；刻意不包含加密密钥和通知正文，仅保留各应用的订阅错误码。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientStatus {
    pub peer_id: String,
    pub phase: ClientPhase,
    pub attempts: u8,
    pub error_code: Option<i32>,
    pub apps: Vec<SubscriptionResult>,
    #[serde(default)]
    pub channel_ready: bool,
    #[serde(default)]
    pub subscription_delivery: Option<SubscriptionDelivery>,
}

#[derive(Debug, Clone)]
pub(super) struct ClientHandshake {
    status: ClientStatus,
    next_retry: Option<Instant>,
    routes: usize,
    key_resets: u8,
    /// 关闭通知流转开关时标记待在活跃通道上补发一次 `un_sub` 退订包。
    pending_unsubscribe: bool,
    subscription_receipts: Vec<interconnect_core::sdk::DeliveryReceipt>,
}

impl ClientHandshake {
    fn new(peer_id: &str) -> Self {
        Self {
            status: ClientStatus {
                peer_id: peer_id.to_owned(),
                phase: ClientPhase::ExchangingKey,
                attempts: 0,
                error_code: None,
                apps: Vec::new(),
                channel_ready: false,
                subscription_delivery: None,
            },
            next_retry: None,
            routes: 0,
            key_resets: 0,
            pending_unsubscribe: false,
            subscription_receipts: Vec::new(),
        }
    }

    fn new_disconnected(peer_id: &str) -> Self {
        let mut hs = Self::new(peer_id);
        hs.status.phase = ClientPhase::Disconnected;
        hs
    }

    fn fail(&mut self, code: i32) {
        self.status.error_code = Some(code);
        self.status.phase = match code {
            CODE_NO_PERMISSION => ClientPhase::PermissionDenied,
            CODE_SWITCH_OFF => ClientPhase::SwitchOff,
            _ => ClientPhase::Failed,
        };
        // HyperOS 在授权确认弹窗打开期间也会返回 -2；授权是异步的，因此在有限窗口内
        // 持续重试同一请求，使用户授权后无需重启应用即可完成握手。
        self.next_retry = (code == CODE_NO_PERMISSION).then(|| Instant::now() + RETRY_DELAY);
    }

    fn snapshot(&self) -> ClientStatus {
        let mut status = self.status.clone();
        if status.phase != ClientPhase::Ready {
            if let Some(receipt) = self.subscription_receipts.last() {
                status.subscription_delivery = Some(receipt.snapshot().state.into());
            }
        }
        status
    }

    pub(super) fn clear_subscription_receipt(&mut self) {
        for receipt in self.subscription_receipts.drain(..) { receipt.cancel_queued(); }
    }
}

/// 只要对端仍存在任意已认证的入站/出站路由，即保持会话密钥存活；
/// 最后一条路由关闭时丢弃密钥，使下次重连重新协商。
pub struct ClientRouteGuard {
    service: Arc<NotifyTransService>,
    peer_id: String,
    generation: u64,
}

impl ClientRouteGuard {
    pub(crate) fn is_current(&self) -> bool {
        self.generation == self.service.route_generation.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn poll_sync_messages(
        &self,
        local_id: &str,
        sequence: &mut u8,
        now: Instant,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        if !self.is_current() {
            return Ok(Vec::new());
        }
        use crate::continuity::wire::message_center::{
            encode_addressed_dynamic_topic_message, DynamicTopicRecord,
        };
        self.service
            .poll_client(&self.peer_id, now)
            .into_iter()
            .map(|payload| {
                *sequence = sequence.wrapping_add(1) & 0x0f;
                let record = DynamicTopicRecord {
                    sequence: *sequence,
                    topic_name: TOPIC.to_owned(),
                    extend_data: payload,
                };
                let topic = encode_addressed_dynamic_topic_message(
                    &record,
                    local_id,
                    std::slice::from_ref(&self.peer_id),
                )?;
                crate::continuity::wire::sync_frame::build_message_center_sync(&topic)
            })
            .collect()
    }
}

impl Drop for ClientRouteGuard {
    fn drop(&mut self) {
        {
            let Ok(mut peers) = self.service.peers.lock() else {
                return;
            };
            if self.generation != self.service.route_generation.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let Some(state) = peers.get_mut(&self.peer_id) else {
                return;
            };
            let Some(client) = state.client.as_mut() else {
                return;
            };
            client.routes = client.routes.saturating_sub(1);
            if client.routes != 0 {
                return;
            }
            client.status.phase = ClientPhase::Disconnected;
            client.status.channel_ready = false;
            client.status.subscription_delivery = None;
            client.clear_subscription_receipt();
            client.status.apps.clear();
            client.status.error_code = None;
            client.next_retry = None;
            state.encryption_key = None;
            state.encryption_number = None;
            state.pending_key = None;
        }
        self.service.emit_client_status(&self.peer_id);
    }
}

pub(super) fn peer_key(peer_id: &str) -> String {
    crate::continuity::netbus::peer::canonical_peer_key(peer_id)
}

#[cfg(test)]
mod peer_key_tests {
    use super::peer_key;
    use base64::Engine;

    #[test]
    fn hexadecimal_full_id_and_base64_hash_share_short_id() {
        let hash = [0xAB, 0xCD, 0xEF, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(peer_key(&hex::encode(hash)), "ABCDEF01");
        assert_eq!(peer_key(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash)), "ABCDEF01");
        assert_eq!(peer_key("abcdef01"), "ABCDEF01");
    }

    #[test]
    fn stale_route_guard_cannot_close_new_account_route() {
        use std::sync::Arc;
        let service = Arc::new(super::NotifyTransService::new());
        let previous = service.attach_client_route("ABCDEF01");
        service.clear_account_peers();
        let next = service.attach_client_route("ABCDEF01");
        drop(previous);
        let peers = service.peers.lock().unwrap();
        assert_eq!(peers["ABCDEF01"].client.as_ref().unwrap().routes, 1);
        drop(peers);
        drop(next);
    }
}

impl NotifyTransService {
    /// 切换通知流转有效开关：
    /// - 关闭时清理内存密钥、清空云端订阅缓存并对所有活跃连接排队补发 `un_sub`；
    /// - 开启时对所有活跃连接重新发起 `ExchangingKey` 握手（不复用旧密钥），满足手动重连需求。
    pub fn set_relay_enabled(&self, enabled: bool) {
        let prev = self
            .relay_enabled
            .swap(enabled, std::sync::atomic::Ordering::AcqRel);
        if prev == enabled {
            return;
        }
        let affected_peers: Vec<String> = {
            let Ok(mut peers) = self.peers.lock() else {
                self.relay_enabled.store(false, std::sync::atomic::Ordering::Release);
                self.clear_reported_statuses();
                return;
            };
            let mut ids = Vec::new();
            for (peer_id, state) in peers.iter_mut() {
                let Some(client) = state.client.as_mut() else {
                    continue;
                };
                if client.routes == 0 {
                    continue;
                }
                client.clear_subscription_receipt();
                if enabled {
                    client.pending_unsubscribe = false;
                    client.status.phase = ClientPhase::ExchangingKey;
                    client.status.subscription_delivery = None;
                    client.status.attempts = 0;
                    client.status.error_code = None;
                    client.status.apps.clear();
                    client.key_resets = 0;
                    client.next_retry = Some(Instant::now());
                    state.encryption_key = None;
                    state.encryption_number = None;
                    state.pending_key = None;
                } else {
                    client.pending_unsubscribe = true;
                    client.status.phase = ClientPhase::Disconnected;
                    client.status.channel_ready = false;
                    client.status.subscription_delivery = None;
                    client.status.attempts = 0;
                    client.status.error_code = None;
                    client.status.apps.clear();
                    client.next_retry = None;
                    state.encryption_key = None;
                    state.encryption_number = None;
                    state.pending_key = None;
                }
                ids.push(peer_id.clone());
            }
            ids
        };
        if !enabled {
            self.clear_reported_statuses();
            super::mipush_cloud::clear_subscribed_cloud_peers(&self.cloud);
        }
        for peer_id in affected_peers {
            self.emit_client_status(&peer_id);
        }
        self.wake_business();
    }

    pub fn attach_client_route(self: &Arc<Self>, peer_id: &str) -> ClientRouteGuard {
        let peer_id = peer_key(peer_id);
        let enabled = self.is_relay_enabled();
        let generation = {
            let Ok(mut peers) = self.peers.lock() else {
                return ClientRouteGuard {
                    service: self.clone(),
                    peer_id,
                    generation: self.route_generation.load(std::sync::atomic::Ordering::Acquire),
                };
            };
            let state = peers.entry(peer_id.clone()).or_default();
            if state.client.as_ref().is_none_or(|c| c.routes == 0) {
                if !enabled {
                    state.encryption_key = None;
                    state.encryption_number = None;
                    state.pending_key = None;
                    state.client = Some(ClientHandshake::new_disconnected(&peer_id));
                } else {
                    let mut hs = ClientHandshake::new(&peer_id);
                    if let Some((persisted_key, persisted_num)) =
                        super::mipush_cloud::load_persisted_peer_key_with_number(&self.cloud, &peer_id)
                    {
                        state.encryption_key = Some(persisted_key);
                        state.encryption_number = Some(persisted_num);
                        // 已保存密钥只允许重新订阅，不证明当前连接的订阅有效。
                        hs.status.phase = ClientPhase::Subscribing;
                    } else {
                        state.encryption_key = None;
                        state.encryption_number = None;
                    }
                    state.client = Some(hs);
                }
            }
            state.client.as_mut().unwrap().routes += 1;
            self.route_generation.load(std::sync::atomic::Ordering::Acquire)
        };
        self.emit_client_status(&peer_id);
        ClientRouteGuard {
            service: self.clone(),
            peer_id,
            generation,
        }
    }

    #[cfg(test)]
    pub fn mark_peer_ready(&self, peer_id: &str) {
        if !self.is_relay_enabled() {
            return;
        }
        let peer_id = peer_key(peer_id);
        {
            let Ok(mut peers) = self.peers.lock() else {
                return;
            };
            let state = peers.entry(peer_id.clone()).or_default();
            let client = state
                .client
                .get_or_insert_with(|| ClientHandshake::new(&peer_id));
            client.status.phase = ClientPhase::Ready;
            client.status.subscription_delivery = Some(SubscriptionDelivery::Confirmed);
            client.status.error_code = None;
            client.next_retry = None;
        }
        super::mipush_cloud::ensure_mipush_cloud_subscriber(&self.cloud, &peer_id);
        self.emit_client_status(&peer_id);
    }

    pub(super) fn set_channel_ready(&self, peer_id: &str, ready: bool) {
        if ready && !self.is_relay_enabled() { return; }
        let peer = peer_key(peer_id);
        let changed = {
            let Ok(mut peers) = self.peers.lock() else { return; };
            let Some(client) = peers.get_mut(&peer).and_then(|state| state.client.as_mut()) else { return; };
            if client.routes == 0 || client.status.channel_ready == ready { false } else {
                client.status.channel_ready = ready;
                true
            }
        };
        if changed { self.emit_client_status(&peer); }
    }

    pub(super) fn update_subscription_delivery(&self, peer_id: &str, delivery: interconnect_core::sdk::DeliveryState) {
        if !self.is_relay_enabled() { return; }
        let peer = peer_key(peer_id);
        let changed = {
            let Ok(mut peers) = self.peers.lock() else { return; };
            let Some(client) = peers.get_mut(&peer).and_then(|state| state.client.as_mut()) else { return; };
            let delivery = SubscriptionDelivery::from(delivery);
            if client.routes == 0 || client.status.phase == ClientPhase::Ready || !client.subscription_receipts.is_empty()
                || client.status.subscription_delivery == Some(delivery) { false } else {
                client.status.subscription_delivery = Some(delivery);
                true
            }
        };
        if changed { self.emit_client_status(&peer); }
    }

    /// 所有订阅线路登记同一类凭据，状态读取直接查询实际请求而非消费事件。
    pub(super) fn track_subscription(&self, peer_id: &str, receipt: interconnect_core::sdk::DeliveryReceipt) {
        let peer = peer_key(peer_id);
        {
            let Ok(mut peers) = self.peers.lock() else {
                receipt.cancel_queued();
                return;
            };
            let Some(client) = peers.get_mut(&peer).and_then(|state| state.client.as_mut()) else {
                receipt.cancel_queued();
                return;
            };
            if !self.is_relay_enabled() || client.routes == 0 || client.status.phase == ClientPhase::Ready {
                receipt.cancel_queued();
                return;
            }
            // 保留其他线路尚未结算的请求，关闭时一并撤销；已终结的凭据不再累积。
            client.subscription_receipts.retain(|old| !old.snapshot().state.is_terminal());
            client.subscription_receipts.push(receipt);
        }
        self.emit_client_status(&peer);
    }

    pub(super) fn mark_peer_subscribing(&self, peer_id: &str) {
        if !self.is_relay_enabled() { return; }
        let peer = peer_key(peer_id);
        {
            let Ok(mut peers) = self.peers.lock() else { return; };
            let Some(client) = peers.get_mut(&peer).and_then(|state| state.client.as_mut()) else { return; };
            if client.routes == 0 || client.status.phase == ClientPhase::Ready { return; }
            client.status.phase = ClientPhase::Subscribing;
            client.status.error_code = None;
            client.next_retry = Some(Instant::now() + RETRY_DELAY);
        }
        self.emit_client_status(&peer);
    }

    /// 由各会话轮询循环调用。权限拒绝回调享有独立的有限授权重试窗口；其余阶段仅重试当前请求。
    pub fn poll_client(&self, peer_id: &str, now: Instant) -> Vec<Vec<u8>> {
        let peer_id = peer_key(peer_id);
        if !self.is_relay_enabled() {
            let Ok(mut peers) = self.peers.lock() else {
                return Vec::new();
            };
            if let Some(client) = peers.get_mut(&peer_id).and_then(|s| s.client.as_mut()) {
                if client.routes > 0 && client.pending_unsubscribe {
                    client.pending_unsubscribe = false;
                    return vec![Self::build_client_unsubscribe_packet()];
                }
            }
            return Vec::new();
        }
        let packets = {
            let Ok(mut peers) = self.peers.lock() else {
                return Vec::new();
            };
            let Some(state) = peers.get_mut(&peer_id) else {
                return Vec::new();
            };
            let Some(client) = state.client.as_mut() else {
                return Vec::new();
            };
            if client.subscription_receipts.iter().any(|receipt| !receipt.snapshot().state.is_terminal()) {
                return Vec::new();
            }
            if client.routes == 0
                || !matches!(
                    client.status.phase,
                    ClientPhase::ExchangingKey
                        | ClientPhase::Subscribing
                        | ClientPhase::PermissionDenied
                )
                || (client.status.phase == ClientPhase::PermissionDenied
                    && client.next_retry.is_none())
                || client.next_retry.is_some_and(|deadline| now < deadline)
            {
                return Vec::new();
            }
            let limit = if client.status.phase == ClientPhase::PermissionDenied {
                PERMISSION_ATTEMPTS
            } else {
                MAX_ATTEMPTS
            };
            if client.status.attempts >= limit {
                if client.status.phase != ClientPhase::PermissionDenied {
                    client.status.phase = ClientPhase::TimedOut;
                }
                client.next_retry = None;
                Vec::new()
            } else {
                client.status.attempts += 1;
                client.next_retry = Some(now + RETRY_DELAY);
                if client.status.phase == ClientPhase::ExchangingKey
                    || (client.status.phase == ClientPhase::PermissionDenied
                        && state.encryption_key.is_none())
                {
                    vec![
                        MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_EXC_KEY)
                            .encode(),
                    ]
                } else {
                    let mut ack =
                        MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_ACK_KEY);
                    ack.put(
                        constants::PARAM_ENC_NUMBER,
                        serde_json::json!(state.encryption_number),
                    );
                    vec![ack.encode(), Self::build_client_subscribe_packet()]
                }
            }
        };
        self.emit_client_status(&peer_id);
        packets
    }

    pub fn client_statuses(&self) -> Vec<ClientStatus> {
        let mut statuses = self.reported_statuses.lock().clone();
        // 对端表含认证协商状态；锁异常时不读内部值，也不展示可能已失效的诊断结果。
        let Ok(peers) = self.peers.lock() else {
            return Vec::new();
        };
        for (id, state) in peers.iter() {
            if let Some(client) = &state.client {
                statuses.insert(id.clone(), client.snapshot());
            }
        }
        let mut statuses: Vec<_> = statuses.into_values().collect();
        statuses.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));
        statuses
    }

    pub fn report_client_status(&self, mut status: ClientStatus) {
        if !self.is_relay_enabled() {
            return;
        }
        status.peer_id = peer_key(&status.peer_id);
        if status.phase == ClientPhase::Ready {
            super::mipush_cloud::ensure_mipush_cloud_subscriber(&self.cloud, &status.peer_id);
        }
        self.reported_statuses
            .lock()
            .insert(status.peer_id.clone(), status);
    }

    pub fn clear_reported_statuses(&self) {
        self.reported_statuses.lock().clear();
    }

    fn emit_client_status(&self, peer_id: &str) {
        let status = self
            .peers
            .lock()
            .ok()
            .and_then(|peers| {
                peers
                    .get(peer_id)
                    .and_then(|state| state.client.as_ref().map(ClientHandshake::snapshot))
            });
        if let Some(status) = status {
            let sink = self.sink.with(|slot| slot.clone());
            if let Some(sink) = sink {
                sink.on_status(&status);
            }
        }
    }

    /// 统一消费客户端回调，确保双向传输都能按相同顺序产出 `ack -> subscribe -> query` 序列。
    pub(super) fn client_callback(&self, peer_id: &str, entity: &MessageEntity) -> Vec<Vec<u8>> {
        if !self.is_relay_enabled() {
            return Vec::new();
        }
        let peer_id = peer_key(peer_id);
        let now = Instant::now();
        let mut packets = Vec::new();
        {
            let Ok(mut peers) = self.peers.lock() else {
                return packets;
            };
            let state = peers.entry(peer_id.clone()).or_default();
            let Some(client) = state.client.as_mut() else {
                return packets;
            };
            if client.routes == 0 || client.status.phase == ClientPhase::Disconnected {
                return packets;
            }
            let code = entity
                .get(constants::PARAM_CODE)
                .and_then(|v| v.as_i64())
                .and_then(|code| i32::try_from(code).ok())
                .unwrap_or(RESULT_FAIL);
            match entity.class_name.as_str() {
                constants::CLASS_KEY_CALLBACK => {
                    if entity.method_name == constants::METHOD_ERROR {
                        client.fail(code);
                    } else if entity.method_name == constants::METHOD_SUCCESS {
                        let info = entity
                            .get(constants::PARAM_RESULT)
                            .and_then(|v| serde_json::from_value::<EncryptionInfo>(v.clone()).ok());
                        if let Some((info, key)) = info.and_then(|info| {
                            decode_encryption_key(&info.encryption_key)
                                .ok()
                                .map(|key| (info, key))
                        }) {
                            // 已安装密钥的重复回调仍须回发 ack 确认，但不得重置已就绪的客户端状态。
                            let duplicate = state.encryption_key == Some(key)
                                && state.encryption_number == Some(info.encryption_number);
                            if client.status.phase == ClientPhase::Ready && !duplicate {
                                return packets;
                            }
                            state.encryption_key = Some(key);
                            state.encryption_number = Some(info.encryption_number);
                            state.pending_key = None;
                            super::mipush_cloud::persist_peer_encryption_key(
                                &self.cloud,
                                &peer_id,
                                key,
                                info.encryption_number,
                            );
                            let mut ack = MessageEntity::new(
                                constants::CLASS_TRANS,
                                constants::METHOD_ACK_KEY,
                            );
                            ack.put(
                                constants::PARAM_ENC_NUMBER,
                                serde_json::json!(info.encryption_number),
                            );
                            packets.push(ack.encode());
                            if !duplicate || client.status.phase != ClientPhase::Ready {
                                client.status.phase = ClientPhase::Subscribing;
                                client.status.attempts = 1;
                                client.status.error_code = None;
                                client.next_retry = Some(now + RETRY_DELAY);
                                packets.push(Self::build_client_subscribe_packet());
                            }
                        } else {
                            client.fail(RESULT_FAIL);
                        }
                    }
                }
                constants::CLASS_SUB_CALLBACK if entity.method_name == constants::METHOD_RESULT => {
                    if client.status.phase != ClientPhase::Subscribing {
                        return packets;
                    }
                    if code == CODE_NO_ENCRYPTION_KEY {
                        state.encryption_key = None;
                        state.encryption_number = None;
                        client.key_resets += 1;
                        if client.key_resets >= MAX_ATTEMPTS {
                            client.fail(code);
                        } else {
                            client.status.phase = ClientPhase::ExchangingKey;
                            client.status.attempts = 0;
                            client.next_retry = Some(now + RETRY_DELAY);
                        }
                    } else if code != RESULT_SUCCESS {
                        client.fail(code);
                    } else if let Some(results) =
                        entity.get(constants::PARAM_RESULT).and_then(|v| {
                            serde_json::from_value::<Vec<SubscriptionResult>>(v.clone()).ok()
                        })
                    {
                        let requested: HashSet<_> = Self::default_subscription_app_list()
                            .into_iter()
                            .filter_map(|app| {
                                app.get("packageName")
                                    .and_then(|p| p.as_str())
                                    .map(str::to_owned)
                            })
                            .collect();
                        let accepted = results.iter().any(|r| {
                            r.result_code == RESULT_SUCCESS
                                && requested.contains(&r.app_info.package_name)
                        });
                        let failure = results
                            .iter()
                            .find(|r| r.result_code != RESULT_SUCCESS)
                            .map(|r| r.result_code)
                            .unwrap_or(RESULT_FAIL);
                        client.status.apps = results;
                        if state.encryption_key.is_some() && accepted {
                            client.status.phase = ClientPhase::Ready;
                            client.clear_subscription_receipt();
                            client.status.subscription_delivery = Some(SubscriptionDelivery::Confirmed);
                            client.status.error_code = None;
                            client.next_retry = None;
                            packets.push(Self::build_client_query_packet());
                            super::mipush_cloud::ensure_mipush_cloud_subscriber(&self.cloud, &peer_id);
                        } else {
                            client.fail(failure);
                        }
                    } else {
                        client.fail(RESULT_FAIL);
                    }
                }
                constants::CLASS_QUERY_CALLBACK
                    if entity.method_name == constants::METHOD_RESULT =>
                {
                    if code != RESULT_SUCCESS {
                        client.fail(code);
                    }
                }
                _ => {}
            }
        }
        self.emit_client_status(&peer_id);
        packets
    }

    /// 返回指定对端通知流转握手或退订所需的最近截止时间；已就绪、已断开或无活跃路由时返回 `None`。
    pub(crate) fn next_client_deadline_for(&self, peer_id: &str, now: Instant) -> Option<Instant> {
        let peer_id = peer_key(peer_id);
        let Ok(peers) = self.peers.lock() else {
            return None;
        };
        let client = peers.get(&peer_id)?.client.as_ref()?;
        if client.routes == 0 {
            return None;
        }
        if !self.is_relay_enabled() {
            return client.pending_unsubscribe.then_some(now);
        }
        if client
            .subscription_receipts
            .iter()
            .any(|receipt| !receipt.snapshot().state.is_terminal())
        {
            return Some(now + Duration::from_millis(100));
        }
        if matches!(
            client.status.phase,
            ClientPhase::ExchangingKey
                | ClientPhase::Subscribing
                | ClientPhase::PermissionDenied
        ) {
            return match client.next_retry {
                Some(deadline) => Some(deadline),
                None if client.status.phase != ClientPhase::PermissionDenied => Some(now),
                None => None,
            };
        }
        None
    }

    pub fn build_client_subscribe_packet() -> Vec<u8> {
        let mut sub = MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_SUB);
        sub.put(
            constants::PARAM_APP_LIST,
            serde_json::json!(Self::default_subscription_app_list()),
        );
        sub.encode()
    }

    pub fn build_client_unsubscribe_packet() -> Vec<u8> {
        let mut un_sub = MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_UN_SUB);
        un_sub.put(
            constants::PARAM_APP_LIST,
            serde_json::json!(Self::default_subscription_app_list()),
        );
        un_sub.encode()
    }
}
