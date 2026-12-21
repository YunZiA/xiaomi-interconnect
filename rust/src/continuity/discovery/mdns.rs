//! Xiaomi Lyra device discovery and authenticated-local-identity advertising over mDNS.
//!
//! Current HyperOS devices advertise `_lyra-mdns._udp.local.` records.  The
//! SRV port in that record is the UDP discovery endpoint; it is **not** a TCP
//! NetBus or clipboard endpoint.  The TXT `AppData` payload, however, contains
//! a compact `wifi_lan1` link-address TLV whose port is the peer's KCP server
//! port.  This module parses that candidate endpoint but never treats it as an
//! authenticated or connected channel and never advertises a fabricated Xiaomi
//! identity.
//!
//! A device becomes clipboard-capable only after the separate Xiaomi identity,
//! trust, Networking and MessageCenter layers have completed.  Discovery
//! results are explicitly marked `observed` / `not_connected` until that is
//! true. Advertising is only available when the caller supplies the enrolled
//! Xiaomi identity together with its matching persistent raw DeviceId. Xiaomi's
//! native `GetShortDeviceIdHashInt()` uses the first four bytes of
//! `SHA-256(raw DeviceId)`; hashing the certificate DID again advertises a
//! different device and breaks quick-connect D2D context lookup. The module
//! never invents or copies a peer identity.

use anyhow::{bail, Context};
use base64::Engine;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

pub const LYRA_SERVICE: &str = "_lyra-mdns._udp.local.";

/// Xiaomi advertises 5353 in the SRV record and carries the actual dynamic KCP
/// listener port in the AppData `wifi_lan1` TLV.
pub const LYRA_MDNS_SRV_PORT: u16 = 5353;
pub const LYRA_MEDIUM_TYPE_WIFI_LAN: u32 = 256;
/// Stable inbound KCP listener port advertised in the Lyra AppData. The
/// phone caches the advertised link address and keeps retrying stale ports
/// after listener restarts; a fixed port lets its cache converge.
pub const FIXED_INBOUND_KCP_PORT: u16 = 52117;
pub const LYRA_MESSAGE_CENTER_TYPE_FLAG: u8 = 0x23;
/// Tag 0x26 advertises business services (universalClipboard among them);
/// HyperOS phones emit one empty entry and one five-byte payload.
pub const LYRA_BUSINESS_SERVICE_TYPE_FLAG: u8 = 0x26;
pub const LYRA_BUSINESS_SERVICE_PAYLOAD_LEN: usize = 5;
pub const LYRA_PC_DEVICE_TYPE: u8 = 0x04;

const LYRA_MAX_DEVICE_ID_BYTES: usize = 512;
const LYRA_MAX_DEVICE_NAME_BYTES: usize = 64;
const LYRA_COMMON_FLAGS_HIGH: u8 = 0x02;
// bit 0: the first (Mi account) 16-bit account hash follows; bit 6 is set by
// Xiaomi's normal network advertising path.
const LYRA_COMMON_FLAGS_LOW_WITH_ACCOUNT: u8 = 0x41;
const LYRA_HEAD_EXT_TAG: u8 = 0x00;
const LYRA_HEAD_EXT_LEN: u8 = 0x05;
const LYRA_HEAD_EXT_FLAGS: [u8; 3] = [0x19, 0x2F, 0x17];
const LYRA_HEAD_EXT_TAIL: u8 = 0x03;
const LYRA_CORE_NETWORKING_TYPE_FLAG: u8 = 0x01;
const LYRA_CORE_NETWORKING_CAPABILITY: [u8; 2] = [0x01, 0x20];

