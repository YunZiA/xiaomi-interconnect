//! BLE 物理同步及逻辑负载封装；业务服务自行选择超时、介质与路由。

use prost::Message;
use std::{borrow::Cow, future::Future, sync::Arc, time::Duration};
use crate::{
    ble_proto::{BleSessionManager, GattClient, GattFrameReassembler, retry_gatt_transport_error},
    driver_api::{BleEndpoint, ConnectionAdmission, GattConnectPending, GattNotifications},
};

#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod link_tests;
mod link;
pub use link::{BleBusinessLink, BleControl, BleOpening};

/// 交互业务的第二次连接仅用于既有传输错误兼容；各业务独立选择是否允许超时重试。
#[derive(Clone, Copy)]
pub struct BleInteractiveRetryPolicy {
    pub operation: &'static str,
    pub delay: Duration,
    pub retry_timeout: bool,
}

/// 允许最多两次交互连接。优先级及逐设备守卫覆盖连接、任务和退避全过程，
/// 不在准入失败或对端主动断开业务时重新执行任务。
pub async fn run_interactive_gatt_retry<T, Fut>(
    manager: &BleSessionManager,
    endpoint: BleEndpoint,
    admission: ConnectionAdmission<'_>,
    policy: BleInteractiveRetryPolicy,
    run: impl FnMut(Arc<GattClient>) -> Fut,
) -> anyhow::Result<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    let (value, _lease) =
        run_interactive_gatt_retry_with_lease(manager, endpoint, admission, policy, run).await?;
    Ok(value)
}

/// 交接到其他介质之前，调用者仍独占原 GATT 链路及交互优先级。
/// 释放租约后后台业务才可重新使用同一设备的 GATT 会话。
pub struct InteractiveGattLease {
    _client: Arc<GattClient>,
    _device: tokio::sync::OwnedMutexGuard<()>,
    _priority: crate::ble_proto::InteractiveGattGuard,
}

/// 与普通交互重试具有相同的准入及失败规则，但成功时移交会话租约而非立即释放。
pub async fn run_interactive_gatt_retry_with_lease<T, Fut>(
    manager: &BleSessionManager,
    endpoint: BleEndpoint,
    admission: ConnectionAdmission<'_>,
    policy: BleInteractiveRetryPolicy,
    mut run: impl FnMut(Arc<GattClient>) -> Fut,
) -> anyhow::Result<(T, InteractiveGattLease)>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    let priority = manager.enter_interactive()?;
    let device = manager.acquire_endpoint(&endpoint).await?;
    for attempt in 0..2 {
        anyhow::ensure!(admission(), "BLE {} endpoint admission expired", policy.operation);
        let client = match manager.connect_endpoint(endpoint.clone(), admission).await {
            Ok(client) => Arc::new(client),
            Err(error) if attempt == 0 && !error.is::<GattConnectPending>() => {
                tokio::time::sleep(policy.delay).await;
                continue;
            }
            Err(error) => return Err(error),
        };
        anyhow::ensure!(admission(), "BLE {} endpoint admission changed", policy.operation);
        match run(client.clone()).await {
            Ok(value) => return Ok((value, InteractiveGattLease {
                _client: client,
                _device: device,
                _priority: priority,
            })),
            Err(error) if attempt == 0 && retry_gatt_transport_error(&error, policy.retry_timeout) => {
                // 保持与原业务循环一致：退避期间不释放本轮客户端或设备锁。
                tokio::time::sleep(policy.delay).await;
            }
            Err(error) => return Err(error),
        }
    }
    anyhow::bail!("BLE GATT {} session failed", policy.operation)
}

/// 对不能重复执行的业务（例如已经提交确认的互传）只允许一次 GATT 会话尝试。
pub async fn run_interactive_gatt_once<T, Fut>(
    manager: &BleSessionManager,
    endpoint: BleEndpoint,
    admission: ConnectionAdmission<'_>,
    operation: &'static str,
    run: impl FnOnce(GattClient) -> Fut,
) -> anyhow::Result<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    let _priority = manager.enter_interactive()?;
    let _device = manager.acquire_endpoint(&endpoint).await?;
    anyhow::ensure!(admission(), "BLE {operation} endpoint admission expired");
    let client = manager.connect_endpoint(endpoint, admission).await?;
    anyhow::ensure!(admission(), "BLE {operation} endpoint admission changed");
    run(client).await
}

/// 单次通知读取的结果；不把收到部分 ATT 分片当作完成的业务帧。
pub enum BleBusinessFrame {
    Frame(Vec<u8>),
    Partial,
    Timeout,
    Closed,
}

/// 保持单条 GATT 连接内的分片状态，每次读取只消费一次通知。
/// 超时、断开或部分分片返回给业务，让其各自维护握手及业务截止时间。
#[derive(Default)]
pub struct BleBusinessFrameReader {
    reassembler: GattFrameReassembler,
}

impl BleBusinessFrameReader {
    pub fn new() -> Self {
        Self { reassembler: GattFrameReassembler::new() }
    }

    pub fn feed(&mut self, fragment: &[u8]) -> Option<Vec<u8>> {
        self.reassembler.feed(fragment)
    }

    pub fn clear(&mut self) {
        self.reassembler.clear();
    }

    pub async fn receive(
        &mut self,
        notifications: &mut GattNotifications,
        timeout: Duration,
        observe_fragment: impl FnOnce(&[u8]),
    ) -> BleBusinessFrame {
        match tokio::time::timeout(timeout, notifications.recv()).await {
            Ok(Some(fragment)) => {
                observe_fragment(&fragment);
                self.feed(&fragment).map_or(BleBusinessFrame::Partial, BleBusinessFrame::Frame)
            }
            Ok(None) => BleBusinessFrame::Closed,
            Err(_) => BleBusinessFrame::Timeout,
        }
    }
}

