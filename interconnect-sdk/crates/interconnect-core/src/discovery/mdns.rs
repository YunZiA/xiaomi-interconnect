//! 小米 Lyra mDNS 设备发现与本机认证身份广播。
//!
//! 当前 HyperOS 设备广播 `_lyra-mdns._udp.local.` 记录。SRV 记录中的端口为 UDP 发现端口，
//! **并非** TCP NetBus 或剪贴板端点；TXT `AppData` 载荷中包含紧凑的 `wifi_lan1` 链路地址 TLV，
//! 其端口才是对端的 KCP 服务端端口。本模块解析该候选端点，但绝不将其视为已认证或已连接通道，
//! 也绝不广播伪造的小米身份。
//!
//! 设备只有走完独立的小米身份、信任、Networking 与 MessageCenter 层之后才具备剪贴板同步能力；
//! 在此之前，发现结果明确标记为 `observed` / `not_connected`。仅当调用方提供已申请证书的
//! 小米身份及匹配的持久化原始 DeviceId 时才允许对外广播。小米原生 `GetShortDeviceIdHashInt()`
//! 取 `SHA-256(raw DeviceId)` 的前四字节；若对证书 DID 再次哈希会广播出另一个设备 ID，
//! 导致快速连接 D2D 上下文查找失败。本模块绝不凭空生成或复制对端身份。

use anyhow::{bail, Context};
use base64::Engine;
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use crate::util::lock_policy::{CacheMutex, CriticalMutex};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use crate::host_api::HostAdapter;

mod observations;

pub const LYRA_SERVICE: &str = "_lyra-mdns._udp.local.";

/// 小米在 SRV 记录中固定广播 5353，而将实际的动态 KCP 监听端口放在 AppData `wifi_lan1` TLV 中。
pub const LYRA_MDNS_SRV_PORT: u16 = 5353;
pub const LYRA_MEDIUM_TYPE_WIFI_LAN: u32 = 256;
/// 写入 Lyra AppData 的固定入站 KCP 监听端口。手机端会缓存广播过的链路地址，
/// 并在对端监听重启后持续重试旧端口；使用固定端口可让其缓存收敛。
pub const FIXED_INBOUND_KCP_PORT: u16 = 52117;
pub const LYRA_MESSAGE_CENTER_TYPE_FLAG: u8 = 0x23;
pub const LYRA_PC_DEVICE_TYPE: u8 = 0x04;

/// BLE 发现条目无新观测后的保留窗口（毫秒），避免息屏降频广播导致条目过早过期闪烁。
const BLE_DISCOVERY_RETENTION_MS: i64 = 120_000;
const LYRA_MAX_DEVICE_ID_BYTES: usize = 512;
const LYRA_MAX_DEVICE_NAME_BYTES: usize = 64;
const LYRA_COMMON_FLAGS_HIGH: u8 = 0x02;
// bit 0：后跟第一个（小米账号）16-bit 账号哈希；bit 6 由小米正常网络广播路径置位。
const LYRA_COMMON_FLAGS_LOW_WITH_ACCOUNT: u8 = 0x41;
const LYRA_HEAD_EXT_TAG: u8 = 0x00;
const LYRA_HEAD_EXT_LEN: u8 = 0x05;
const LYRA_HEAD_EXT_FLAGS: [u8; 3] = [0x19, 0x2F, 0x17];
const LYRA_HEAD_EXT_TAIL: u8 = 0x03;
const LYRA_CORE_NETWORKING_TYPE_FLAG: u8 = 0x01;
const LYRA_CORE_NETWORKING_CAPABILITY: [u8; 2] = [0x01, 0x20];

/// 发现记录的 UTF-8 名称有 64 字节上限；截断只影响显示，不改变证书或设备标识。
pub(crate) fn bounded_advertisement_name(value: &str) -> String {
    let mut result = String::new();
    for character in value.trim().chars().filter(|ch| !ch.is_control()) {
        if result.len() + character.len_utf8() > LYRA_MAX_DEVICE_NAME_BYTES {
            break;
        }
        result.push(character);
    }
    if result.is_empty() { "Xiaomi Device".into() } else { result }
}

/// 单条真实小米 Lyra 广播的输入参数。`device_id` 为持久化的原始小米 DeviceId，
/// 而非写入证书的哈希/Base64 DID。因 DeviceId 与账号哈希均属身份材料，本类型刻意不实现 `Debug`。
#[derive(Clone)]
pub struct LyraAdvertisementConfig {
    pub device_id: String,
    pub device_name: String,
    pub device_type: u8,
    pub account_hash: [u8; 2],
    pub state_version: i16,
    pub kcp_port: u16,
    pub advertising_index: u8,
    /// 业务提供的已编码扩展 TLV；发现层无需识别载荷的业务结构。
    pub extensions: Vec<(u8, Vec<u8>)>,
}

impl LyraAdvertisementConfig {
    pub fn new(
        device_id: impl Into<String>,
        device_name: impl Into<String>,
        device_type: u8,
        account_hash: [u8; 2],
        state_version: i16,
        kcp_port: u16,
        advertising_index: u8,
    ) -> anyhow::Result<Self> {
        let config = Self {
            device_id: device_id.into(),
            device_name: device_name.into(),
            device_type,
            account_hash,
            state_version,
            kcp_port,
            advertising_index,
            extensions: Vec::new(),
        };
        config.validate()?;
        Ok(config)
    }

    /// 由匹配的已申请证书及持久化 Linux DeviceId 档案构造发现身份。
    /// `uid` 在本地哈希，既不会将原始 `uid` 也不会将原始 DeviceId 放入 mDNS 报文。
    ///
    /// 小米原生 `DeviceModuleImpl::UpdateDeviceId()` 计算 `SHA-256(raw DeviceId)`
    /// 并取前 4 字节作为 32 位广播设备 ID。证书 `did` 为完整摘要的 Base64，
    /// 若在此处使用 `identity.did` 会对摘要文本二次哈希，导致快速连接密钥落入不同的设备命名空间。
    pub fn from_profile_and_enrolled_identity(
        profile: &crate::identity::profile::LinuxDeviceProfile,
        identity: &crate::identity::cert_enrol::DeviceIdentity,
        device_name: impl Into<String>,
        state_version: i16,
        kcp_port: u16,
        advertising_index: u8,
    ) -> anyhow::Result<Self> {
        if identity.did != profile.device_id_hash_base64() {
            bail!("Linux Xiaomi profile does not match enrolled certificate DID");
        }
        let device_type = u8::try_from(identity.device_type).context("证书类型超出发现字段范围")?;
        Self::new(
            profile.did(),
            device_name,
            device_type,
            account_hash_for_uid(&identity.uid),
            state_version,
            kcp_port,
            advertising_index,
        )
    }

    pub fn short_device_id(&self) -> [u8; 4] {
        let digest = Sha256::digest(self.device_id.as_bytes());
        [digest[0], digest[1], digest[2], digest[3]]
    }

    pub fn short_device_id_hex(&self) -> String {
        hex::encode_upper(self.short_device_id())
    }