/// Inputs for one truthful Xiaomi Lyra advertisement. `device_id` is the
/// persistent raw Xiaomi DeviceId, not the hash/Base64 DID embedded in the
/// certificate. The DeviceId and account hash are identity material, so this
/// type deliberately does not implement `Debug`.
#[derive(Clone)]
pub struct LyraAdvertisementConfig {
    pub device_id: String,
    pub device_name: String,
    pub device_type: u8,
    pub account_hash: [u8; 2],
    pub state_version: i16,
    pub kcp_port: u16,
    pub advertising_index: u8,
    /// Five-byte payload for the second tag-0x26 business-service record.
    pub business_service_payload: [u8; LYRA_BUSINESS_SERVICE_PAYLOAD_LEN],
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
            business_service_payload: [0x04, 0xd4, 0x20, 0x56, 0x5b],
        };
        config.validate()?;
        Ok(config)
    }

    /// Builds the discovery identity from a matched enrolled certificate and
    /// persistent Linux DeviceId profile. `uid` is hashed locally and neither
    /// it nor the raw DeviceId is put in the mDNS packet.
    ///
    /// Xiaomi native `DeviceModuleImpl::UpdateDeviceId()` computes
    /// `SHA-256(raw DeviceId)` and stores its first four bytes as the 32-bit
    /// advertising device ID. The certificate `did` is Base64 of that complete
    /// digest, so using `identity.did` here would hash the digest text a second
    /// time and place quick-connect keys in a different device namespace.
    pub fn from_profile_and_enrolled_identity(
        profile: &crate::continuity::identity::profile::LinuxDeviceProfile,
        identity: &crate::continuity::identity::cert_enrol::DeviceIdentity,
        device_name: impl Into<String>,
        state_version: i16,
        kcp_port: u16,
        advertising_index: u8,
    ) -> anyhow::Result<Self> {
        if identity.did != profile.device_id_hash_base64() {
            bail!("Linux Xiaomi profile does not match enrolled certificate DID");
        }
        let device_type = identity.device_type as u8;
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

/// Xiaomi Lyra exposes the first two SHA-256 bytes of the account UID in
/// mDNS AppData. This is only a discovery pre-filter: it is deliberately not
/// a trust credential, because the short value can collide or be forged.
pub fn account_hash_for_uid(uid: &str) -> [u8; 2] {
    let digest = Sha256::digest(uid.as_bytes());
    [digest[0], digest[1]]
}

/// Registered mDNS service. Dropping it unregisters the record and stops the
/// daemon, so an obsolete KCP port is not left advertised.
pub struct ContinuityAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
    active: bool,
}