/// 线路标识优先，其次证书短 ID；未登记时使用宿主注入的广播短 ID。
pub fn resolve_local_short_id(wire_id: Option<&str>, cert_did: Option<&str>, fallback: [u8;4]) -> String {
    use crate::netbus::peer::ShortDeviceId;
    wire_id.and_then(ShortDeviceId::from_hex)
        .or_else(|| cert_did.and_then(ShortDeviceId::from_cert_did))
        .map(|id| id.to_string()).unwrap_or_else(|| hex::encode_upper(fallback))
}

use crate::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
use crate::auth::d2d_cipher::DirectionalD2dKeys;
use crate::identity::cert_enrol::DeviceIdentity;
use crate::wire::{
    logical_channel::{decode_connected_payload, decode_connected_raw_payload_v2},
    netbus_frame::{
        auth_handshake_inner_frame, decode_phys_reuse_payload_v2, AuthHandshakeFrame, DeviceInfo,
        LogiConnInnerFrame, LogiConnSyncInfoFrame, NetworkInfo, OptionalBool, PhysConnExtOptions,
        PhysConnSyncDeviceInfoRequestFrame, UidFeatureInfo, WifiCapabilites,
    },
    trans_packet::decode_trans_packet,
};

/// 一次 BLE 会话的同账号认证状态。调用方负责发送认证回复与后续业务请求，
/// 以及在认证成功的业务请求发出后安装协商出的线路密钥。
pub struct BleAuthentication {
    identity: Option<DeviceIdentity>,
    handshake: Option<SameAccountClientHandshake>,
    /// 快连密钥可能在重新认证前已经存在，不能用其有无判断本次握手是否已发送过请求。
    opened: bool,
    pub active_keys: Option<DirectionalD2dKeys>,
    pub peer_key_index: u32,
}

/// 两条 BLE 业务路由都使用相同的 MessageCenter 握手字段；认证后重发时需要确认。
pub fn message_center_request(further_confirm: bool) -> LogiConnInnerFrame {
    use crate::wire::netbus_frame::request_inner_frame;
    request_inner_frame(business_request(
        further_confirm,
        "00150323".into(),
        Vec::new(),
        0x10,
        10_000,
        2,
    ))
}

/// 认证回复沿收到的逻辑连接返回；初次 SyncInfo 可能尚未分配双方逻辑 ID。
pub fn reply_route(
    frame: &crate::wire::netbus_frame::LogiConnFrame,
    message_center: bool,
    service_local_id: u8,
) -> (u8, u8, u32) {
    let local = if message_center {
        1
    } else if frame.remote_id != 0 {
        frame.remote_id as u8
    } else {
        service_local_id
    };
    (local, (frame.local_id as u8).max(1), frame.logi_conn_id)
}

pub use crate::wire::logical_channel::encode_logical_transport_packet as encode_logical_packet;

/// 服务请求中的固定字段由 SDK 维护；各业务显式提供服务名、信任级别、时限及请求介质
/// （当前业务使用 `request_conn_type = 2` 的 BLE 与 `32` 的 Wi-Fi P2P）。
pub fn business_request(
    further_confirm: bool,
    service_name: String,
    private_data: Vec<u8>,
    trust_level: u32,
    timeout: u32,
    request_conn_type: u32,
) -> crate::wire::netbus_frame::LogiConnRequestFrame {
    crate::wire::netbus_frame::LogiConnRequestFrame {
        further_confirm,
        service_name,
        private_data,
        trust_level,
        timeout,
        request_conn_type,
        field7_enabled: true,
        options: Vec::new(),
    }
}

/// 为已经过业务 Channel SDK 封装的负载添加不含额外 D2D 加密的物理复用头及传输头。
pub fn encode_proxy_payload_packet(peer_id: u8, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
    use crate::wire::{
        netbus_frame::{encode_phys_reuse_payload_v2, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2},
        trans_packet::encode_trans_packet,
    };
    let reuse = encode_phys_reuse_payload_v2(peer_id, false, payload)?;
    encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reuse)
}

pub fn encode_networking_packet(
    dest_id: u8,
    body: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    use crate::wire::{
        logical_channel::{
            encode_connected_module_payload_v2, encode_typed_module_payload, PayloadModule,
        },
        netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        trans_packet::encode_trans_packet,
    };
    let module = encode_typed_module_payload(PayloadModule::Networking, body)?;
    let connected = encode_connected_module_payload_v2(dest_id, &module, keys)?;
    encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)
}

/// 按 Channel SDK 的外层协议类型解码响应，不混用两种不同的字段布局。
pub fn decode_proxy_response(protocol_type: u8, payload: &[u8]) -> anyhow::Result<(u32, Vec<u8>)> {
    use crate::channel_rpc::{
        ResponseOfCreateProxyChannel, ResponseOfPeerPort,
        CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
    };
    let (channel_id, key) = match protocol_type {
        CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL => {
            let response = ResponseOfCreateProxyChannel::decode(payload)?;
            // 手机代理响应字段 4 为 1 时仍可成功打开，不能按 PeerPort 的状态字段解释。
            (response.server_channel_id, response.user_security_key)
        }
        CHANNEL_PROTOCOL_RESPONSE_PEER_PORT => {
            let response = ResponseOfPeerPort::decode(payload)?;
            anyhow::ensure!(
                response.status == 0,
                "phone rejected peer port (status {})",
                response.status
            );
            (response.server_channel_id, response.user_security_key)
        }
        _ => anyhow::bail!("unexpected Channel SDK response type"),
    };
    anyhow::ensure!(
        channel_id != 0,
        "phone did not establish a valid proxy channel"
    );
    Ok((channel_id, key))
}

/// 一条已开通的 BLE Channel SDK 代理通道。
/// 保留本轮请求密钥及最近一次有效响应的通道 ID，未收到有效开通响应前 ID 为 0。
pub struct BleProxyChannel {
    request_key: [u8; 32],
    active_key: [u8; 32],
    channel_id: u32,
}