    fn validate(&self) -> anyhow::Result<()> {
        let did = self.device_id.trim();
        if did.is_empty()
            || did.len() > LYRA_MAX_DEVICE_ID_BYTES
            || did.chars().any(char::is_control)
        {
            bail!("invalid Xiaomi DID for Lyra advertising");
        }
        let name = self.device_name.trim();
        if name.is_empty()
            || name.len() > LYRA_MAX_DEVICE_NAME_BYTES
            || name.chars().any(char::is_control)
        {
            bail!("invalid device name for Lyra advertising");
        }
        if self.device_type == 0 {
            bail!("Lyra device type must not be zero");
        }
        if self.kcp_port == 0 {
            bail!("Lyra KCP port must not be zero");
        }
        Ok(())
    }
}

/// 小米 Lyra 在 mDNS AppData 中暴露账号 UID 的前两个 SHA-256 字节。
/// 此字段仅作发现阶段预过滤，刻意不作为信任凭据，因为短哈希存在碰撞与伪造风险。
pub use crate::identity::profile::account_hash_for_uid;

/// 已注册的 mDNS 服务。Drop 时自动注销记录并停止守护线程，防止继续广播过期的 KCP 端口。
pub struct ContinuityAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
    active: bool,
}

impl ContinuityAdvertiser {
    pub fn register(config: &LyraAdvertisementConfig, host: &dyn HostAdapter) -> anyhow::Result<Self> {
        let service = build_lyra_service_info(config, host)?;
        let daemon = ServiceDaemon::new().context("create Lyra mDNS daemon")?;
        exclude_proxy_interfaces(&daemon, host);

        let fullname = service.get_fullname().to_string();
        daemon
            .register(service)
            .context("register Lyra mDNS service")?;

        Ok(Self {
            daemon,
            fullname,
            active: true,
        })
    }

    pub fn update(&mut self, config: &LyraAdvertisementConfig, host: &dyn HostAdapter) -> anyhow::Result<()> {
        let service = build_lyra_service_info(config, host)?;
        let fullname = service.get_fullname().to_string();
        self.daemon
            .register(service)
            .context("update Lyra mDNS service")?;
        self.fullname = fullname;
        self.active = true;
        Ok(())
    }

    fn unregister(&mut self) {
        if self.active {
            // 等待后台 mDNS 线程实际刷出 TTL=0 的 Goodbye 报文后再关闭，避免进程退出时竞态丢失。
            if let Ok(receiver) = self.daemon.unregister(&self.fullname) {
                let _ = receiver.recv_timeout(std::time::Duration::from_millis(250));
            }
            if let Ok(receiver) = self.daemon.shutdown() {
                let _ = receiver.recv_timeout(std::time::Duration::from_millis(250));
            }
            self.active = false;
        }
    }
}

impl Drop for ContinuityAdvertiser {
    fn drop(&mut self) {
        self.unregister();
    }
}

pub use crate::domain::discovery::{DiscoveryProtocol, TrustState, ConnectionState, DiscoveredDevice as DiscoveredXiaomiDevice};

impl DiscoveredXiaomiDevice {
    pub fn matches_account_hash(&self, expected: [u8; 2]) -> bool {
        self.account_hash == Some(expected)
    }

    /// 返回该设备的规范类型分类。
    pub fn device_kind(&self) -> crate::device_type::DeviceKind {
        crate::device_type::DeviceKind::from_label(&self.device_type)
    }

    /// 返回桌面端面向该设备类型开放的业务能力集合。
    pub fn capabilities(&self) -> crate::device_type::DeviceCapabilities {
        self.device_kind().capabilities()
    }

    /// 小米手机、平板与电脑/Mac 支持当前桌面端的后台 WLAN 自动互联会话；不限制设备发现和手动业务。
    pub fn supports_automatic_session(&self) -> bool {
        self.capabilities().automatic_session
    }

    /// 将 mDNS A/AAAA 地址与 AppData 携带的动态 KCP 端口组合为候选套接字地址；
    /// 返回地址并不代表已建立信任或连通性。
    pub fn kcp_socket_addresses(&self) -> Vec<SocketAddr> {
        let Some(port) = self.kcp_port else {
            return Vec::new();
        };
        self.ip_addresses
            .iter()
            .filter_map(|value| match value.parse::<IpAddr>().ok()? {
                IpAddr::V4(v4) => Some(SocketAddr::new(IpAddr::V4(v4), port)),
                IpAddr::V6(_) => None,
            })
            .collect()
    }

    pub fn has_wlan(&self) -> bool {
        self.kcp_port.is_some() || !self.ip_addresses.is_empty()
    }

    pub fn has_ble(&self) -> bool {
        use crate::wire::ble_constants::medium_type::BLE;
        self.protocol == DiscoveryProtocol::XiaomiBle
            || self.medium_type.is_some_and(|medium| medium == BLE || medium == LYRA_MEDIUM_TYPE_WIFI_LAN | BLE)
    }

    pub fn from_ble_advertisement(
        adv: &crate::ble_proto::XiaomiBleAdvertisement,
    ) -> Option<Self> {
        let id_hex = adv
            .id_hash
            .as_ref()
            .map(hex::encode_upper)
            .unwrap_or_else(|| adv.address.to_string().replace(':', "").to_uppercase());
        let fallback_name = format!("Xiaomi Device ({id_hex})");

        let dev_type_str = lyra_device_type_label(adv.device_type.unwrap_or(0));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        let display_name = adv.name.clone().unwrap_or(fallback_name);

        Some(Self {
            device_id: id_hex.clone(),
            account_hash: adv.uid_hash,
            device_name: display_name,
            name_source: "ble_advertisement".to_string(),
            device_type: dev_type_str,
            model_name: String::new(),
            market_name: String::new(),
            ip_addresses: Vec::new(),
            hostname: format!("{id_hex}.ble.local."),
            discovery_port: 0,
            kcp_port: None,
            kcp_endpoint_source: None,
            service_type: "_xiaomi-ble._ble.local.".to_string(),
            service_fullname: format!("{id_hex}._xiaomi-ble._ble.local."),
            protocol: DiscoveryProtocol::XiaomiBle,
            transport: "ble".to_string(),
            medium_type: Some(crate::wire::ble_constants::medium_type::BLE),
            wifi_channel: None,
            advertised_at_ms: None,
            observed_at_ms: now,
            app_data_len: Some(adv.raw_data.len()),
            app_data_sha256: None,
            trust_state: TrustState::Unknown,
            connection_state: ConnectionState::NotConnected,
            sync_capable: false,
        })
    }
}

/// 当前后台 WLAN 自动互联会话支持的原生设备类型（手机、平板与电脑/Mac）。
pub fn supports_automatic_session_type(device_type: u32) -> bool {
    crate::device_type::supports_automatic_session_type(device_type)
}

/// 当前 BLE GATT 主动业务会话与轮询支持的原生设备类型（仅小米手机与小米平板）。
pub fn supports_ble_automatic_session_type(device_type: u32) -> bool {
    crate::device_type::supports_ble_automatic_session_type(device_type)
}

const LYRA_APP_DATA_FIXED_HEADER_LEN: usize = 16;
const LYRA_APP_DATA_FORMAT_VERSION: u8 = 0x02;
const LYRA_APP_DATA_TAG_DEVICE_NAME: u8 = 0x02;
const LYRA_APP_DATA_TAG_LINK_ADDRESS: u8 = 0x0A;
const LYRA_LINK_ADDRESS_WIFI_LAN1: u8 = 0x01;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LyraAppData {
    short_device_id: String,
    account_hash: Option<[u8; 2]>,
    device_type: u8,
    device_name: Option<String>,
    kcp_port: Option<u16>,
}