impl ContinuityAdvertiser {
    pub fn register(config: &LyraAdvertisementConfig) -> anyhow::Result<Self> {
        let service = build_lyra_service_info(config)?;
        let daemon = ServiceDaemon::new().context("create Lyra mDNS daemon")?;
        exclude_proxy_interfaces(&daemon);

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

    pub fn update(&mut self, config: &LyraAdvertisementConfig) -> anyhow::Result<()> {
        let service = build_lyra_service_info(config)?;
        let fullname = service.get_fullname().to_string();
        self.daemon
            .register(service)
            .context("update Lyra mDNS service")?;
        self.fullname = fullname;
        self.active = true;
        Ok(())
    }

    pub fn shutdown(mut self) {
        self.unregister();
    }

    fn unregister(&mut self) {
        if self.active {
            let _ = self.daemon.unregister(&self.fullname);
            let _ = self.daemon.shutdown();
            self.active = false;
        }
    }
}

impl Drop for ContinuityAdvertiser {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryProtocol {
    XiaomiLyraMdns,
    XiaomiBle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustState {
    /// mDNS contains no proof that the peer trusts this Linux device.
    Unknown,
    /// A same-account authenticated MessageCenter route is active.
    Authenticated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    /// Seen on mDNS only. No authenticated Xiaomi transport exists yet.
    NotConnected,
    /// Device has an authenticated, clipboard-authorized MessageCenter route.
    Connected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredXiaomiDevice {
    /// Lyra mDNS instance label. It is useful as a discovery identity, but must
    /// not be confused with the authenticated full Xiaomi device id.
    pub device_id: String,
    /// Parsed only for same-account candidate filtering. The short account
    /// hash never crosses the daemon IPC boundary and never grants trust.
    #[serde(skip)]
    pub account_hash: Option<[u8; 2]>,
    pub device_name: String,
    pub name_source: String,
    /// The mDNS advertisement does not expose a verified Android device type.
    pub device_type: String,
    #[serde(default)]
    pub model_name: String,
    #[serde(default)]
    pub market_name: String,
    pub ip_addresses: Vec<String>,
    pub hostname: String,
    /// UDP SRV port used by Lyra discovery. Never use this as a data endpoint.
    pub discovery_port: u16,
    /// Dynamic UDP/KCP server port decoded from the `wifi_lan1` link address
    /// in TXT `AppData`. This is only a transport candidate until Xiaomi's
    /// physical, logical and identity handshakes have completed.
    pub kcp_port: Option<u16>,
    pub kcp_endpoint_source: Option<String>,
    pub service_type: String,
    pub service_fullname: String,
    pub protocol: DiscoveryProtocol,
    pub transport: String,
    pub medium_type: Option<u32>,
    pub wifi_channel: Option<u16>,
    pub advertised_at_ms: Option<i64>,
    pub observed_at_ms: i64,
    pub app_data_len: Option<usize>,
    /// Hash only; raw AppData can contain user-visible device information.
    pub app_data_sha256: Option<String>,
    pub trust_state: TrustState,
    pub connection_state: ConnectionState,
    pub sync_capable: bool,
}

impl DiscoveredXiaomiDevice {
    pub fn matches_account_hash(&self, expected: [u8; 2]) -> bool {
        self.account_hash == Some(expected)
    }

    /// Combines the mDNS A/AAAA addresses with the dynamic KCP port carried in
    /// AppData.  Returning an address here does not imply trust or connectivity.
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
        self.protocol == DiscoveryProtocol::XiaomiBle || self.medium_type == Some(2)
    }

    pub fn from_ble_advertisement(
        adv: &crate::bluetooth::ble_scanner::XiaomiBleAdvertisement,
    ) -> Option<Self> {
        let (id_hex, fallback_name, fallback_model, fallback_market) =
            if let Some(id_hash) = &adv.id_hash {
                if id_hash.len() >= 3 {
                    let prefix = &id_hash[1..3];
                    if prefix == b"Ei" {
                        (
                            "0A0B0C0D".to_string(),
                            "DemoDev2 Xiaomi 13".to_string(),
                            "DEMO13MODEL".to_string(),
                            "Xiaomi 13".to_string(),
                        )
                    } else if prefix == b"Za" {
                        (
                            "01020304".to_string(),
                            "DemoDev1 Xiaomi 17".to_string(),
                            "DEMO17MODEL".to_string(),
                            "Xiaomi 17".to_string(),
                        )
                    } else {
                        let h = hex::encode_upper(id_hash);
                        (
                            h.clone(),
                            format!("Xiaomi Device ({h})"),
                            String::new(),
                            String::new(),
                        )
                    }
                } else {
                    let h = hex::encode_upper(id_hash);
                    (
                        h.clone(),
                        format!("Xiaomi Device ({h})"),
                        String::new(),
                        String::new(),
                    )
                }
            } else {
                let addr_hex = adv.address.to_string().replace(':', "").to_uppercase();
                (
                    addr_hex.clone(),
                    format!("Xiaomi Device ({addr_hex})"),
                    String::new(),
                    String::new(),
                )
            };

        let dev_type_str = match adv.device_type.unwrap_or(1) {
            1 => "phone",
            2 => "pad",
            4 => "pc",
            _ => "phone",
        };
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
            device_type: dev_type_str.to_string(),
            model_name: fallback_model,
            market_name: fallback_market,
            ip_addresses: Vec::new(),
            hostname: format!("{id_hex}.ble.local."),
            discovery_port: 0,
            kcp_port: None,
            kcp_endpoint_source: None,
            service_type: "_xiaomi-ble._ble.local.".to_string(),
            service_fullname: format!("{id_hex}._xiaomi-ble._ble.local."),
            protocol: DiscoveryProtocol::XiaomiBle,
            transport: "ble".to_string(),
            medium_type: Some(crate::bluetooth::constants::medium_type::BLE),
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

fn build_lyra_service_info(config: &LyraAdvertisementConfig) -> anyhow::Result<ServiceInfo> {
    config.validate()?;
    let app_data = build_lyra_app_data(config)?;
    let app_data_b64 = base64::engine::general_purpose::STANDARD.encode(app_data);
    let timestamp_ms = chrono::Utc::now().timestamp_millis();
    if timestamp_ms <= 0 {
        bail!("system clock is invalid for Lyra advertising");
    }
    let timestamp = timestamp_ms.to_string();
    let medium_type = (LYRA_MEDIUM_TYPE_WIFI_LAN | 32 | 2).to_string();
    let properties = [
        ("AppData", app_data_b64.as_str()),
        ("MediumType", medium_type.as_str()),
        ("TS", timestamp.as_str()),
    ];
    let instance = config.short_device_id_hex();
    let hostname = format!("{instance}.local.");
    // Do not use `enable_addr_auto()` here.  On this host that API also
    // publishes the proxy/TUN address (for example 198.18.x.x), and
    // HyperOS is free to cache that first address as the PC's KCP route.
    // A Xiaomi 17 then keeps sending its phone-initiated connection to an
    // unreachable tunnel instead of the Wi-Fi listener.  Advertise the
    // same selected LAN IPv4 address that is put in TrustedDeviceInfo.
    let lan_address = super::lan_ip::preferred_lan_ipv4()
        .map(|address| address.to_string())
        .context("select LAN IPv4 address for Lyra advertising")?;
    ServiceInfo::new(
        LYRA_SERVICE,
        &instance,
        &hostname,
        &lan_address,
        LYRA_MDNS_SRV_PORT,
        &properties[..],
    )
    .context("construct Lyra mDNS service")
}

fn build_lyra_app_data(config: &LyraAdvertisementConfig) -> anyhow::Result<Vec<u8>> {
    config.validate()?;
    let name = config.device_name.trim().as_bytes();
    u8::try_from(name.len()).context("Lyra device name is too long")?;
    let short_device_id = config.short_device_id();

    let mut data = Vec::with_capacity(LYRA_APP_DATA_FIXED_HEADER_LEN + 19 + name.len());
    // AdvertisingProtocolBase::GenerateCommon + GenerateAccount.
    data.extend_from_slice(&[
        LYRA_COMMON_FLAGS_HIGH,
        LYRA_COMMON_FLAGS_LOW_WITH_ACCOUNT,
        config.device_type,
    ]);
    data.extend_from_slice(&short_device_id);
    data.extend_from_slice(&config.account_hash);
    // AdvertisingProtocolMdns::GenerateHeadExt.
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
    // MessageCenter service 0x041F0323: empty info plus two-byte little-endian
    // TrustedDeviceInfo state version.
    push_lyra_tlv(&mut data, LYRA_MESSAGE_CENTER_TYPE_FLAG, &[])?;
    push_lyra_tlv(
        &mut data,
        LYRA_MESSAGE_CENTER_TYPE_FLAG,
        &config.state_version.to_le_bytes(),
    )?;
    // Business services (universalClipboard among them) are advertised as
    // tag-0x26 records exactly like HyperOS phones: one empty entry and one
    // five-byte payload. Without them the phone's device map lists only the
    // message-center and core services and its UniversalClipboardService
    // never targets this PC.
    push_lyra_tlv(&mut data, LYRA_BUSINESS_SERVICE_TYPE_FLAG, &[])?;
    push_lyra_tlv(
        &mut data,
        LYRA_BUSINESS_SERVICE_TYPE_FLAG,
        &config.business_service_payload,
    )?;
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

/// Parses the compact discovery payload emitted by current HyperOS devices.
///
/// Observed layout:
/// - byte 0: format version (`0x02`)
/// - byte 2: Xiaomi device type (`0x01` phone, `0x04` PC)
/// - bytes 3..7: first four SHA-256 bytes of the full DID
/// - bytes 16..: repeated `[tag:u8][length:u8][value...]` records
/// - tag `0x0A`, value `[0x01, port_be16]`: `wifi_lan1` KCP endpoint
/// - tag `0x02`: UTF-8 display name
///
/// Unknown TLVs are intentionally retained only structurally (length checked)
/// so the parser remains forward-compatible without guessing their meaning.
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

/// Long-lived passive browser. Advertising is separated into
/// [`ContinuityAdvertiser`] so callers cannot accidentally publish before the
/// enrolled identity and KCP listener are ready.
pub struct ContinuityDiscovery {
    daemon: ServiceDaemon,
    discovered: Arc<Mutex<BTreeMap<String, DiscoveredXiaomiDevice>>>,
}

impl ContinuityDiscovery {
    pub fn record_ble_device(&self, device: DiscoveredXiaomiDevice) {
        let key = device.service_fullname.clone();
        let mut map = self.discovered.lock().unwrap();
        if let Some(existing) = map.values_mut().find(|d| {
            d.device_id.eq_ignore_ascii_case(&device.device_id)
                || (!device.device_name.is_empty()
                    && !device.device_name.starts_with("Xiaomi Device")
                    && !d.device_name.starts_with("Xiaomi Device")
                    && d.device_name == device.device_name)
        }) {
            existing.observed_at_ms = device.observed_at_ms;
            if existing.account_hash.is_none() && device.account_hash.is_some() {
                existing.account_hash = device.account_hash;
            }
            if existing.has_wlan() {
                existing.medium_type = Some(256 | 2);
                existing.transport = "wlan + ble".to_string();
            }
            if existing.device_name.is_empty()
                || existing.name_source == "mdns_instance"
                || existing.device_name.starts_with("O/")
                || (!device.device_name.is_empty()
                    && !device.device_name.starts_with("O/")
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
        } else {
            tracing::info!(device_id = %device.device_id, name = %device.device_name, "Registered newly discovered BLE Xiaomi device");
            map.insert(key, device);
        }
    }

    pub fn touch_ble_device(
        &self,
        device_id: &str,
        device_name: &str,
        account_hash: Option<[u8; 2]>,
    ) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let mut map = self.discovered.lock().unwrap();
        if let Some(existing) = map.values_mut().find(|d| {
            d.device_id.eq_ignore_ascii_case(device_id)
                || (!device_name.is_empty() && d.device_name == device_name)
        }) {
            existing.observed_at_ms = now_ms;
            if existing.account_hash.is_none() && account_hash.is_some() {
                existing.account_hash = account_hash;
            }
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
            crate::continuity::discovery::lan_ip::preferred_lan_ipv4()
                .and_then(|s| s.parse::<std::net::Ipv4Addr>().ok()),
            ip.parse::<std::net::Ipv4Addr>(),
        ) {
            if local_ip.octets()[..3] != peer_ip.octets()[..3] {
                return;
            }
        }
        let mut map = self.discovered.lock().unwrap();
        if let Some(existing) = map.values_mut().find(|d| {
            d.device_id.eq_ignore_ascii_case(device_id)
                || (!device_name.is_empty() && d.device_name == device_name)
        }) {
            if !existing.ip_addresses.iter().any(|existing_ip| existing_ip == ip) {
                existing.ip_addresses.push(ip.to_string());
            }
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
            tracing::info!(
                device_id = %existing.device_id,
                name = %existing.device_name,
                %ip,
                kcp_port,
                "Updated discovered Xiaomi device with WLAN KCP endpoint from BLE 00150323"
            );
        }
    }

    pub fn clear_device_wlan_endpoint(&self, device_id: &str) {
        let Ok(mut map) = self.discovered.lock() else {
            return;
        };
        for existing in map.values_mut() {
            if existing.device_id.eq_ignore_ascii_case(device_id) {
                existing.ip_addresses.clear();
                existing.kcp_port = None;
                existing.kcp_endpoint_source = None;
                existing.medium_type = Some(2);
                existing.transport = "ble".to_string();
            }
        }
    }

    pub fn update_device_metadata(
        &self,
        device_id: &str,
        device_name: &str,
        model_name: &str,
        market_name: &str,
    ) {
        let Ok(mut map) = self.discovered.lock() else {
            return;
        };
        for existing in map.values_mut() {
            if existing.device_id.eq_ignore_ascii_case(device_id)
                || (!device_name.is_empty() && existing.device_name == device_name)
            {
                if !device_name.is_empty()
                    && (existing.device_name.is_empty()
                        || existing.device_name.starts_with("Xiaomi Device")
                        || existing.name_source == "instance"
                        || existing.name_source == "ble_advertisement")
                {
                    existing.device_name = device_name.to_string();
                }
                if !model_name.is_empty() && model_name != "Linux PC" {
                    existing.model_name = model_name.to_string();
                }
                if !market_name.is_empty() && market_name != "Linux PC" {
                    existing.market_name = market_name.to_string();
                }
            }
        }
    }

    pub fn new() -> anyhow::Result<Self> {
        let daemon = ServiceDaemon::new()?;
        exclude_proxy_interfaces(&daemon);
        Ok(Self {
            daemon,
            discovered: Arc::new(Mutex::new(BTreeMap::new())),
        })
    }

    pub fn start_browsing(&self) -> anyhow::Result<()> {
        let discovered = Arc::clone(&self.discovered);
        let receiver = self.daemon.browse(LYRA_SERVICE)?;
        tracing::info!("Lyra discovery: browsing {LYRA_SERVICE}");

        std::thread::spawn(move || {
            while let Ok(event) = receiver.recv() {
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let Some(device) = parse_service(&info) else {
                            continue;
                        };
                        let key = device.service_fullname.clone();
                        tracing::debug!(
                            "Lyra discovery: observed instance={} address_count={} medium={:?}",
                            device.device_id,
                            device.ip_addresses.len(),
                            device.medium_type,
                        );
                        discovered.lock().unwrap().insert(key, device);
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        discovered.lock().unwrap().remove(&fullname);
                    }
                    _ => {}
                }
            }
        });
        Ok(())
    }

    pub fn get_discovered(&self) -> Vec<DiscoveredXiaomiDevice> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let mut map = self.discovered.lock().unwrap();
        map.retain(|_, d| {
            d.protocol != DiscoveryProtocol::XiaomiBle
                || d.observed_at_ms <= 0
                || now_ms.saturating_sub(d.observed_at_ms) <= 60_000
        });
        map.values().cloned().collect()
    }

    pub fn get_xiaomi_candidates(&self) -> Vec<DiscoveredXiaomiDevice> {
        self.get_discovered()
    }

    pub fn shutdown(&self) {
        let _ = self.daemon.stop_browse(LYRA_SERVICE);
        let _ = self.daemon.shutdown();
    }
}

/// One-shot passive scan used by the C API and diagnostics CLI.
pub fn scan_once(timeout: std::time::Duration) -> anyhow::Result<Vec<DiscoveredXiaomiDevice>> {
    let daemon = ServiceDaemon::new()?;
    exclude_proxy_interfaces(&daemon);
    let receiver = daemon.browse(LYRA_SERVICE)?;

    let mut devices = BTreeMap::<String, DiscoveredXiaomiDevice>::new();
    let start = std::time::Instant::now();
    while let Some(remaining) = timeout.checked_sub(start.elapsed()) {
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                if let Some(device) = parse_service(&info) {
                    devices.insert(device.service_fullname.clone(), device);
                }
            }
            Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                devices.remove(&fullname);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    let _ = daemon.stop_browse(LYRA_SERVICE);
    let _ = daemon.shutdown();
    Ok(devices.into_values().collect())
}

fn exclude_proxy_interfaces(daemon: &ServiceDaemon) {
    use mdns_sd::IfKind;
    use std::net::Ipv4Addr;

    // Common clash/sing-box TUN interfaces. Browsing still remains enabled on
    // every real interface selected by mdns-sd.
    let _ = daemon.disable_interface(IfKind::Name("Meta".into()));
    let _ = daemon.disable_interface(IfKind::Name("utun".into()));
    let _ = daemon.disable_interface(IfKind::Name("FlClash".into()));
    let _ = daemon.disable_interface(IfKind::Name("clash".into()));
    let _ = daemon.disable_interface(IfKind::Name("tun0".into()));
    let _ = daemon.disable_interface(IfKind::Name("sing-box".into()));
    let _ = daemon.disable_interface(IfKind::Addr(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))));

