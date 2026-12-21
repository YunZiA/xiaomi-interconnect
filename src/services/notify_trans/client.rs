//! Per-device notification receiver handshake. All authenticated routes for a
//! phone share this state, including the retry deadline and subscription result.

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

/// Public diagnostic state; deliberately contains neither encryption keys nor
/// notification text. Subscription failures retain their per-application codes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientStatus {
    pub peer_id: String,
    pub phase: ClientPhase,
    pub attempts: u8,
    pub error_code: Option<i32>,
    pub apps: Vec<SubscriptionResult>,
}

#[derive(Debug, Clone)]
pub(super) struct ClientHandshake {
    status: ClientStatus,
    next_retry: Option<Instant>,
    routes: usize,
    key_resets: u8,
    /// 关闭通知流转开关时标记待在活跃通道上补发一次 `un_sub` 退订包。
    pending_unsubscribe: bool,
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
            },
            next_retry: None,
            routes: 0,
            key_resets: 0,
            pending_unsubscribe: false,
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
        // HyperOS also returns -2 while its authorization dialog is open.
        // The grant is asynchronous: repeat the same request for a bounded
        // window so granting permission does not require restarting the app.
        self.next_retry = (code == CODE_NO_PERMISSION).then(|| Instant::now() + RETRY_DELAY);
    }
}

/// Keeps the key alive while any authenticated inbound/outbound route exists.
/// The last route closing discards it so a reconnect negotiates a fresh key.
pub struct ClientRouteGuard {
    service: Arc<NotifyTransService>,
    peer_id: String,
}

impl ClientRouteGuard {
    pub fn poll_sync_messages(
        &self,
        local_id: &str,
        sequence: &mut u8,
        now: Instant,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        use crate::services::clipboard::message_center::{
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
            let mut peers = self.service.peers.lock().unwrap();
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
    let id = peer_id.trim();
    if id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return id.to_ascii_uppercase();
    }
    if let Ok(bytes) = base64::Engine::decode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        id,
    ) {
        if bytes.len() >= 4 {
            return format!(
                "{:02X}{:02X}{:02X}{:02X}",
                bytes[0], bytes[1], bytes[2], bytes[3]
            );
        }
    }
    id.to_owned()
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
            let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
            let mut ids = Vec::new();
            for (peer_id, state) in peers.iter_mut() {
                let Some(client) = state.client.as_mut() else {
                    continue;
                };
                if client.routes == 0 {
                    continue;
                }
                if enabled {
                    client.pending_unsubscribe = false;
                    client.status.phase = ClientPhase::ExchangingKey;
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
            super::mipush_cloud::clear_subscribed_cloud_peers();
        }
        for peer_id in affected_peers {
            self.emit_client_status(&peer_id);
        }
    }

    pub fn attach_client_route(self: &Arc<Self>, peer_id: &str) -> ClientRouteGuard {
        let peer_id = peer_key(peer_id);
        let enabled = self.is_relay_enabled();
        {
            let mut peers = self.peers.lock().unwrap();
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
                        super::mipush_cloud::load_persisted_peer_key_with_number(&peer_id)
                    {
                        state.encryption_key = Some(persisted_key);
                        state.encryption_number = Some(persisted_num);
                        hs.status.phase = ClientPhase::Ready;
                        super::mipush_cloud::ensure_mipush_cloud_subscriber(&peer_id);
                    } else {
                        state.encryption_key = None;
                        state.encryption_number = None;
                    }
                    state.client = Some(hs);
                }
            }
            state.client.as_mut().unwrap().routes += 1;
        }
        self.emit_client_status(&peer_id);
        ClientRouteGuard {
            service: self.clone(),
            peer_id,
        }
    }

    pub fn mark_peer_ready(&self, peer_id: &str) {
        if !self.is_relay_enabled() {
            return;
        }
        let peer_id = peer_key(peer_id);
        {
            let mut peers = self.peers.lock().unwrap();
            let state = peers.entry(peer_id.clone()).or_default();
            let client = state
                .client
                .get_or_insert_with(|| ClientHandshake::new(&peer_id));
            client.status.phase = ClientPhase::Ready;
            client.status.error_code = None;
            client.next_retry = None;
        }
        super::mipush_cloud::ensure_mipush_cloud_subscriber(&peer_id);
        self.emit_client_status(&peer_id);
    }

    /// Called by either session loop. Permission callbacks get a separate
    /// bounded grant window; other stages retry only their current request.
    pub fn poll_client(&self, peer_id: &str, now: Instant) -> Vec<Vec<u8>> {
        let peer_id = peer_key(peer_id);
        if !self.is_relay_enabled() {
            let mut peers = self.peers.lock().unwrap();
            if let Some(client) = peers.get_mut(&peer_id).and_then(|s| s.client.as_mut()) {
                if client.routes > 0 && client.pending_unsubscribe {
                    client.pending_unsubscribe = false;
                    return vec![Self::build_client_unsubscribe_packet()];
                }
            }
            return Vec::new();
        }
        let packets = {
            let mut peers = self.peers.lock().unwrap();
            let Some(state) = peers.get_mut(&peer_id) else {
                return Vec::new();
            };
            let Some(client) = state.client.as_mut() else {
                return Vec::new();
            };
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
        let mut statuses = self.reported_statuses.lock().unwrap().clone();
        for (id, state) in self.peers.lock().unwrap().iter() {
            if let Some(client) = &state.client {
                statuses.insert(id.clone(), client.status.clone());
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
            super::mipush_cloud::ensure_mipush_cloud_subscriber(&status.peer_id);
        }
        self.reported_statuses
            .lock()
            .unwrap()
            .insert(status.peer_id.clone(), status);
    }

    pub fn clear_reported_statuses(&self) {
        self.reported_statuses.lock().unwrap().clear();
    }

    fn emit_client_status(&self, peer_id: &str) {
        let status = self
            .peers
            .lock()
            .unwrap()
            .get(peer_id)
            .and_then(|state| state.client.as_ref().map(|client| client.status.clone()));
        if let Some(status) = status {
            let sink = self.sink.lock().unwrap().clone();
            if let Some(sink) = sink {
                sink.on_status(&status);
            }
        }
    }

    /// Consume client callbacks centrally so both transport directions emit
    /// the same ordered ack -> subscribe -> query sequence.
    pub(super) fn client_callback(&self, peer_id: &str, entity: &MessageEntity) -> Vec<Vec<u8>> {
        if !self.is_relay_enabled() {
            return Vec::new();
        }
        let peer_id = peer_key(peer_id);
        let now = Instant::now();
        let mut packets = Vec::new();
        {
            let mut peers = self.peers.lock().unwrap();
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
                            // A duplicate callback for an already installed key must
                            // still be acknowledged, but must not reset a ready client.
                            let duplicate = state.encryption_key == Some(key)
                                && state.encryption_number == Some(info.encryption_number);
                            if client.status.phase == ClientPhase::Ready && !duplicate {
                                return packets;
                            }
                            state.encryption_key = Some(key);
                            state.encryption_number = Some(info.encryption_number);
                            state.pending_key = None;
                            super::mipush_cloud::persist_peer_encryption_key(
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
                            client.status.error_code = None;
                            client.next_retry = None;
                            packets.push(Self::build_client_query_packet());
                            super::mipush_cloud::ensure_mipush_cloud_subscriber(&peer_id);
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