fn build_lyra_service_info(config: &LyraAdvertisementConfig, host: &dyn HostAdapter) -> anyhow::Result<ServiceInfo> {
    config.validate()?;
    let app_data = build_lyra_app_data(config)?;
    let app_data_b64 = base64::engine::general_purpose::STANDARD.encode(app_data);
    let timestamp_ms = crate::util::clock::unix_signed_ms();
    if timestamp_ms <= 0 {
        bail!("system clock is invalid for Lyra advertising");
    }
    let timestamp = timestamp_ms.to_string();
    // mDNS TXT `MediumType` 必须为单个接口介质枚举（`256` = `wifi_lan1`），不可按位或拼接 `2`/`32`；
    // 小米原生 `DiscoveryPlatformMdns` 用精确枚举表校验该字段，非法位掩码会被清零为未知介质。
    let medium_type = LYRA_MEDIUM_TYPE_WIFI_LAN.to_string();
    let properties = [
        ("AppData", app_data_b64.as_str()),
        ("MediumType", medium_type.as_str()),
        ("TS", timestamp.as_str()),
    ];
    let instance = config.short_device_id_hex();
    let hostname = format!("{instance}.local.");
    // 不可在此使用 `enable_addr_auto()`：在本机上该 API 还会发布代理/TUN 地址（如 198.18.x.x），
    // HyperOS 可能将首个地址缓存为 PC 的 KCP 路由，导致手机端（如 Xiaomi 17）持续向
    // 不可达隧道发起连接而不走 Wi-Fi 监听。此处改用与 TrustedDeviceInfo 一致的选定局域网 IPv4 地址。
    let lan_address = super::lan_ip::preferred_lan_ipv4(host.local_interfaces())
        .map(|address| address.to_string())
        .context("select LAN IPv4 address for Lyra advertising")?;
    let mut service = ServiceInfo::new(
        LYRA_SERVICE,
        &instance,
        &hostname,
        &lan_address,
        LYRA_MDNS_SRV_PORT,
        &properties[..],
    )
    .context("construct Lyra mDNS service")?;
    // Lyra 广播仅携带单个 IPv4 端点。限制为支持 IPv4 的接口可避免 mdns-sd
    // 在纯 IPv6 适配器上尝试响应 TYPE_A 查询（每轮都会记录错误日志）。
    service.set_interfaces(vec![mdns_sd::IfKind::IPv4]);
    Ok(service)
}

fn build_lyra_app_data(config: &LyraAdvertisementConfig) -> anyhow::Result<Vec<u8>> {
    config.validate()?;
    let name = config.device_name.trim().as_bytes();
    u8::try_from(name.len()).context("Lyra device name is too long")?;
    let short_device_id = config.short_device_id();

    let mut data = Vec::with_capacity(LYRA_APP_DATA_FIXED_HEADER_LEN + 19 + name.len());
    // 对应 AdvertisingProtocolBase::GenerateCommon + GenerateAccount。
    data.extend_from_slice(&[
        LYRA_COMMON_FLAGS_HIGH,
        LYRA_COMMON_FLAGS_LOW_WITH_ACCOUNT,
        config.device_type,
    ]);
    data.extend_from_slice(&short_device_id);
    data.extend_from_slice(&config.account_hash);
    // 对应 AdvertisingProtocolMdns::GenerateHeadExt。
    data.extend_from_slice(&[LYRA_HEAD_EXT_TAG, LYRA_HEAD_EXT_LEN]);
    data.extend_from_slice(&LYRA_HEAD_EXT_FLAGS);
    data.push(config.advertising_index);
    data.push(LYRA_HEAD_EXT_TAIL);
    debug_assert_eq!(data.len(), LYRA_APP_DATA_FIXED_HEADER_LEN);

    push_lyra_tlv(
        &mut data,
        LYRA_APP_DATA_TAG_LINK_ADDRESS,
        &[
            LYRA_LINK_ADDRESS_WIFI_LAN1,
            (config.kcp_port >> 8) as u8,
            config.kcp_port as u8,
        ],
    )?;
    push_lyra_tlv(
        &mut data,
        LYRA_CORE_NETWORKING_TYPE_FLAG,
        &LYRA_CORE_NETWORKING_CAPABILITY,
    )?;
    // MessageCenter 服务 0x041F0323：空信息加上 2 字节小端序 TrustedDeviceInfo 状态版本。
    push_lyra_tlv(&mut data, LYRA_MESSAGE_CENTER_TYPE_FLAG, &[])?;
    push_lyra_tlv(
        &mut data,
        LYRA_MESSAGE_CENTER_TYPE_FLAG,
        &config.state_version.to_le_bytes(),
    )?;
    // 业务扩展由宿主注册，按提供顺序保留重复标签和空记录。
    for (tag, payload) in &config.extensions {
        push_lyra_tlv(&mut data, *tag, payload)?;
    }
    push_lyra_tlv(&mut data, LYRA_APP_DATA_TAG_DEVICE_NAME, name)?;
    Ok(data)
}

fn push_lyra_tlv(output: &mut Vec<u8>, tag: u8, value: &[u8]) -> anyhow::Result<()> {
    let length = u8::try_from(value.len()).context("Lyra TLV value is too long")?;
    output.push(tag);
    output.push(length);
    output.extend_from_slice(value);
    Ok(())
}

/// 解析当前 HyperOS 设备发出的紧凑发现载荷。
///
/// 实测布局：
/// - byte 0：格式版本（`0x02`）
/// - byte 2：小米设备类型（`0x01` 手机、`0x04` PC）
/// - bytes 3..7：原始 DeviceId 的 SHA-256 前四字节
/// - bytes 16..：重复的 `[tag:u8][length:u8][value...]` 记录
/// - tag `0x0A`，value `[0x01, port_be16]`：`wifi_lan1` KCP 端点
/// - tag `0x02`：UTF-8 显示名称
///
/// 未知 TLV 仅做结构级长度校验并跳过，以在无需猜测语义的前提下保持前向兼容。
fn parse_lyra_app_data(data: &[u8]) -> Option<LyraAppData> {
    if data.len() < 11
        || (data[0] != LYRA_APP_DATA_FORMAT_VERSION && data[0] != 0x03)
        || data[2] == 0
    {
        return None;
    }

    let short_device_id = hex::encode_upper(&data[3..7]);
    let account_hash = (data[1] & 0x01 != 0).then(|| [data[7], data[8]]);
    let device_type = data[2];
    let mut device_name = None;
    let mut kcp_port = None;
    let mut offset = if data[0] == 0x03 {
        10_usize.checked_add(data[9] as usize)?
    } else {
        let ext_len = u16::from_be_bytes([data[9], data[10]]) as usize;
        11_usize.checked_add(ext_len)?
    };
    if offset > data.len() {
        return None;
    }
    while offset < data.len() {
        if data.len() - offset < 2 {
            return None;
        }
        let tag = data[offset];
        let value_len = data[offset + 1] as usize;
        offset += 2;
        let end = offset.checked_add(value_len)?;
        if end > data.len() {
            return None;
        }
        let value = &data[offset..end];

        match tag {
            LYRA_APP_DATA_TAG_LINK_ADDRESS
                if value.len() == 3 && value[0] == LYRA_LINK_ADDRESS_WIFI_LAN1 =>
            {
                let port = u16::from_be_bytes([value[1], value[2]]);
                if port != 0 {
                    kcp_port = Some(port);
                }
            }
            LYRA_APP_DATA_TAG_DEVICE_NAME if device_name.is_none() => {
                if let Ok(candidate) = std::str::from_utf8(value) {
                    if is_plausible_name(candidate) {
                        device_name = Some(candidate.to_string());
                    }
                }
            }
            _ => {}
        }
        offset = end;
    }

    Some(LyraAppData {
        short_device_id,
        account_hash,
        device_type,
        device_name,
        kcp_port,
    })
}