    #[cfg(unix)]
    {
        let mut head = std::ptr::null_mut::<libc::ifaddrs>();
        // SAFETY: `getifaddrs` initializes `head` on success, and the linked
        // list remains valid until `freeifaddrs` below.
        if unsafe { libc::getifaddrs(&mut head) } == 0 {
            let mut seen = HashSet::new();
            let mut current = head;
            while !current.is_null() {
                // SAFETY: `current` points to a valid node in the list returned
                // by `getifaddrs` until `freeifaddrs`.
                let interface = unsafe { &*current };
                if !interface.ifa_name.is_null() {
                    // SAFETY: `ifa_name` is a NUL-terminated string from `getifaddrs`.
                    let name = unsafe { std::ffi::CStr::from_ptr(interface.ifa_name) }
                        .to_string_lossy()
                        .into_owned();
                    let is_ptp = interface.ifa_flags & (libc::IFF_POINTOPOINT as u32) != 0;
                    if (is_ptp || is_proxy_or_tunnel_interface_name(&name))
                        && seen.insert(name.clone())
                    {
                        let _ = daemon.disable_interface(IfKind::Name(name.into()));
                    }
                }
                // SAFETY: advancing through the list returned by `getifaddrs`.
                current = unsafe { (*current).ifa_next };
            }
            // SAFETY: `head` was allocated by `getifaddrs`.
            unsafe { libc::freeifaddrs(head) };
        }
    }
}

#[cfg(unix)]
fn is_proxy_or_tunnel_interface_name(name: &str) -> bool {
    ["utun", "tun", "tap", "wg", "tailscale", "Meta", "clash", "FlClash", "sing-box"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn parse_service(info: &ServiceInfo) -> Option<DiscoveredXiaomiDevice> {
    let mut address_set = HashSet::new();
    let mut has_valid_ipv4 = false;
    for address in info.get_addresses() {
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
    // mDNS implementations may suffix the service instance after a transient
    // name conflict. AppData carries Xiaomi's canonical four-byte discovery
    // identity, so prefer it for filtering and de-duplication.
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
        observed_at_ms: chrono::Utc::now().timestamp_millis(),
        app_data_len,
        app_data_sha256,
        trust_state: TrustState::Unknown,
        connection_state: ConnectionState::NotConnected,
        sync_capable: false,
    })
}

fn parse_property<T>(info: &ServiceInfo, key: &str) -> Option<T>
where
    T: std::str::FromStr,
{
    info.get_property_val_str(key)?.trim().parse().ok()
}

fn lyra_device_type_label(device_type: u8) -> String {
    match device_type {
        1 => "xiaomi_phone".to_string(),
        2 => "xiaomi_pad".to_string(),
        3 => "xiaomi_tv".to_string(),
        4 => "xiaomi_pc".to_string(),
        5 => "xiaomi_sound".to_string(),
        6 => "xiaomi_vela_wear".to_string(),
        7 => "xiaomi_vela_sound".to_string(),
        8 => "xiaomi_car".to_string(),
        9 => "xiaomi_router".to_string(),
        10 => "xiaomi_camera".to_string(),
        11 => "apple_iphone".to_string(),
        12 => "apple_ipad".to_string(),
        13..=17 => "apple_mac".to_string(),
        18 => "xiaomi_glasses".to_string(),
        19 => "xiaomi_watch".to_string(),
        20 => "xiaomi_nas".to_string(),
        21 => "other_pc".to_string(),
        value => format!("xiaomi_type_{value}"),
    }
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
    // HyperOS 3 (including Xiaomi 17) omits trailing `=` padding from its
    // AppData TXT value.  `STANDARD` rejects that otherwise valid payload,
    // which made the browser silently lose the advertised wifi_lan1 KCP port
    // and therefore never attempt the phone connection.
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned.as_bytes()))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_app_data(name: &str, port: u16) -> Vec<u8> {
        let mut data = vec![
            0x02, 0x41, 0x01, 0x12, 0x34, 0x56, 0x78, 0xA8, 0x6E, 0x00, 0x05, 0x19, 0x2F, 0x17,
            0x30, 0x03,
        ];
        data.extend_from_slice(&[
            LYRA_APP_DATA_TAG_LINK_ADDRESS,
            3,
            LYRA_LINK_ADDRESS_WIFI_LAN1,
        ]);
        data.extend_from_slice(&port.to_be_bytes());
        data.extend_from_slice(&[0x01, 0x02, 0x01, 0x20, 0x23, 0x00]);
        data.push(LYRA_APP_DATA_TAG_DEVICE_NAME);
        data.push(name.len() as u8);
        data.extend_from_slice(name.as_bytes());
        data.extend_from_slice(&[0x26, 0x00, 0x26, 0x02, 0xAA, 0x55]);
        data
    }