impl BleProxyChannel {
    pub fn new(request_key: [u8; 32]) -> Self {
        Self { request_key, active_key: request_key, channel_id: 0 }
    }

    /// 认证成功后重发业务开通请求时替换请求密钥；当前活跃代理密钥在收到响应前不更改。
    pub fn replace_request_key(&mut self, request_key: [u8; 32]) {
        self.request_key = request_key;
    }

    /// 只有合法且非零的响应 ID 才更新状态；省略兼容响应密钥时保持已有线路密钥。
    pub fn accept_response(&mut self, protocol_type: u8, payload: &[u8]) -> anyhow::Result<u32> {
        let (channel_id, peer_key) = decode_proxy_response(protocol_type, payload)?;
        if peer_key.len() == 32 {
            self.active_key = crate::channel_rpc::derive_proxy_channel_secret_key(&self.request_key, &peer_key);
        }
        self.channel_id = channel_id;
        Ok(channel_id)
    }

    pub fn channel_id(&self) -> u32 {
        self.channel_id
    }

    pub fn key(&self) -> &[u8; 32] {
        &self.active_key
    }

    /// 与现有逐片发送路径一致，按顺序封装业务负载；保留调用方的写入节奏。
    pub fn business_packets(&self, peer_id: u8, payload: &[u8]) -> anyhow::Result<impl Iterator<Item = anyhow::Result<Vec<u8>>>> {
        anyhow::ensure!(self.channel_id != 0, "BLE 代理通道尚未开通");
        let packets = crate::channel_rpc::encode_proxy_channel_business_packets(self.channel_id, &self.active_key, payload)?;
        Ok(packets.into_iter().map(move |packet| encode_proxy_payload_packet(peer_id, &packet)))
    }

    /// 在已认证的 D2D 逻辑线路上发送代理分片，每个完整 Channel 包单独加密。
    pub fn authenticated_business_packets(
        &self,
        peer_id: u8,
        payload: &[u8],
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        use crate::wire::{
            logical_channel::encode_connected_payload_v2,
            netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            trans_packet::encode_trans_packet,
        };
        anyhow::ensure!(self.channel_id != 0 && peer_id != 0, "未就绪的 BLE 代理通道");
        crate::channel_rpc::encode_proxy_channel_business_packets(self.channel_id, &self.active_key, payload)?
            .into_iter()
            .map(|packet| {
                let encrypted = encode_connected_payload_v2(peer_id, &packet, keys)?;
                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &encrypted)
            })
            .collect()
    }

    /// 同上，但负载为已经封装好的文件流 TLV 帧。
    pub fn raw_packets(&self, peer_id: u8, payload: &[u8]) -> anyhow::Result<impl Iterator<Item = anyhow::Result<Vec<u8>>>> {
        anyhow::ensure!(self.channel_id != 0, "BLE 代理通道尚未开通");
        let packets = crate::channel_rpc::encode_proxy_channel_raw_frame_packets(self.channel_id, &self.active_key, payload)?;
        Ok(packets.into_iter().map(move |packet| encode_proxy_payload_packet(peer_id, &packet)))
    }
}

impl BleAuthentication {
    /// 仅当当前线路密钥与已完成的同账号握手或已验证快连记录一致时，才允许复用对端身份。
    pub fn verified_route_peer(
        &self,
        initial: Option<&DirectionalD2dKeys>,
        cached: Option<&crate::domain::peer::PeerIdentity>,
    ) -> Option<crate::domain::peer::PeerIdentity> {
        let keys = self.active_keys.as_ref()?;
        let matches = |candidate: &DirectionalD2dKeys| {
            candidate.inbound == keys.inbound && candidate.outbound == keys.outbound
        };
        if let Some((peer, key)) = self.completed_peer().zip(self.completed_key()) {
            if matches(&DirectionalD2dKeys::from_shared_session_key(key)) {
                return crate::domain::peer::PeerIdentity::from_authenticated(None, &peer.subject.did, None);
            }
        }
        initial.filter(|key| matches(key)).and(cached.cloned())
    }

    pub fn new(
        identity: Option<DeviceIdentity>,
        keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
    ) -> Self {
        let handshake = Self::create_handshake(identity.as_ref());
        Self {
            identity,
            handshake,
            opened: false,
            active_keys: keys.cloned(),
            peer_key_index: peer_key_index.unwrap_or(1),
        }
    }

    fn create_handshake(identity: Option<&DeviceIdentity>) -> Option<SameAccountClientHandshake> {
        identity.and_then(|id| SameAccountClientHandshake::new(id.clone(), Vec::new(), None).ok())
    }

    pub fn not_started(&self) -> bool {
        self.handshake
            .as_ref()
            .is_none_or(|hs| hs.phase() == SameAccountClientPhase::NotStarted)
    }

    pub fn has_handshake(&self) -> bool {
        self.handshake.is_some()
    }

    /// 首次投屏同步可内联认证首包，其他业务等待对端 SyncInfo 再开始。
    pub fn start_payload(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        self.handshake.as_mut().map(|hs| hs.start()).transpose()
    }

    /// 既有业务对重复 SyncInfo 的处理不同：剪贴板保持进行中的认证，其他服务允许重建。
    pub fn start_from_sync(&mut self, restart: bool) -> Option<LogiConnInnerFrame> {
        if restart
            && self
                .handshake
                .as_ref()
                .is_none_or(|hs| hs.phase() != SameAccountClientPhase::NotStarted)
        {
            self.handshake = Self::create_handshake(self.identity.as_ref());
            self.opened = false;
        }
        if !self.not_started() {
            return None;
        }
        self.start_payload()
            .ok()
            .flatten()
            .map(|data| auth_handshake_inner_frame(AuthHandshakeFrame { key_index: 1, data }))
    }