/// 长生命周期被动浏览器。广播职责拆分至 [`ContinuityAdvertiser`]，
/// 防止调用方在已申请证书的身份与 KCP 监听就绪前意外对外发布。
pub struct ContinuityDiscovery {
    daemon: Option<ServiceDaemon>,
    discovered: Arc<CacheMutex<BTreeMap<String, DiscoveredXiaomiDevice>>>,
    change_seq: Arc<AtomicU64>,
    changed: Arc<Notify>,
    p2p_policy: Arc<crate::transport::p2p::P2pPolicy>,
    host: Arc<dyn HostAdapter>,
    stopped: Arc<AtomicBool>,
    worker: CriticalMutex<Option<std::thread::JoinHandle<()>>>,
}

impl ContinuityDiscovery {
    fn notify_changed(&self) {
        self.change_seq.fetch_add(1, Ordering::Release);
        self.changed.notify_waiters();
    }

    /// 返回发现缓存单调递增的变更序号，供调用方在注册等待前记录已观测版本，避免竞态丢失唤醒。
    pub fn change_seq(&self) -> u64 {
        self.change_seq.load(Ordering::Acquire)
    }

    /// 返回发现缓存变更通知器，与 [`Self::change_seq`] 配合实现事件驱动唤醒。
    pub fn change_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.changed)
    }

    /// 计算最近一条 BLE 发现记录到期前的等待时长。
    /// 无有效时间戳的 BLE 记录时返回 `None`；已有记录到期时返回 `Some(Duration::ZERO)`。
    pub fn next_ble_expiry_wait(&self) -> Option<Duration> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let map = self.discovered.lock();
        let mut earliest_remaining_ms: Option<u64> = None;
        for device in map.values() {
            if device.protocol != DiscoveryProtocol::XiaomiBle || device.observed_at_ms <= 0 {
                continue;
            }
            let elapsed_ms = now_ms.saturating_sub(device.observed_at_ms);
            let remaining_ms = if elapsed_ms > BLE_DISCOVERY_RETENTION_MS {
                0
            } else {
                // get_discovered 使用 `<= BLE_DISCOVERY_RETENTION_MS` 判定保留，多加 1ms 避免边界提前唤醒。
                u64::try_from(BLE_DISCOVERY_RETENTION_MS.saturating_sub(elapsed_ms))
                    .unwrap_or(0)
                    .saturating_add(1)
            };
            earliest_remaining_ms = Some(match earliest_remaining_ms {
                Some(current) => current.min(remaining_ms),
                None => remaining_ms,
            });
        }
        earliest_remaining_ms.map(Duration::from_millis)
    }

    pub fn record_ble_device(&self, device: DiscoveredXiaomiDevice) {
        let key = device.service_fullname.clone();
        let changed = {
            let mut map = self.discovered.lock();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            // 保留独立 BLE 记录。mDNS 下线后仍可发现蓝牙，蓝牙续期也不会延长旧 WLAN 端点。
            if let Some(existing) = map.values_mut().find(|d| {
                d.protocol == DiscoveryProtocol::XiaomiBle
                    && super::endpoint_cache::same_device_id(&d.device_id, &device.device_id)
            }) {
                if existing.account_hash != device.account_hash {
                    // 部分广播不含账号摘要，不能用它清空或续期已知账号的端点。
                    if device.account_hash.is_none()
                        && device.observed_at_ms.saturating_sub(existing.observed_at_ms) <= BLE_DISCOVERY_RETENTION_MS
                    {
                        false
                    } else {
                        *existing = device;
                        true
                    }
                } else {
                    existing.observed_at_ms = device.observed_at_ms;
                    if device.device_type != "xiaomi_unknown" {
                        existing.device_type = device.device_type.clone();
                    }
                    if existing.has_wlan() {
                        existing.medium_type = Some(256 | 2);
                        existing.transport = "wlan + ble".to_string();
                    }
                    if existing.device_name.is_empty()
                        || existing.name_source == "mdns_instance"
                        || existing.device_name.starts_with("O/")
                        || (existing.name_source != "ble_00150323"
                            && existing.name_source != "ble_MessageCenter"
                            && !device.device_name.is_empty()
                            && !device.device_name.starts_with("O/")
                            && !device.device_name.starts_with("Xiaomi Device")
                            && (device.device_name.len() > existing.device_name.len()
                                || existing.device_name.starts_with("Xiaomi Device")))
                    {
                        existing.device_name = device.device_name;
                        existing.name_source = device.name_source;
                    }
                    if existing.model_name.is_empty() && !device.model_name.is_empty() {
                        existing.model_name = device.model_name;
                    }
                    if existing.market_name.is_empty() && !device.market_name.is_empty() {
                        existing.market_name = device.market_name;
                    }
                    true
                }
            } else {
                tracing::debug!("发现新的 BLE 设备");
                map.insert(key, device);
                true
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn touch_ble_device(
        &self,
        device_id: &str,
        account_hash: Option<[u8; 2]>,
    ) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let changed = {
            let mut map = self.discovered.lock();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            if let Some(existing) = map.values_mut().find(|d| {
                d.protocol == DiscoveryProtocol::XiaomiBle
                    && super::endpoint_cache::same_device_id(&d.device_id, device_id)
                    && (d.account_hash.is_none() || d.account_hash == account_hash)
            }) {
                existing.observed_at_ms = now_ms;
                if existing.account_hash.is_none() && account_hash.is_some() {
                    existing.account_hash = account_hash;
                }
                true
            } else {
                false
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn update_device_wlan_endpoint(
        &self,
        device_id: &str,
        device_name: &str,
        ip: &str,
        kcp_port: u16,
    ) {
        if ip.is_empty() || kcp_port == 0 {
            return;
        }
        if let (Some(local_ip), Ok(peer_ip)) = (
            super::lan_ip::preferred_lan_ipv4(self.host.local_interfaces()),
            ip.parse::<std::net::Ipv4Addr>(),
        ) {
            if local_ip.octets()[..3] != peer_ip.octets()[..3] {
                return;
            }
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let changed = {
            let mut map = self.discovered.lock();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            if let Some(existing) = map.values_mut().find(|d| {
                d.protocol == DiscoveryProtocol::XiaomiBle
                    && super::endpoint_cache::same_device_id(&d.device_id, device_id)
            }) {
                existing.observed_at_ms = now_ms;
                // GATT 返回单个端点。网络改变后，旧地址不能搭配本次返回的新端口。
                existing.ip_addresses = vec![ip.to_string()];
                existing.kcp_port = Some(kcp_port);
                existing.kcp_endpoint_source = Some("ble_00150323".to_string());
                existing.medium_type = Some(256 | 2);
                existing.transport = "wlan + ble".to_string();
                if !device_name.is_empty()
                    && (existing.device_name.is_empty()
                        || existing.device_name.starts_with("Xiaomi Device"))
                {
                    existing.device_name = device_name.to_string();
                }
                tracing::debug!("已更新 BLE 00150323 提供的 WLAN 端点");
                // 同网段校验已通过：对端就在本机局域网内，不需要 Wi-Fi Direct。
                self.p2p_policy.note_lan_peer_visible();
                true
            } else {
                false
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn clear_device_wlan_endpoint(&self, device_id: &str) {
        let changed = {
            let mut map = self.discovered.lock();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            let mut changed = false;
            for existing in map.values_mut() {
                if existing.protocol == DiscoveryProtocol::XiaomiBle
                    && super::endpoint_cache::same_device_id(&existing.device_id, device_id)
                {
                    existing.ip_addresses.clear();
                    existing.kcp_port = None;
                    existing.kcp_endpoint_source = None;
                    existing.medium_type = Some(2);
                    existing.transport = "ble".to_string();
                    changed = true;
                }
            }
            changed
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn update_device_metadata(
        &self,
        device_id: &str,
        device_name: &str,
        model_name: &str,
        market_name: &str,
    ) {
        let changed = {
            let mut map = self.discovered.lock();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            let mut changed = false;
            for existing in map.values_mut() {
                if super::endpoint_cache::same_device_id(&existing.device_id, device_id) {
                    if !device_name.is_empty()
                        && (existing.device_name.is_empty()
                            || existing.device_name.starts_with("Xiaomi Device")
                            || existing.name_source == "instance"
                            || existing.name_source == "ble_advertisement")
                    {
                        existing.device_name = device_name.to_string();
                        existing.name_source = "ble_00150323".to_string();
                        changed = true;
                    }
                    if !model_name.is_empty() && !crate::device_type::is_generic_pc_name(model_name) {
                        existing.model_name = model_name.to_string();
                        changed = true;
                    }
                    if !market_name.is_empty() && !crate::device_type::is_generic_pc_name(market_name) {
                        existing.market_name = market_name.to_string();
                        changed = true;
                    }
                }
            }
            changed
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn new(p2p_policy: Arc<crate::transport::p2p::P2pPolicy>, host: Arc<dyn HostAdapter>) -> anyhow::Result<Self> {
        let daemon = ServiceDaemon::new()?;
        exclude_proxy_interfaces(&daemon, host.as_ref());
        Ok(Self {
            daemon: Some(daemon),
            discovered: Arc::new(CacheMutex::new(BTreeMap::new(), "mDNS/BLE 设备发现缓存")),
            change_seq: Arc::new(AtomicU64::new(0)),
            changed: Arc::new(Notify::new()),
            p2p_policy,
            host,
            stopped: Arc::new(AtomicBool::new(false)),
            worker: CriticalMutex::new(None, "mDNS 浏览工作线程"),
        })
    }

    /// 无 mDNS 的观察实例供 BLE 或无硬件回环使用，不创建任何监听 socket。
    pub fn passive(p2p_policy: Arc<crate::transport::p2p::P2pPolicy>, host: Arc<dyn HostAdapter>) -> Self {
        Self {
            daemon: None,
            discovered: Arc::new(CacheMutex::new(BTreeMap::new(), "mDNS/BLE 设备发现缓存")),
            change_seq: Arc::new(AtomicU64::new(0)),
            changed: Arc::new(Notify::new()),
            p2p_policy,
            host,
            stopped: Arc::new(AtomicBool::new(false)),
            worker: CriticalMutex::new(None, "mDNS 浏览工作线程"),
        }
    }

    pub fn start_browsing(&self) -> anyhow::Result<()> {
        let mut worker = self.worker.lock()?;
        anyhow::ensure!(!self.stopped.load(Ordering::Acquire) && worker.is_none(), "mDNS 浏览代次不可重复启动");
        let discovered = Arc::clone(&self.discovered);
        let change_seq = Arc::clone(&self.change_seq);
        let changed = Arc::clone(&self.changed);
        let receiver = self.daemon.as_ref().ok_or_else(|| anyhow::anyhow!("当前未启用 mDNS"))?.browse(LYRA_SERVICE)?;
        tracing::info!("Lyra discovery: browsing {LYRA_SERVICE}");

        let stopped = self.stopped.clone();
        *worker = Some(std::thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let event = match receiver.recv_timeout(std::time::Duration::from_millis(200)) {
                    Ok(event) => event,
                    Err(_) if receiver.is_disconnected() => break,
                    Err(_) => continue,
                };
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let Some(device) = parse_service(&*info) else {
                            continue;
                        };
                        let key = device.service_fullname.clone();
                        tracing::debug!(addresses = device.ip_addresses.len(), "收到 Lyra mDNS 记录");
                        discovered.lock().insert(key, device);
                        change_seq.fetch_add(1, Ordering::Release);
                        changed.notify_waiters();
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        if discovered.lock().remove(&fullname).is_some() {
                            change_seq.fetch_add(1, Ordering::Release);
                            changed.notify_waiters();
                        }
                    }
                    _ => {}
                }
            }
        }));
        Ok(())
    }

    pub fn get_discovered(&self) -> Vec<DiscoveredXiaomiDevice> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let mut map = self.discovered.lock();
        map.retain(|_, d| {
            d.protocol != DiscoveryProtocol::XiaomiBle
                || d.observed_at_ms <= 0
                || now_ms.saturating_sub(d.observed_at_ms) <= BLE_DISCOVERY_RETENTION_MS
        });
        observations::merge(map.values().cloned())
    }

    pub fn get_xiaomi_candidates(&self) -> Vec<DiscoveredXiaomiDevice> {
        self.get_discovered()
    }

    pub fn shutdown(&self) {
        let mut handle = None;
        self.worker.teardown(|slot| handle = slot.take());
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(daemon) = self.daemon.as_ref() {
            let _ = daemon.stop_browse(LYRA_SERVICE);
            let _ = daemon.shutdown();
        }
        if let Some(worker) = handle {
            let _ = worker.join();
        }
        self.discovered.lock().clear();
        self.notify_changed();
    }
}

impl Drop for ContinuityDiscovery {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn exclude_proxy_interfaces(daemon: &ServiceDaemon, host: &dyn HostAdapter) {
    use mdns_sd::IfKind;
    use std::net::Ipv4Addr;

    // 常见 clash/sing-box TUN 接口；真实网卡仍保留在 mdns-sd 浏览范围内。
    let _ = daemon.disable_interface(IfKind::Name("Meta".into()));
    let _ = daemon.disable_interface(IfKind::Name("utun".into()));
    let _ = daemon.disable_interface(IfKind::Name("FlClash".into()));
    let _ = daemon.disable_interface(IfKind::Name("clash".into()));
    let _ = daemon.disable_interface(IfKind::Name("tun0".into()));
    let _ = daemon.disable_interface(IfKind::Name("sing-box".into()));
    let _ = daemon.disable_interface(IfKind::Addr(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))));

    for interface in host.network_interfaces() {
        if interface.point_to_point || is_proxy_or_tunnel_interface_name(&interface.name) {
            let _ = daemon.disable_interface(IfKind::Name(interface.name.into()));
        }
    }
}

fn is_proxy_or_tunnel_interface_name(name: &str) -> bool {
    ["utun", "tun", "tap", "wg", "tailscale", "Meta", "clash", "FlClash", "sing-box"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn parse_service(info: &ResolvedService) -> Option<DiscoveredXiaomiDevice> {
    let mut address_set = HashSet::new();
    let mut has_valid_ipv4 = false;
    for address in info.get_addresses() {
        let address = address.to_ip_addr();
        if !address.is_loopback() && !address.is_unspecified() && !address.is_multicast() {
            if address.is_ipv4() {
                has_valid_ipv4 = true;
            }
            address_set.insert(address.to_string());
        }
    }
    if !has_valid_ipv4 || address_set.is_empty() {
        return None;
    }
    let mut ip_addresses: Vec<_> = address_set.into_iter().collect();
    ip_addresses.sort();

    let service_fullname = info.get_fullname().to_string();
    let instance = service_fullname
        .strip_suffix(LYRA_SERVICE)
        .unwrap_or_else(|| service_fullname.split('.').next().unwrap_or(""))
        .trim_end_matches('.')
        .to_string();
    if instance.is_empty() {
        return None;
    }

    let app_data = info
        .get_property_val_str("AppData")
        .and_then(b64_decode_lenient);
    let parsed_app_data = app_data.as_deref().and_then(parse_lyra_app_data);
    // 遇到瞬时名称冲突时，mDNS 实现可能会给服务实例名加后缀。
    // AppData 携带小米规范的四字节发现身份，过滤与去重时应优先采用该值。
    let device_id = parsed_app_data
        .as_ref()
        .map(|parsed| parsed.short_device_id.clone())
        .unwrap_or_else(|| instance.clone());
    let (device_name, name_source) = match parsed_app_data
        .as_ref()
        .and_then(|parsed| parsed.device_name.clone())
    {
        Some(name) => (name, "app_data_tlv".to_string()),
        None => {
            let instance_prefix = instance
                .split('_')
                .next()
                .filter(|prefix| !prefix.is_empty())
                .unwrap_or(&instance);
            (instance_prefix.to_string(), "instance".to_string())
        }
    };
    let (app_data_len, app_data_sha256) = match app_data {
        Some(data) => {
            let digest = Sha256::digest(&data);
            (Some(data.len()), Some(hex::encode(digest)))
        }
        None => (None, None),
    };

    Some(DiscoveredXiaomiDevice {
        device_id,
        account_hash: parsed_app_data
            .as_ref()
            .and_then(|parsed| parsed.account_hash),
        device_name,
        name_source,
        device_type: parsed_app_data
            .as_ref()
            .map(|parsed| lyra_device_type_label(parsed.device_type))
            .unwrap_or_else(|| "xiaomi_unknown".to_string()),
        model_name: String::new(),
        market_name: String::new(),
        ip_addresses,
        hostname: info.get_hostname().trim_end_matches('.').to_string(),
        discovery_port: info.get_port(),
        kcp_port: parsed_app_data.as_ref().and_then(|parsed| parsed.kcp_port),
        kcp_endpoint_source: parsed_app_data
            .as_ref()
            .and_then(|parsed| parsed.kcp_port)
            .map(|_| "app_data_wifi_lan1".to_string()),
        service_type: LYRA_SERVICE.to_string(),
        service_fullname,
        protocol: DiscoveryProtocol::XiaomiLyraMdns,
        transport: "udp_mdns".to_string(),
        medium_type: parse_property(info, "MediumType"),
        wifi_channel: parse_property(info, "CH"),
        advertised_at_ms: parse_property(info, "TS"),
        observed_at_ms: crate::util::clock::unix_signed_ms(),
        app_data_len,
        app_data_sha256,
        trust_state: TrustState::Unknown,
        connection_state: ConnectionState::NotConnected,
        sync_capable: false,
    })
}

fn parse_property<T>(info: &ResolvedService, key: &str) -> Option<T>
where
    T: std::str::FromStr,
{
    info.get_property_val_str(key)?.trim().parse().ok()
}

/// 统一 BLE、mDNS 与已认证设备信息使用的原生设备类型。
pub fn lyra_device_type_label(device_type: u8) -> String {
    crate::device_type::discovery_label(u32::from(device_type))
}

fn is_plausible_name(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return false;
    }
    value
        .chars()
        .any(|c| c.is_alphabetic() || ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

fn b64_decode_lenient(value: &str) -> Option<Vec<u8>> {
    let cleaned: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    // HyperOS 3（含 Xiaomi 17）在 AppData TXT 值中会省略末尾 `=` 填充。
    // 标准 `STANDARD` 解码会拒绝该合法载荷，导致浏览器静默丢失广播的 wifi_lan1 KCP 端口
    // 从而完全不会尝试连接手机。
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned.as_bytes()))
        .ok()
}


#[cfg(test)]
mod ble_advertisement_tests {
    use super::DiscoveredXiaomiDevice;
    use crate::ble_proto::XiaomiBleAdvertisement;
    use std::str::FromStr;

    #[test]
    fn advertised_name_obeys_utf8_byte_budget_and_rejects_empty_name() {
        let value = format!(" {}\n ", "示例".repeat(20));
        let bounded = super::bounded_advertisement_name(&value);
        assert_eq!(bounded, "示例".repeat(10) + "示");
        assert!(bounded.len() <= 64);
        assert_eq!(super::bounded_advertisement_name(" \n "), "Xiaomi Device");
    }

    fn advertisement(id_hash: Vec<u8>, name: Option<&str>) -> XiaomiBleAdvertisement {
        XiaomiBleAdvertisement {
            address: crate::driver_api::BleAddress::from_str("01:02:03:04:05:06")
                .unwrap(),
            endpoint: None,
            rssi: None,
            version: None,
            id_hash: Some(id_hash),
            device_type: Some(1),
            uid_hash: None,
            name: name.map(str::to_owned),
            apps_data: None,
            raw_data: Vec::new(),
            is_fcc0: false,
            fcc0_a2_payload: None,
        }
    }

    #[test]
    fn uses_advertised_name_and_id_without_model_prefix_overrides() {
        for id_hash in [b"\x01Ei\x04".to_vec(), b"\x01Za\x04".to_vec()] {
            let expected_id = hex::encode_upper(&id_hash);
            let device = DiscoveredXiaomiDevice::from_ble_advertisement(&advertisement(
                id_hash,
                Some("Phone name from advertisement"),
            ))
            .unwrap();

            assert_eq!(device.device_id, expected_id);
            assert_eq!(device.device_name, "Phone name from advertisement");
            assert!(device.model_name.is_empty());
            assert!(device.market_name.is_empty());
        }
    }

    #[test]
    fn missing_advertised_name_uses_generic_id_based_name() {
        let device = DiscoveredXiaomiDevice::from_ble_advertisement(&advertisement(
            vec![0xAA, 0xBB],
            None,
        ))
        .unwrap();

        assert_eq!(device.device_id, "AABB");
        assert_eq!(device.device_name, "Xiaomi Device (AABB)");
        assert!(device.model_name.is_empty());
        assert!(device.market_name.is_empty());
    }

    #[test]
    fn ble_and_mdns_use_consistent_automatic_session_whitelists() {
        for (kind, label, wlan_allowed, ble_allowed) in [
            (None, "xiaomi_unknown", false, false),
            (Some(1), "xiaomi_phone", true, true),
            (Some(2), "xiaomi_pad", true, true),
            (Some(3), "xiaomi_tv", false, false),
            (Some(4), "xiaomi_pc", true, false),
            (Some(5), "xiaomi_sound", false, false),
            (Some(11), "apple_iphone", false, false),
            (Some(13), "apple_mac", true, false),
            (Some(14), "apple_mac", true, false),
            (Some(19), "xiaomi_watch", false, false),
            (Some(21), "other_pc", true, false),
            (Some(255), "xiaomi_type_255", false, false),
        ] {
            let mut adv = advertisement(vec![1, 2, 3, 4], Some("示例设备"));
            adv.device_type = kind;
            let device = DiscoveredXiaomiDevice::from_ble_advertisement(&adv).unwrap();
            assert_eq!(device.device_type, label);
            assert_eq!(device.supports_automatic_session(), wlan_allowed);
            assert_eq!(
                super::supports_automatic_session_type(u32::from(kind.unwrap_or(0))),
                wlan_allowed
            );
            assert_eq!(
                super::supports_ble_automatic_session_type(u32::from(kind.unwrap_or(0))),
                ble_allowed
            );
        }
    }

    fn passive_discovery() -> super::ContinuityDiscovery {
        use crate::domain::{hardware::HardwareDescriptor, peer::ShortDeviceId};
        use crate::host_api::{
            HostAdapter, HostSnapshot, LocalCapabilities, LocalDeviceDescriptor,
            LocalInterfaceInfo, LocalNetworkIdentity,
        };
        use std::sync::Arc;

        struct EmptyHost;
        impl HostAdapter for EmptyHost {
            fn snapshot(&self) -> HostSnapshot {
                HostSnapshot {
                    revision: 1,
                    identity_revision: 1,
                    local_device: LocalDeviceDescriptor {
                        device_id: "11223344".into(),
                        device_name: "Test PC".into(),
                        device_type: 4,
                        local_ble_short_id: ShortDeviceId::from_hex("11223344").unwrap(),
                        model_name: String::new(),
                        capabilities: LocalCapabilities {
                            business_services: Vec::new(),
                            mdns_extensions: Vec::new(),
                        },
                    },
                    account: None,
                }
            }
            fn hardware_descriptor(&self) -> HardwareDescriptor {
                ["fixture", "fixture", "fixture", "fixture"]
                    .map(String::from)
                    .into()
            }
            fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
                Vec::new()
            }
            fn local_network_identity(&self) -> LocalNetworkIdentity {
                LocalNetworkIdentity::default()
            }
        }

        super::ContinuityDiscovery::passive(
            Arc::new(crate::transport::p2p::P2pPolicy::default()),
            Arc::new(EmptyHost),
        )
    }

    #[test]
    fn same_account_ble_and_mdns_merge_in_either_order_and_expire_independently() {
        let mut advert = advertisement(vec![1, 2, 3, 4], Some("示例手机"));
        advert.uid_hash = Some([1, 2]);
        let ble = DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap();
        let mut wlan = ble.clone();
        wlan.protocol = super::DiscoveryProtocol::XiaomiLyraMdns;
        wlan.medium_type = Some(256);
        wlan.service_fullname = "fixture._lyra-mdns._udp.local.".into();
        wlan.ip_addresses = vec!["192.0.2.1".into()];
        wlan.kcp_port = Some(43210);
        for ble_first in [false, true] {
            let discovery = passive_discovery();
            let resolve = |device: DiscoveredXiaomiDevice| {
                discovery.discovered.lock().insert(device.service_fullname.clone(), device);
            };
            if ble_first {
                discovery.record_ble_device(ble.clone());
                resolve(wlan.clone());
            } else {
                resolve(wlan.clone());
                discovery.record_ble_device(ble.clone());
            }
            discovery.update_device_wlan_endpoint(&ble.device_id, "", "192.0.2.2", 43211);
            let devices = discovery.get_discovered();
            assert_eq!(devices.len(), 1);
            assert!(devices[0].has_ble() && devices[0].has_wlan());
            assert_eq!(devices[0].ip_addresses, wlan.ip_addresses);
            assert_eq!(devices[0].kcp_port, wlan.kcp_port);
            discovery.clear_device_wlan_endpoint(&ble.device_id);
            discovery.discovered.lock().remove(&wlan.service_fullname);
            let remaining = discovery.get_discovered();
            assert_eq!(remaining.len(), 1);
            assert!(remaining[0].has_ble() && !remaining[0].has_wlan());
            resolve(wlan.clone());
            assert!(discovery.get_discovered()[0].has_wlan());
            let mut foreign = ble.clone();
            foreign.account_hash = Some([3, 4]);
            discovery.record_ble_device(foreign);
            let visible = discovery.get_discovered();
            assert_eq!(visible.len(), 2);
            assert!(!visible.iter().any(|d| d.has_ble() && d.has_wlan()));
            let mut stale = ble.clone();
            stale.observed_at_ms = 1;
            discovery.record_ble_device(stale);
            let remaining = discovery.get_discovered();
            assert_eq!(remaining.len(), 1);
            assert!(!remaining[0].has_ble() && remaining[0].has_wlan());
        }
    }

    #[test]
    fn incomplete_ble_reports_cannot_refresh_an_account_or_reuse_an_old_address() {
        let discovery = passive_discovery();
        let mut advert = advertisement(vec![1, 2, 3, 4], Some("示例手机"));
        advert.uid_hash = Some([1, 2]);
        let ble = DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap();
        discovery.record_ble_device(ble.clone());
        discovery.update_device_wlan_endpoint(&ble.device_id, "", "192.0.2.1", 43210);
        discovery.update_device_wlan_endpoint(&ble.device_id, "", "192.0.2.2", 43211);
        let mut unknown = ble.clone();
        unknown.account_hash = None;
        unknown.observed_at_ms += 1_000;
        discovery.record_ble_device(unknown.clone());
        let visible = discovery.get_discovered();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].account_hash, ble.account_hash);
        assert!(visible[0].observed_at_ms < unknown.observed_at_ms);
        assert_eq!(visible[0].ip_addresses, ["192.0.2.2"]);
        assert_eq!(visible[0].kcp_port, Some(43211));
        unknown.observed_at_ms += super::BLE_DISCOVERY_RETENTION_MS;
        discovery.record_ble_device(unknown);
        let remaining = discovery.get_discovered();
        assert_eq!(remaining[0].account_hash, None);
        assert!(remaining[0].ip_addresses.is_empty() && remaining[0].kcp_port.is_none());
    }

    #[test]
    fn newest_mdns_endpoint_wins_even_when_ble_observation_is_newer() {
        let advert = advertisement(vec![1, 2, 3, 4], None);
        let mut ble = DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap();
        let mut old = ble.clone();
        old.protocol = super::DiscoveryProtocol::XiaomiLyraMdns;
        old.medium_type = Some(256);
        old.observed_at_ms -= 2;
        old.ip_addresses = vec!["192.0.2.1".into()];
        old.kcp_port = Some(43210);
        assert_eq!(super::observations::merge([old.clone(), ble.clone()].into_iter()).len(), 2);
        ble.account_hash = Some([1, 2]);
        old.account_hash = ble.account_hash;
        let mut new = old.clone();
        new.ip_addresses = vec!["192.0.2.2".into()];
        new.kcp_port = Some(43211);
        new.observed_at_ms += 1;
        let devices = super::observations::merge([old, ble, new.clone()].into_iter());
        assert_eq!(devices.len(), 1);
        assert!(devices[0].has_ble() && devices[0].has_wlan());
        assert_eq!(devices[0].ip_addresses, new.ip_addresses);
        assert_eq!(devices[0].kcp_port, new.kcp_port);
    }

    #[test]
    fn update_device_wlan_endpoint_refreshes_observed_timestamp_beyond_eviction_window() {
        let discovery = passive_discovery();
        let mut stale_updated =
            DiscoveredXiaomiDevice::from_ble_advertisement(&advertisement(
                vec![0xF1, 0xF2, 0xF3, 0xF4],
                Some("示例手机A"),
            ))
            .unwrap();
        let mut stale_untouched =
            DiscoveredXiaomiDevice::from_ble_advertisement(&advertisement(
                vec![0xAA, 0xBB, 0xCC, 0xDD],
                Some("示例手机B"),
            ))
            .unwrap();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        // 两台设备均超过保留淘汰阈值；更新过 WLAN 端点的设备应刷新时间戳并保留，未更新的应被淘汰。
        let stale_ts = now_ms - (super::BLE_DISCOVERY_RETENTION_MS + 30_000);
        stale_updated.observed_at_ms = stale_ts;
        stale_untouched.observed_at_ms = stale_ts;
        discovery.record_ble_device(stale_updated);
        discovery.record_ble_device(stale_untouched);

        discovery.update_device_wlan_endpoint("F1F2F3F4", "示例手机A", "192.0.2.10", 52117);
        let visible = discovery.get_discovered();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].device_id, "F1F2F3F4");
        assert_eq!(visible[0].ip_addresses, vec!["192.0.2.10".to_string()]);
        assert_eq!(visible[0].kcp_port, Some(52117));
        assert!(visible[0].observed_at_ms >= now_ms);
    }

    #[test]
    fn lyra_mdns_service_publishes_single_wifi_lan1_medium_type() {
        use crate::domain::{hardware::HardwareDescriptor, peer::ShortDeviceId};
        use crate::host_api::{
            HostAdapter, HostSnapshot, LocalCapabilities, LocalDeviceDescriptor,
            LocalInterfaceInfo, LocalNetworkIdentity,
        };
        use std::net::Ipv4Addr;

        struct LanHost;
        impl HostAdapter for LanHost {
            fn snapshot(&self) -> HostSnapshot {
                HostSnapshot {
                    revision: 1,
                    identity_revision: 1,
                    local_device: LocalDeviceDescriptor {
                        device_id: "CAFEBABE".into(),
                        device_name: "Demo-PC".into(),
                        device_type: 4,
                        local_ble_short_id: ShortDeviceId::from_hex("CAFEBABE").unwrap(),
                        model_name: String::new(),
                        capabilities: LocalCapabilities {
                            business_services: Vec::new(),
                            mdns_extensions: Vec::new(),
                        },
                    },
                    account: None,
                }
            }
            fn hardware_descriptor(&self) -> HardwareDescriptor {
                ["fixture", "fixture", "fixture", "fixture"]
                    .map(String::from)
                    .into()
            }
            fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
                vec![LocalInterfaceInfo {
                    name: "wlan-fixture".into(),
                    address: Ipv4Addr::new(192, 168, 250, 10),
                    netmask: Ipv4Addr::new(255, 255, 255, 0),
                    running: true,
                    point_to_point: false,
                }]
            }
            fn local_network_identity(&self) -> LocalNetworkIdentity {
                LocalNetworkIdentity::default()
            }
        }

        let config = super::LyraAdvertisementConfig::new(
            "demo-raw-device-id",
            "Demo-PC",
            super::LYRA_PC_DEVICE_TYPE,
            [0x12, 0x34],
            1234,
            super::FIXED_INBOUND_KCP_PORT,
            1,
        )
        .expect("valid LyraAdvertisementConfig");
        let service = super::build_lyra_service_info(&config, &LanHost)
            .expect("build Lyra mDNS ServiceInfo");

        assert_eq!(
            service.get_property_val_str("MediumType"),
            Some("256"),
            "mDNS TXT MediumType 必须为单个 wifi_lan1 枚举 256，不可拼接 2/32 位掩码"
        );
        assert!(service.get_property_val_str("AppData").is_some_and(|v| !v.is_empty()));
        assert!(service.get_property_val_str("TS").is_some_and(|v| !v.is_empty()));
    }

    #[test]
    fn change_seq_and_next_ble_expiry_wait_track_mutations_and_expiry() {
        let discovery = passive_discovery();
        assert_eq!(discovery.change_seq(), 0);
        assert_eq!(discovery.next_ble_expiry_wait(), None);

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut device = DiscoveredXiaomiDevice::from_ble_advertisement(&advertisement(
            vec![0x11, 0x22, 0x33, 0x44],
            Some("示例手机"),
        ))
        .unwrap();
        device.observed_at_ms = now_ms - (super::BLE_DISCOVERY_RETENTION_MS - 500);
        discovery.record_ble_device(device.clone());
        let seq1 = discovery.change_seq();
        assert!(seq1 > 0);
        let wait = discovery.next_ble_expiry_wait().expect("应返回 BLE 到期等待时长");
        assert!(wait > std::time::Duration::ZERO && wait <= std::time::Duration::from_millis(600));

        discovery.touch_ble_device("11223344", None);
        let seq2 = discovery.change_seq();
        assert!(seq2 > seq1);
        let renewed_wait = discovery.next_ble_expiry_wait().expect("续期后应更新等待时长");
        assert!(renewed_wait > std::time::Duration::from_secs(100));

        discovery.update_device_wlan_endpoint("11223344", "示例手机", "192.0.2.20", 52117);
        let seq3 = discovery.change_seq();
        assert!(seq3 > seq2);

        discovery.update_device_metadata("11223344", "示例新名称", "DemoModel", "DemoMarket");
        let seq4 = discovery.change_seq();
        assert!(seq4 > seq3);

        discovery.clear_device_wlan_endpoint("11223344");
        let seq5 = discovery.change_seq();
        assert!(seq5 > seq4);

        // 已过期的 BLE 条目应立即返回 Some(Duration::ZERO)。
        let mut expired = device;
        expired.observed_at_ms = now_ms - (super::BLE_DISCOVERY_RETENTION_MS + 10);
        discovery.record_ble_device(expired);
        assert_eq!(discovery.next_ble_expiry_wait(), Some(std::time::Duration::ZERO));

        let seq_before_shutdown = discovery.change_seq();
        discovery.shutdown();
        assert!(discovery.change_seq() > seq_before_shutdown);
        assert_eq!(discovery.next_ble_expiry_wait(), None);
    }
}