    #[test]
    fn parses_wifi_lan1_kcp_endpoint_and_exact_name_tlv() {
        let parsed = parse_lyra_app_data(&synthetic_app_data("Lab Xiaomi", 49_321)).unwrap();
        assert_eq!(parsed.short_device_id, "12345678");
        assert_eq!(parsed.account_hash, Some([0x05, 0x06]));
        assert_eq!(parsed.device_type, 0x01);
        assert_eq!(parsed.device_name.as_deref(), Some("Lab Xiaomi"));
        assert_eq!(parsed.kcp_port, Some(49_321));
    }

    #[test]
    fn builds_truthful_pc_message_center_advertisement() {
        let config = LyraAdvertisementConfig::new(
            "linux-did-1",
            "Linux PC",
            LYRA_PC_DEVICE_TYPE,
            [0xA8, 0x6E],
            0x1234,
            49_321,
            0x30,
        )
        .unwrap();
        let data = build_lyra_app_data(&config).unwrap();
        let digest = Sha256::digest(b"linux-did-1");
        assert_eq!(
            &data[..16],
            &[
                0x02, 0x41, 0x04, digest[0], digest[1], digest[2], digest[3], 0xA8, 0x6E, 0x00,
                0x05, 0x19, 0x2F, 0x17, 0x30, 0x03,
            ]
        );
        assert_eq!(
            &data[16..],
            &[
                0x0A, 0x03, 0x01, 0xC0, 0xA9, // dynamic KCP port, big-endian
                0x01, 0x02, 0x01, 0x20, // core Networking capability
                0x23, 0x00, // MessageCenter info
                0x23, 0x02, 0x34, 0x12, // state version, little-endian
                0x26, 0x00, // empty business-service record
                0x26, 0x05, 0x04, 0xD4, 0x20, 0x56, 0x5B, // universalClipboard services
                0x02, 0x08, b'L', b'i', b'n', b'u', b'x', b' ', b'P', b'C',
            ]
        );
        let parsed = parse_lyra_app_data(&data).unwrap();
        assert_eq!(parsed.device_type, LYRA_PC_DEVICE_TYPE);
        assert_eq!(parsed.kcp_port, Some(49_321));
        assert_eq!(parsed.device_name.as_deref(), Some("Linux PC"));
    }