    pub fn receive(&mut self, auth: &AuthHandshakeFrame) -> Option<LogiConnInnerFrame> {
        let reply = self.handshake.as_mut()?.handle_server_payload(&auth.data).ok()?;
        // 只有成功推进握手的帧才能修改索引，完成后的迟到帧不得覆盖已验证结果。
        if auth.key_index != 0 {
            self.peer_key_index = auth.key_index;
        }
        Some(auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.peer_key_index,
            data: reply?,
        }))
    }

    /// 处理一个认证续包并构造同一路由的明文应答。业务决定写入失败时是否终止。
    /// 不在此安装协商密钥；调用方须先发送认证完成后的业务请求。
    pub fn receive_reply_packet(
        &mut self,
        auth: &AuthHandshakeFrame,
        route: (u8, u8, u32),
    ) -> Option<Vec<u8>> {
        let reply = self.receive(auth)?;
        encode_logical_packet(route.0, route.1, route.2, &reply, None).ok()
    }

    /// 从对端无密钥 SyncInfo 开始证书认证；是否重启进行中的认证由具体线路决定。
    pub fn start_from_sync_packet(
        &mut self,
        restart: bool,
        route: (u8, u8, u32),
    ) -> Option<Vec<u8>> {
        let first = self.start_from_sync(restart)?;
        encode_logical_packet(route.0, route.1, route.2, &first, None).ok()
    }

    /// 完整握手后只在首次业务请求写入前返回密钥。持久化与身份校验仍可读取 completed_key。
    pub fn pending_open_key(&self) -> Option<[u8; 32]> {
        self.completed_key().filter(|_| !self.opened)
    }

    pub fn completed_key(&self) -> Option<[u8; 32]> {
        let hs = self.handshake.as_ref()?;
        if hs.phase() == SameAccountClientPhase::Complete {
            hs.session_key().copied()
        } else {
            None
        }
    }

    /// 仅返回已完成同账号证书认证的对端，不返回中途交换的展示属性。
    pub fn completed_peer(&self) -> Option<&crate::identity::x509::VerifiedXiaomiPeer> {
        self.handshake.as_ref()?.peer()
    }

    /// 认证完成且对端密钥索引非零时返回持久化所需的完整信任材料；
    /// `local_key_index` 与本机 `AuthHandshakeFrame` 写入的 `key_index = 1` 对齐。
    pub fn completed_auth(
        &self,
    ) -> Option<(crate::identity::x509::VerifiedXiaomiPeer, [u8; 32], u32, u32)> {
        let session_key = self.completed_key()?;
        let peer = self.completed_peer()?.clone();
        if self.peer_key_index == 0 {
            return None;
        }
        Some((peer, session_key, 1, self.peer_key_index))
    }

    /// 生成初始 `SyncInfo`：快连材料完整时加密携带业务请求，否则生成内联 `DeviceAuth` 首包的 `device_key = 0` 帧。
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_initial_sync_info(
        &mut self,
        timeout: u32,
        trust_level: u32,
        service_name: String,
        request_bytes: &[u8],
        keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_credential: Option<&(String, Vec<u8>)>,
    ) -> anyhow::Result<Option<LogiConnSyncInfoFrame>> {
        if let Some(quick) = optional_encrypted_sync_info(
            timeout,
            trust_level,
            service_name.clone(),
            request_bytes,
            keys,
            peer_key_index,
            local_credential,
        )? {
            return Ok(Some(quick));
        }
        let account_uid = local_credential
            .map(|(uid, _)| uid.clone())
            .or_else(|| self.identity.as_ref().map(|id| id.uid.clone()));
        let Some(uid) = account_uid.filter(|uid| !uid.is_empty()) else {
            return Ok(None);
        };
        self.initial_auth_sync_info(timeout, trust_level, service_name, &uid)
    }

    /// 统一处理对端 `SyncInfo`：含内嵌 `AuthHandshake` 时推进握手；`device_key == 0` 且处于未开始
    /// （或允许在已完成后对子路由重启）时发出认证首包；进行中的内联握手绝不重建。
    pub fn handle_sync_info_packet(
        &mut self,
        sync_info: &LogiConnSyncInfoFrame,
        allow_restart_after_complete: bool,
        route: (u8, u8, u32),
    ) -> Option<Vec<u8>> {
        if let Ok(Some(embedded)) = crate::wire::netbus_frame::decode_sync_info_embedded_frame(sync_info) {
            if let Some(crate::wire::netbus_frame::logi_conn_inner_frame::Frame::AuthHandshake(auth)) =
                embedded.frame
            {
                return self.receive_reply_packet(&auth, route);
            }
        }
        if sync_info.device_key == 0 {
            let restart = allow_restart_after_complete && self.completed_key().is_some();
            if self.not_started() || restart {
                return self.start_from_sync_packet(restart, route);
            }
        }
        None
    }

    /// 某些 BLE 线路需在初始 SyncInfo 的私有数据内携带首个证书认证包，而不是等待对端触发认证。
    /// 返回 None 表示没有本机认证上下文；是否选择该兼容引导方式由调用方决定。
    pub fn initial_auth_sync_info(&mut self, timeout: u32, trust_level: u32, service: String, account_uid: &str)
        -> anyhow::Result<Option<LogiConnSyncInfoFrame>> {
        let Some(auth) = self.start_payload()? else { return Ok(None); };
        let field8_unknown = crate::wire::netbus_frame::encode_logi_conn_inner_frame(&auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 1, data: auth,
        }))?;
        Ok(Some(LogiConnSyncInfoFrame { timeout, trust_level, device_key: 0, service_name: service,
            uid_feature: UidFeatureInfo::for_account_uid(account_uid).ok(), encrypted_cred: Vec::new(),
            field7_unknown: 0, field8_unknown }))
    }
}

/// 旧中心角色允许没有完整快连材料时由对端发起证书认证；不生成半有效的加密 SyncInfo。
#[allow(clippy::too_many_arguments)]
pub fn optional_encrypted_sync_info(timeout: u32, trust_level: u32, service_name: String, request: &[u8],
    keys: Option<&DirectionalD2dKeys>, peer_key_index: Option<u32>, local_credential: Option<&(String, Vec<u8>)>,
) -> anyhow::Result<Option<LogiConnSyncInfoFrame>> {
    match (keys, peer_key_index, local_credential) {
        (Some(keys), Some(index), Some((uid, credential))) => Ok(Some(encrypted_sync_info(
            timeout, trust_level, service_name, index, keys, uid, credential, request,
        )?)),
        _ => Ok(None),
    }
}

/// 已有业务在设备信息交换之前使用的 BLE 物理引导封装。只提供线路字节，
/// 不管理业务握手超时，也不将物理应答视为业务认证成功。
pub struct BlePhysicalBootstrap {
    request: PhysConnSyncDeviceInfoRequestFrame,
    uid_feature: Vec<u8>,
}

impl BlePhysicalBootstrap {
    pub fn new(device_id: String, device_name: &str, account_uid: Option<&str>, private_data: Vec<u8>,
        include_p2p: bool, wifi_capabilities: u32) -> Self {
        let uid = account_uid.filter(|uid| !uid.is_empty());
        let uid_hash_hex = uid.map(|uid| hex::encode_upper(crate::identity::profile::account_hash_for_uid(uid))).unwrap_or_default();
        let uid_feature = uid.and_then(|uid| UidFeatureInfo::for_account_uid(uid).ok())
            .map(|feature| feature.encode_to_vec()).unwrap_or_default();
        Self { request: physical_sync_request(device_id, device_name, uid_hash_hex, private_data, include_p2p, wifi_capabilities), uid_feature }
    }

    /// 认证业务的物理同步和后续更新使用同一证书设备类型。旧无证书入口保留电脑声明。
    pub fn with_identity(mut self, identity: Option<&DeviceIdentity>) -> Self {
        if let (Some(info), Some(identity)) = (&mut self.request.device_info, identity) {
            info.device_type = identity.device_type;
        }
        self
    }

    pub fn sync_packet(self) -> anyhow::Result<Vec<u8>> {
        use crate::wire::{netbus_frame::{build_miconnect_physical_sync_request, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL}, trans_packet::encode_trans_packet};
        let frame = build_miconnect_physical_sync_request(1, self.request)?;
        encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &frame)
    }

    /// 复用相同物理设备属性生成 UpdateDeviceInfo；需要此额外通知的线路由调用方选择发送时机。
    pub fn device_update_packet(&self) -> anyhow::Result<Option<Vec<u8>>> {
        use crate::wire::{netbus_frame::{MiConnectFrame, MiConnectVersion, V0Frame, PhysConnFrame,
            PhysConnFrameType, phys_conn_frame, PhysConnUpdateDeviceInfoFrame, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL}, trans_packet::encode_trans_packet};
        // 线路规范要求 UpdateDeviceInfo 的账号扩展非空；没有账号时仅保留初始物理同步。
        if self.uid_feature.is_empty() { return Ok(None); }
        let Some(device_info) = self.request.device_info.clone() else { return Ok(None); };
        let frame = MiConnectFrame { version: MiConnectVersion::V0 as i32, frame_v0: Some(V0Frame {
            logi_conn_frames: Vec::new(), phys_conn_frame: Some(PhysConnFrame {
                phys_conn_id: 1, frame_type: PhysConnFrameType::UpdateDeviceInfo as i32,
                frame: Some(phys_conn_frame::Frame::UpdateDeviceInfo(PhysConnUpdateDeviceInfoFrame {
                    device_info: Some(device_info), field3_unknown: self.uid_feature.clone(),
                })),
            }),
        }) };
        Ok(Some(encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &frame.encode_to_vec())?))
    }
}

pub fn physical_sync_request(
    device_id: String,
    device_name: &str,
    uid_hash_hex: String,
    conn_private_data: Vec<u8>,
    include_p2p: bool,
    wifi_capabilities: u32,
) -> PhysConnSyncDeviceInfoRequestFrame {
    let media = if include_p2p {
        &[2, 128, 32][..]
    } else {
        &[2, 128][..]
    };
    PhysConnSyncDeviceInfoRequestFrame {
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        device_info: Some(DeviceInfo {
            field1_unknown: 0,
            device_id,
            has_temp_device_id: !uid_hash_hex.is_empty(),
            temp_device_id: uid_hash_hex,
            device_type: crate::identity::cert_enrol::XIAOMI_DEVICE_TYPE_PC,
            device_name: device_name.to_owned(),
            field7_unknown: 0,
            field8_unknown: String::new(),
            group_id: 0,
            wifi_capabilities: Some(WifiCapabilites {
                value: wifi_capabilities,
            }),
            field11_unknown: None,
            field12_unknown: None,
            field13_unknown: 0,
            field14_unknown: 0,
            field15_unknown: String::new(),
            field16_unknown: String::new(),
        }),
        local_medium_type: 2,
        conn_private_data,
        request_medium_group: 2,
        network_infos: media
            .iter()
            .map(|&medium_type| NetworkInfo {
                medium_type,
                state: 0,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            })
            .collect(),
        ext_options: Some(PhysConnExtOptions {
            exclusive_conn: Some(OptionalBool { value: false }),
        }),
    }
}

pub fn encrypted_sync_info(
    timeout: u32,
    trust_level: u32,
    service_name: String,
    key_idx: u32,
    keys: &DirectionalD2dKeys,
    account_uid: &str,
    credential: &[u8],
    request: &[u8],
) -> anyhow::Result<LogiConnSyncInfoFrame> {
    Ok(LogiConnSyncInfoFrame {
        timeout,
        trust_level,
        device_key: key_idx,
        service_name,
        uid_feature: UidFeatureInfo::for_account_uid(account_uid).ok(),
        encrypted_cred: keys.seal_outbound(credential)?,
        field7_unknown: 0,
        field8_unknown: keys.seal_outbound(request)?,
    })
}