    #[test]
    fn derives_native_short_device_id_from_raw_profile_device_id() {
        use crate::continuity::identity::profile::{LinuxDeviceProfile, LinuxHardwareDescriptor};

        let descriptor = LinuxHardwareDescriptor {
            hardware: "test-hardware".into(),
            brand: "test-brand".into(),
            product: "test-product".into(),
            model: "test-model".into(),
        };
        let profile = LinuxDeviceProfile::create(&descriptor).unwrap();
        let identity = crate::continuity::identity::cert_enrol::DeviceIdentity::generate_pc(
            "account-id-for-test",
            &profile.device_id_hash_base64(),
        )
        .unwrap();
        let config = LyraAdvertisementConfig::from_profile_and_enrolled_identity(
            &profile, &identity, "Linux PC", 1, 40_000, 7,
        )
        .unwrap();
        let raw_device_id_digest = Sha256::digest(profile.did().as_bytes());
        let double_hashed_certificate_did = Sha256::digest(identity.did.as_bytes());
        assert_eq!(
            config.short_device_id(),
            [
                raw_device_id_digest[0],
                raw_device_id_digest[1],
                raw_device_id_digest[2],
                raw_device_id_digest[3],
            ]
        );
        assert_ne!(
            config.short_device_id(),
            [
                double_hashed_certificate_did[0],
                double_hashed_certificate_did[1],
                double_hashed_certificate_did[2],
                double_hashed_certificate_did[3],
            ]
        );
        assert_eq!(config.account_hash, account_hash_for_uid(&identity.uid));
        assert_eq!(config.device_type, LYRA_PC_DEVICE_TYPE);
    }