/// 不同线路封装的兼容解包顺序，由调用方根据协商协议选择。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BlePayloadMode {
    LegacyInitial,
    Channel,
    RawCompatible,
}

impl BlePayloadMode {
    pub fn unwrap(self, raw: &[u8]) -> &[u8] {
        if self != Self::LegacyInitial {
            if let Ok(packet) = decode_trans_packet(raw) {
                return packet.payload;
            }
        }
        if raw.len() >= 4 && (raw[1] == 0x04 || raw[0] == 0x09 || raw[0] == 0x11) {
            return &raw[4..];
        }
        if self == Self::RawCompatible {
            raw
        } else {
            crate::channel_rpc::unwrap_packet_bytes(raw).unwrap_or(raw)
        }
    }

    pub fn connected_payload<'a>(
        self,
        payload: &'a [u8],
        keys: Option<&DirectionalD2dKeys>,
    ) -> Cow<'a, [u8]> {
        self.connected_payload_with_route(payload, keys).1
    }

    /// 仅当 D2D 解密且认证成功时返回逻辑目的地址。明文兼容包和无法解包的数据仍可供
    /// 其他协议分派，但目的地址为 None，不能据此推进需要认证的业务。
    pub fn connected_payload_with_route<'a>(
        self,
        payload: &'a [u8],
        keys: Option<&DirectionalD2dKeys>,
    ) -> (Option<u8>, Cow<'a, [u8]>) {
        if let Ok((_dest, false, user_data)) = decode_phys_reuse_payload_v2(payload) {
            return (None, Cow::Borrowed(user_data));
        }
        if let Some(keys) = keys {
            let decoded = decode_connected_raw_payload_v2(payload, keys).or_else(|err| {
                if self == Self::RawCompatible {
                    decode_connected_payload(payload, keys)
                } else {
                    Err(err)
                }
            });
            if let Ok((dest, plaintext)) = decoded {
                return (Some(dest), Cow::Owned(plaintext));
            }
        }
        (None, Cow::Borrowed(payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::BleAddress;

    #[test]
    fn business_request_keeps_explicit_policy_and_fixed_wire_fields() {
        let request = business_request(true, "fixture.service".into(), vec![1, 2], 0x30, 15_000, 32);
        assert!(request.further_confirm);
        assert_eq!(request.service_name, "fixture.service");
        assert_eq!(request.private_data, vec![1, 2]);
        assert_eq!((request.trust_level, request.timeout, request.request_conn_type), (0x30, 15_000, 32));
        assert!(request.field7_enabled);
        assert!(request.options.is_empty());
    }

    #[test]
    fn logical_packet_preserves_frame_route_and_transport_layer() {
        use crate::wire::{
            netbus_frame::{
                decode_miconnect_frame, request_inner_frame, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            },
            logical_channel::decode_protocol_logical_frame,
        };
        let inner = request_inner_frame(business_request(false, "fixture.service".into(), vec![1, 2], 0x10, 10_000, 2));
        let encoded = encode_logical_packet(2, 3, 1234, &inner, None).unwrap();
        let transport = decode_trans_packet(&encoded).unwrap();
        assert_eq!(transport.data_type, TRANS_DATA_TYPE_LOGICAL_PROTOCOL);
        let outer = decode_miconnect_frame(transport.payload).unwrap();
        let routes = outer.frame_v0.unwrap().logi_conn_frames;
        assert_eq!(routes.len(), 1);
        let route = &routes[0];
        assert_eq!((route.local_id, route.remote_id, route.logi_conn_id), (2, 3, 1234));
        assert_eq!(decode_protocol_logical_frame(route, None).unwrap(), inner);
    }

    #[test]
    fn authenticated_proxy_packets_bind_the_logical_destination_and_client_channel() {
        use crate::channel_rpc::{
            decode_channel_protocol, ChannelRpcClient, DecodedChannelProtocol,
            ResponseOfCreateProxyChannel, CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
        };
        let client = ChannelRpcClient::new();
        let mut old = client.clone();
        old.client_channel_id += 1;
        let reply = ResponseOfCreateProxyChannel {
            client_channel_id: client.client_channel_id(),
            server_channel_id: client.client_channel_id(),
            status: 0,
            user_security_key: vec![3; 32],
        }.encode_to_vec();
        let open = DecodedChannelProtocol {
            protocol_type: CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
            payload: &reply,
        };
        assert!(client.matches_proxy_destination(&open));
        assert!(!old.matches_proxy_destination(&open));
        let mut proxy = BleProxyChannel::new(client.user_security_key());
        proxy.accept_response(open.protocol_type, open.payload).unwrap();
        let keys = DirectionalD2dKeys::from_shared_session_key([7; 32]);
        let packets = proxy.authenticated_business_packets(2, &[1; 1400], &keys).unwrap();
        assert_eq!(packets.len(), 2);
        for packet in packets {
            let transport = decode_trans_packet(&packet).unwrap();
            let mode = BlePayloadMode::Channel;
            let (dest, decrypted) = mode.connected_payload_with_route(transport.payload, Some(&keys));
            assert_eq!(dest, Some(2));
            let frame = decode_channel_protocol(&decrypted).unwrap();
            assert!(client.matches_proxy_destination(&frame));
            assert!(!old.matches_proxy_destination(&frame));
            let mut damaged = transport.payload.to_vec();
            *damaged.last_mut().unwrap() ^= 1;
            assert_eq!(mode.connected_payload_with_route(&damaged, Some(&keys)).0, None);
            let plain = encode_proxy_payload_packet(2, &decrypted).unwrap();
            let payload = decode_trans_packet(&plain).unwrap().payload;
            assert_eq!(mode.connected_payload_with_route(payload, Some(&keys)).0, None);
        }
    }

    #[test]
    fn proxy_transport_preserves_unencrypted_reuse_envelope() {
        use crate::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
        let encoded = encode_proxy_payload_packet(2, b"fixture").unwrap();
        let transport = decode_trans_packet(&encoded).unwrap();
        assert_eq!(transport.data_type, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2);
        assert_eq!(decode_phys_reuse_payload_v2(transport.payload).unwrap(), (2, false, b"fixture".as_slice()));
    }

    #[test]
    fn reciprocal_sync_starts_authentication_on_the_same_plaintext_route() {
        use crate::wire::{
            logical_channel::decode_protocol_logical_frame,
            netbus_frame::{decode_miconnect_frame, logi_conn_inner_frame},
        };
        let (_, identity) = crate::identity::cert_enrol::local_test_identity::TestAuthority::new().identity("fixture-account");
        let mut auth = BleAuthentication::new(Some(identity), None, None);
        let first = auth.start_from_sync_packet(false, (2, 3, 1234)).unwrap();
        let transport = decode_trans_packet(&first).unwrap();
        let frame = decode_miconnect_frame(transport.payload).unwrap();
        let route = &frame.frame_v0.unwrap().logi_conn_frames[0];
        assert_eq!((route.local_id, route.remote_id, route.logi_conn_id), (2, 3, 1234));
        assert!(!route.encrypt);
        assert!(matches!(
            decode_protocol_logical_frame(route, None).unwrap().frame,
            Some(logi_conn_inner_frame::Frame::AuthHandshake(reply)) if reply.key_index == 1 && !reply.data.is_empty()
        ));
        assert!(auth.start_from_sync_packet(false, (2, 3, 1234)).is_none());
        assert!(auth.start_from_sync_packet(true, (2, 3, 1234)).is_some());
        assert!(auth.completed_key().is_none());
        assert!(auth.active_keys.is_none());
    }

    #[test]
    fn physical_bootstrap_preserves_device_fields_and_account_feature() {
        use crate::wire::netbus_frame::{decode_miconnect_frame, phys_conn_frame, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL};
        let account = "fixture-account";
        let bootstrap = BlePhysicalBootstrap::new("1234ABCD".into(), "测试设备", Some(account), vec![1, 2], true, 0x31);
        let update = bootstrap.device_update_packet().unwrap().unwrap();
        let sync = bootstrap.sync_packet().unwrap();
        let read_physical = |packet: &[u8]| {
            let packet = decode_trans_packet(packet).unwrap();
            assert_eq!(packet.data_type, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL);
            decode_miconnect_frame(packet.payload).unwrap().frame_v0.unwrap().phys_conn_frame.unwrap()
        };
        let Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(sync)) = read_physical(&sync).frame else { panic!("缺少物理同步请求"); };
        let Some(phys_conn_frame::Frame::UpdateDeviceInfo(update)) = read_physical(&update).frame else { panic!("缺少设备信息更新"); };
        assert!(sync.device_info == update.device_info);
        assert_eq!(sync.conn_private_data, vec![1, 2]);
        assert_eq!(sync.network_infos.into_iter().map(|network| network.medium_type).collect::<Vec<_>>(), [2, 128, 32]);
        assert_eq!(sync.device_info.unwrap().temp_device_id, hex::encode_upper(crate::identity::profile::account_hash_for_uid(account)));
        assert!(UidFeatureInfo::decode(update.field3_unknown.as_slice()).unwrap().matches_account_uid(account));
        let bootstrap = BlePhysicalBootstrap::new("1234ABCD".into(), "测试设备", None, vec![], false, 0);
        assert!(bootstrap.device_update_packet().unwrap().is_none());
    }

    #[test]
    fn optional_quick_and_inline_certificate_bootstrap_keep_distinct_shapes() {
        use crate::wire::netbus_frame::{decode_logi_conn_inner_frame, encode_logi_conn_inner_frame, logi_conn_inner_frame::Frame};
        let request = encode_logi_conn_inner_frame(&message_center_request(false)).unwrap();
        let key = DirectionalD2dKeys::from_shared_session_key([7; 32]);
        let credential = ("fixture-account".into(), b"fixture-credential".to_vec());
        assert!(optional_encrypted_sync_info(10_000, 0x10, "00150323".into(), &request, Some(&key), None, Some(&credential)).unwrap().is_none());
        let quick = optional_encrypted_sync_info(15_000, 0x30, "fixture.service".into(), &request, Some(&key), Some(13), Some(&credential)).unwrap().unwrap();
        assert_eq!((quick.timeout, quick.trust_level, quick.device_key), (15_000, 0x30, 13));
        assert_eq!(quick.service_name, "fixture.service");
        assert_eq!(key.open_inbound(&quick.encrypted_cred).unwrap(), credential.1);
        assert_eq!(key.open_inbound(&quick.field8_unknown).unwrap(), request);
        let mut absent = BleAuthentication::new(None, None, None);
        assert!(absent.initial_auth_sync_info(20_000, 0x10, "00150323".into(), &credential.0).unwrap().is_none());
        let (_, identity) = crate::identity::cert_enrol::local_test_identity::TestAuthority::new().identity(&credential.0);
        let mut auth = BleAuthentication::new(Some(identity), None, None);
        let inline = auth.initial_auth_sync_info(20_000, 0x10, "00150323".into(), &credential.0).unwrap().unwrap();
        assert_eq!((inline.timeout, inline.trust_level, inline.device_key), (20_000, 0x10, 0));
        assert!(inline.encrypted_cred.is_empty());
        assert!(matches!(decode_logi_conn_inner_frame(&inline.field8_unknown).unwrap().frame, Some(Frame::AuthHandshake(auth)) if auth.key_index == 1 && !auth.data.is_empty()));
        assert!(auth.completed_peer().is_none());
    }

    #[test]
    fn medium_list_preserves_service_policy() {
        for (p2p, expected) in [(false, vec![2, 128]), (true, vec![2, 128, 32])] {
            let request = physical_sync_request(
                "1234ABCD".into(),
                "测试电脑",
                String::new(),
                vec![1, 2],
                p2p,
                crate::wire::netbus_frame::WIFI_CAPABILITIES_BASE,
            );
            assert_eq!(request.local_medium_type, 2);
            assert_eq!(
                request
                    .network_infos
                    .iter()
                    .map(|n| n.medium_type)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(request.device_info.unwrap().device_type, 4);
            assert_eq!(request.conn_private_data, vec![1, 2]);
        }
    }

    #[tokio::test]
    async fn cold_peer_initial_sync_info_completes_same_account_auth_and_records_key() {
        use crate::auth::chain::SameAccountServerHandshake;
        use crate::identity::cert_enrol::local_test_identity::TestAuthority;
        use crate::wire::netbus_frame::{decode_miconnect_frame, logi_conn_inner_frame::Frame};

        let authority = TestAuthority::new();
        let (_, client_id) = authority.identity("fixture-account");
        let (_, server_id) = authority.identity("fixture-account");
        let mut client = BleAuthentication::new(Some(client_id.clone()), None, None);
        let initial = client
            .prepare_initial_sync_info(
                10_000,
                0x10,
                "fixture.service".into(),
                b"fixture-req",
                None,
                None,
                None,
            )
            .unwrap()
            .expect("冷设备应生成内联认证 SyncInfo");
        assert_eq!(initial.device_key, 0);
        assert!(!client.not_started());
        assert!(client.completed_auth().is_none());

        // 对端回传无内嵌载荷的 SyncInfo(device_key=0) 时，进行中的内联握手不得被重置。
        let plain_sync = LogiConnSyncInfoFrame {
            device_key: 0,
            service_name: "fixture.service".into(),
            ..Default::default()
        };
        assert!(client.handle_sync_info_packet(&plain_sync, true, (1, 2, 100)).is_none());
        assert!(!client.not_started());

        // 服务端消费内联 ClientNotify 完成完整 SameAccount 握手。
        let mut server = SameAccountServerHandshake::new(server_id, Vec::new(), None).unwrap();
        let embedded = crate::wire::netbus_frame::decode_sync_info_embedded_frame(&initial)
            .unwrap()
            .unwrap();
        let Some(Frame::AuthHandshake(client_notify)) = embedded.frame else {
            panic!("缺少内联 AuthHandshake");
        };
        let s1 = server.handle_client_payload(&client_notify.data).unwrap();
        let reply1 = client
            .handle_sync_info_packet(
                &LogiConnSyncInfoFrame {
                    device_key: 0,
                    field8_unknown: crate::wire::netbus_frame::encode_logi_conn_inner_frame(
                        &auth_handshake_inner_frame(AuthHandshakeFrame { key_index: 99, data: s1 }),
                    )
                    .unwrap(),
                    ..Default::default()
                },
                false,
                (1, 2, 100),
            )
            .unwrap();
        let m2 = decode_miconnect_frame(decode_trans_packet(&reply1).unwrap().payload)
            .unwrap()
            .frame_v0
            .unwrap()
            .logi_conn_frames
            .remove(0);
        let Some(Frame::AuthHandshake(c2)) = crate::wire::netbus_frame::decode_logi_conn_inner_frame(&m2.data).unwrap().frame else {
            panic!("缺少 ClientFinished");
        };
        let s2 = server.handle_client_payload(&c2.data).unwrap();
        assert!(client
            .receive(&AuthHandshakeFrame {
                key_index: 99,
                data: s2
            })
            .is_none());

        let (peer, key, local_idx, peer_idx) = client.completed_auth().expect("握手完成后应产出完整认证结果");
        assert_eq!(peer.subject.did, client.completed_peer().unwrap().subject.did);
        assert_eq!((local_idx, peer_idx), (1, 99));
        assert_eq!(key, *server.session_key().unwrap());
        assert_eq!(client.pending_open_key(), Some(key));
        let route = (1, 2, 100);
        let request = message_center_request(true);
        use crate::driver_api::GattConnector;
        let connector = Arc::new(super::lifecycle_tests::FixtureConnector::default());
        let endpoint = connector
            .endpoint_for_address(BleAddress([2, 0, 0, 0, 0, 1]))
            .unwrap();
        let manager = BleSessionManager::new(connector);
        let gatt = manager.connect_endpoint(endpoint, &|| true).await.unwrap();
        manager.request_stop();
        assert!(client.open_authenticated(&gatt, route, &request).await.is_err());
        assert!(client.active_keys.is_none());
        assert_eq!(client.pending_open_key(), Some(key));
        let connector = Arc::new(super::lifecycle_tests::FixtureConnector::default());
        let endpoint = connector
            .endpoint_for_address(BleAddress([2, 0, 0, 0, 0, 1]))
            .unwrap();
        let manager = BleSessionManager::new(connector);
        let gatt = manager.connect_endpoint(endpoint, &|| true).await.unwrap();
        client.open_authenticated(&gatt, route, &request).await.unwrap();
        assert!(client.pending_open_key().is_none());
        assert!(client.open_authenticated(&gatt, route, &request).await.is_err());
        assert!(client.receive(&AuthHandshakeFrame { key_index: 11, data: vec![1] }).is_none());
        assert_eq!(client.peer_key_index, 99);
        assert_eq!(client.verified_route_peer(None, None).unwrap().cert_did, peer.subject.did);

        // 完成后的子路由 SyncInfo(device_key=0) 仅在 allow_restart_after_complete=true 时允许重开。
        assert!(client.handle_sync_info_packet(&plain_sync, false, (2, 3, 101)).is_none());
        assert!(client.handle_sync_info_packet(&plain_sync, true, (2, 3, 101)).is_some());
    }
}