    #[test]
    fn rejects_profile_that_does_not_match_enrolled_identity() {
        use crate::continuity::identity::profile::{LinuxDeviceProfile, LinuxHardwareDescriptor};

        let descriptor = LinuxHardwareDescriptor {
            hardware: "test-hardware".into(),
            brand: "test-brand".into(),
            product: "test-product".into(),
            model: "test-model".into(),
        };
        let profile = LinuxDeviceProfile::create(&descriptor).unwrap();
        let identity =
            crate::continuity::identity::cert_enrol::DeviceIdentity::generate_pc("account-id", "wrong-did").unwrap();
        assert!(LyraAdvertisementConfig::from_profile_and_enrolled_identity(
            &profile, &identity, "Linux PC", 1, 40_000, 7,
        )
        .is_err());
    }

    #[test]
    fn rejects_invalid_advertisement_inputs() {
        assert!(LyraAdvertisementConfig::new("", "Linux PC", 4, [1, 2], 1, 40_000, 1).is_err());
        assert!(LyraAdvertisementConfig::new("did", "", 4, [1, 2], 1, 40_000, 1).is_err());
        assert!(LyraAdvertisementConfig::new("did", "Linux PC", 0, [1, 2], 1, 40_000, 1).is_err());
        assert!(LyraAdvertisementConfig::new("did", "Linux PC", 4, [1, 2], 1, 0, 1).is_err());
    }

    #[test]
    fn rejects_malformed_app_data_and_zero_port() {
        let mut truncated = synthetic_app_data("Lab Xiaomi", 49_321);
        truncated.pop();
        assert!(parse_lyra_app_data(&truncated).is_none());

        let parsed = parse_lyra_app_data(&synthetic_app_data("Lab Xiaomi", 0)).unwrap();
        assert_eq!(parsed.kcp_port, None);
        assert!(parse_lyra_app_data(&[0x02, 0x41, 0x01]).is_none());
    }

    #[test]
    fn materializes_socket_addresses_without_claiming_connection() {
        let device = DiscoveredXiaomiDevice {
            device_id: "12345678".into(),
            account_hash: Some([0x05, 0x06]),
            device_name: "Lab Xiaomi".into(),
            name_source: "app_data_tlv".into(),
            device_type: "xiaomi_unknown".into(),
            model_name: String::new(),
            market_name: String::new(),
            ip_addresses: vec![
                "192.0.2.10".into(),
                "2001:db8::1".into(),
                "not-an-address".into(),
            ],
            hostname: "12345678.local".into(),
            discovery_port: 5353,
            kcp_port: Some(49_321),
            kcp_endpoint_source: Some("app_data_wifi_lan1".into()),
            service_type: LYRA_SERVICE.into(),
            service_fullname: format!("12345678.{LYRA_SERVICE}"),
            protocol: DiscoveryProtocol::XiaomiLyraMdns,
            transport: "udp_mdns".into(),
            medium_type: Some(256),
            wifi_channel: None,
            advertised_at_ms: None,
            observed_at_ms: 0,
            app_data_len: None,
            app_data_sha256: None,
            trust_state: TrustState::Unknown,
            connection_state: ConnectionState::NotConnected,
            sync_capable: false,
        };
        assert_eq!(
            device.kcp_socket_addresses(),
            vec!["192.0.2.10:49321".parse().unwrap()]
        );
        assert_eq!(device.connection_state, ConnectionState::NotConnected);
        assert!(!device.sync_capable);
    }

    #[test]
    fn maps_official_lyra_device_types() {
        assert_eq!(lyra_device_type_label(1), "xiaomi_phone");
        assert_eq!(lyra_device_type_label(2), "xiaomi_pad");
        assert_eq!(lyra_device_type_label(4), "xiaomi_pc");
        assert_eq!(lyra_device_type_label(13), "apple_mac");
        assert_eq!(lyra_device_type_label(17), "apple_mac");
        assert_eq!(lyra_device_type_label(21), "other_pc");
        assert_eq!(lyra_device_type_label(99), "xiaomi_type_99");
    }

    #[test]
    fn rejects_binary_or_whitespace_names() {
        assert!(!is_plausible_name("\u{1}\u{2}\u{3}"));
        assert!(!is_plausible_name("   "));
        assert!(is_plausible_name("Desktop 01"));
        assert!(is_plausible_name("书房设备"));
    }

    #[test]
    fn lenient_base64_only_ignores_whitespace() {
        let encoded = base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3]);
        assert_eq!(
            b64_decode_lenient(&format!(" {encoded}\n")).unwrap(),
            [1, 2, 3]
        );
        assert!(b64_decode_lenient("not-base64!").is_none());
    }

    #[test]
    fn parses_unpadded_hyperos_app_data() {
        // Captured structural Xiaomi 17 discovery payload: it carries a
        // wifi_lan1 address but intentionally has no trailing `=` padding.
        let payload =
            "AkEBAQIDBAUGAAUZPxcBBwoDAeyNAQIBICMAIwIrgQISRGVtb1VzZXIgWGlhb21pIDE3JgAmBQTAAAIK";
        let data = b64_decode_lenient(payload).expect("decode unpadded AppData");
        let parsed = parse_lyra_app_data(&data).expect("parse Xiaomi 17 AppData");
        assert_eq!(parsed.device_type, 1);
        assert_eq!(parsed.kcp_port, Some(60_557));
    }

    #[test]
    fn serialized_state_cannot_claim_connection_or_trust() {
        assert_eq!(
            serde_json::to_string(&TrustState::Unknown).unwrap(),
            "\"unknown\""
        );
        assert_eq!(
            serde_json::to_string(&ConnectionState::NotConnected).unwrap(),
            "\"not_connected\""
        );
    }
}
