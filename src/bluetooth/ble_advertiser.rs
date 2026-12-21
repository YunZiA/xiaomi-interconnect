//! Xiaomi HyperOS LE Advertisement builder and BlueZ advertiser.

use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use bluer::adv::{Advertisement, AdvertisementHandle, Type};
use super::bluez_adapter::Adapter;
#[cfg(target_os = "linux")]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(target_os = "linux")]
use std::time::Duration;
#[cfg(target_os = "linux")]
use tracing::{info, warn};

use super::constants::XIAOMI_MANUFACTURER_ID;
#[cfg(target_os = "linux")]
use super::constants::{XIAOMI_BLE_SERVICE_UUID, XIAOMI_BLE_SERVICE_UUID_FCC0};
use std::sync::atomic::{AtomicBool, Ordering};

static EXTENDED_ADV_SUPPORTED: AtomicBool = AtomicBool::new(false);

/// 本次运行中扩展广播是否真的可用。
///
/// Windows：由 `IsExtendedAdvertisingSupported` 初始化，扩展广播启动失败时降级为 false；
/// Linux：只在“带 0xFCC0 服务数据的长广播”注册成功后才为 true（BlueZ 决定能否发出去）。
pub fn extended_advertisement_supported_runtime() -> bool {
    EXTENDED_ADV_SUPPORTED.load(Ordering::Acquire)
}
/// Builder for Xiaomi 0x038F manufacturer payload according to HyperOS `MiConnectAdvData`.
#[derive(Debug, Clone)]
pub struct XiaomiAdvPayloadBuilder {
    pub version_major: u8,
    pub version_minor: u8,
    pub device_type: u8,
    pub id_hash: [u8; 4],
    pub uid_hash: Option<[u8; 2]>,
    pub device_name: Option<String>,
    pub apps_data: Vec<u8>,
    pub fcc0_service_data: Option<Vec<u8>>,
}
impl XiaomiAdvPayloadBuilder {
    pub fn new(device_type: u8, id_hash: [u8; 4]) -> Self {
        Self {
            version_major: 2,
            version_minor: 0,
            device_type,
            id_hash,
            uid_hash: None,
            device_name: None,
            apps_data: Vec::new(),
            fcc0_service_data: None,
        }
    }

    pub fn with_uid_hash(mut self, uid_hash: [u8; 2]) -> Self {
        self.uid_hash = Some(uid_hash);
        self
    }

    pub fn with_device_name(mut self, name: impl Into<String>) -> Self {
        self.device_name = Some(name.into());
        self
    }

    pub fn with_fcc0_service_data(mut self, data: Vec<u8>) -> Self {
        self.fcc0_service_data = Some(data);
        self
    }

    /// Build the binary TLV payload for Xiaomi Manufacturer Data (0x038F).
    ///
    /// Layout (`MiConnectAdvData.java`, `f1.java`):
    /// - Header:          [tlv_body.len() as u8, 0x11]
    /// - Tag 0 (Version): [0x10][(major << 4) | minor]
    /// - Tag 1 (Apps):    [0x11]
    /// - Tag 2 (Flags):   [0x22]
    /// - Tag 4 (IdHash):  [0x44][4 bytes id_hash]
    /// - Tag 5 (DevType): [device_type << 4 | 0x05] or [0xD5, device_type - 16]
    /// - Tag 9 (UidHash): [0x29][2 bytes uid_hash] (if present)
    /// - Tag 7 (AppsData):[len << 4 | 0x07][bytes] or [0x07, len][bytes] (if non-empty)
    /// - Tag 3 (Name):    [len << 4 | 0x03][name_utf8] (if present and fits)
    pub fn build(&self) -> Vec<u8> {
        let mut tlv_body = Vec::with_capacity(32);

        // Tag 0: Version (1-byte packed nibble: major in high nibble, minor in low nibble)
        tlv_body.push(0x10);
        tlv_body.push(((self.version_major & 0x0F) << 4) | (self.version_minor & 0x0F));

        // Tag 1: Apps (4-bit app bitmap = 1, 0 extra bytes)
        tlv_body.push(0x11);

        // Tag 2: Flags (flags nibble = 2, 0 extra bytes)
        tlv_body.push(0x22);

        // Tag 4: Discovery ID / ID Hash (4 bytes)
        tlv_body.push(0x44);
        tlv_body.extend_from_slice(&self.id_hash);

        // Tag 5: Device Type
        if self.device_type < 16 && self.device_type != 13 && self.device_type != 14 {
            tlv_body.push(((self.device_type << 4) & 0xF0) | 0x05);
        } else {
            tlv_body.push(0xD5);
            tlv_body.push(self.device_type.saturating_sub(16));
        }

        // Tag 9: Account UID Hash (2 bytes)
        if let Some(uid_hash) = self.uid_hash {
            tlv_body.push(0x29);
            tlv_body.extend_from_slice(&uid_hash);
        }

        // Tag 7: AppsData
        if !self.apps_data.is_empty() {
            let len = self.apps_data.len();
            if len <= 15 {
                tlv_body.push(((len as u8) << 4) | 0x07);
            } else {
                tlv_body.push(0x07);
                tlv_body.push(len as u8);
            }
            tlv_body.extend_from_slice(&self.apps_data);
        }

        // Tag 3: Device Name (optional, truncated on UTF-8 boundary to fit remaining budget, max 15 bytes)
        if let Some(name) = &self.device_name {
            let max_name_len = 24usize.saturating_sub(tlv_body.len()).min(15);
            if max_name_len > 0 {
                let mut end = name.len().min(max_name_len);
                while end > 0 && !name.is_char_boundary(end) {
                    end -= 1;
                }
                let name_slice = &name.as_bytes()[..end];
                if !name_slice.is_empty() {
                    let tag_header = ((name_slice.len() as u8) << 4) | 0x03;
                    tlv_body.push(tag_header);
                    tlv_body.extend_from_slice(name_slice);
                }
            }
        }

        let mut buf = Vec::with_capacity(2 + tlv_body.len());
        buf.push(tlv_body.len() as u8);
        buf.push(0x11);
        buf.extend_from_slice(&tlv_body);
        buf
    }
}

/// Build a complete 0xFCC0 BLE 5.0 extended advertisement serviceData vector.
pub fn build_fcc0_service_data(
    id_hash: [u8; 4],
    uid_hash: [u8; 2],
    device_name: &str,
    a2_payload: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(64 + a2_payload.len());
    buf.push(0x03);
    buf.push(0x49);
    buf.push(0x04); // 4 = PC
    buf.extend_from_slice(&id_hash);
    buf.extend_from_slice(&uid_hash);
    buf.extend_from_slice(&[
        0x09, 0xdb, 0x3f, 0x00, 0x34, 0x11, 0x07, 0x01, 0x01, 0x10, 0xa3, 0x03, 0x00, 0xcf, 0x8e,
    ]);
    let mut end = device_name.len().min(15);
    while end > 0 && !device_name.is_char_boundary(end) {
        end -= 1;
    }
    let name_slice = &device_name.as_bytes()[..end];
    if !name_slice.is_empty() {
        buf.push(0x20 | (name_slice.len() as u8 & 0x0F));
        buf.extend_from_slice(name_slice);
    }
    let effective_a2: &[u8] = if a2_payload.is_empty() {
        &[0x00, 0x00, 0x27, 0x02, 0x00, 0x00, 0x00, 0x00]
    } else {
        a2_payload
    };
    buf.push(0xA2); // Tag 0xA2
    buf.push(effective_a2.len() as u8);
    buf.extend_from_slice(effective_a2);
    buf.extend_from_slice(&[
        0xA6, 0x06, 0x00, 0x04, 0x1A, 0xA5, 0x70, 0xCD, 0xB1, 0x02, 0x01, 0x01,
    ]);
    buf
}

/// Active Xiaomi BLE Advertisement handle.

/// Implements `Lj1/b;` (`BleSecurity`) from the MiShare APK:
/// P-256 ECDH over X.509 SPKI Base64 public keys -> 32-byte shared secret -> AES-256-CTR with IV `"0102030405060708"`.
pub struct MiShareBleSecurity {
    aes_key: [u8; 32],
}

impl MiShareBleSecurity {
    /// X.509 `SubjectPublicKeyInfo` DER 的 Base64（`Lj1/b;->h`）。
    pub fn encode_public_key_spki_b64(secret: &p256::SecretKey) -> String {
        use p256::pkcs8::EncodePublicKey;
        let der = secret
            .public_key()
            .to_public_key_der()
            .expect("P-256 public key is always encodable as SPKI");
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            der.as_bytes(),
        )
    }

    /// ECDH(本机私钥, 对端 SPKI) → 32 字节共享密钥（直接作为 AES-256 key）。
    pub fn from_secret_and_peer(
        local_secret: &p256::SecretKey,
        peer_spki_b64: &str,
    ) -> Result<Self> {
        use p256::pkcs8::DecodePublicKey;
        let der = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            peer_spki_b64.trim(),
        )
        .context("MiShare peer SPKI is not valid Base64")?;
        let peer = p256::PublicKey::from_public_key_der(&der)
            .context("MiShare peer SPKI is not a P-256 SubjectPublicKeyInfo")?;
        let shared = p256::ecdh::diffie_hellman(local_secret.to_nonzero_scalar(), peer.as_affine());
        let mut aes_key = [0u8; 32];
        aes_key.copy_from_slice(shared.raw_secret_bytes().as_slice());
        Ok(Self { aes_key })
    }

    /// AES-256-CTR 解密（Base64 密文 → UTF-8 明文）。
    pub fn decrypt_str(&self, ciphertext_b64: &str) -> Result<String> {
        use aes::cipher::{KeyIvInit, StreamCipher};
        let mut bytes = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            ciphertext_b64.trim(),
        )
        .context("MiShare ciphertext is not valid Base64")?;
        let mut cipher = ctr::Ctr128BE::<aes::Aes256>::new(&self.aes_key.into(), &MISHARE_CTR_IV.into());
        cipher.apply_keystream(&mut bytes);
        String::from_utf8(bytes).context("MiShare plaintext is not valid UTF-8")
    }
}

/// MiShare APK 固定的 AES-CTR IV（`Lj1/b;`）。
const MISHARE_CTR_IV: [u8; 16] = *b"0102030405060708";

/// `serde` 跳过零值的辅助函数（MiShare P2P JSON 的紧凑编码）。
fn is_zero_i32(value: &i32) -> bool {
    *value == 0
}

/// Encode a P-256 secret key's public key as X.509 SPKI Base64 (`Lj1/b;->h`).
pub fn build_spki_public_key_b64(secret: &p256::SecretKey) -> String {
    MiShareBleSecurity::encode_public_key_spki_b64(secret)
}

/// Represents `com.miui.mishare.connectivity.P2pInfo` JSON exchanged over GATT `0x9953` / `0x9954`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct MiShareP2pInfo {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mac: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub port: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub freq: i32,
    #[serde(rename = "G", default, skip_serializing_if = "is_zero_i32")]
    pub guiding_network_type: i32,
    #[serde(rename = "M", default, skip_serializing_if = "is_zero_i32")]
    pub main_network_type: i32,
    #[serde(rename = "P", default, skip_serializing_if = "is_zero_i32")]
    pub protocol_type: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssid: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub psk: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default)]
    pub transfer_mode: i32,
}

impl MiShareP2pInfo {

    /// Decrypt `ssid`, `psk`, and `mac` in-place using `local_secret` (`Lh1/d;->a`).
    pub fn decrypt(&mut self, local_secret: &p256::SecretKey) -> Result<()> {
        if !self.key.trim().is_empty() {
            let sec = MiShareBleSecurity::from_secret_and_peer(local_secret, &self.key)?;
            if !self.ssid.is_empty() {
                self.ssid = sec.decrypt_str(&self.ssid)?;
            }
            if !self.psk.is_empty() {
                self.psk = sec.decrypt_str(&self.psk)?;
            }
            if !self.mac.is_empty() {
                self.mac = sec.decrypt_str(&self.mac)?;
            }
        }
        Ok(())
    }

}
#[cfg(target_os = "linux")]
pub struct BleAdvertiser {
    handle: Option<AdvertisementHandle>,
}

#[cfg(target_os = "linux")]
impl BleAdvertiser {
    fn build_xiaomi_adv(payload_builder: &XiaomiAdvPayloadBuilder) -> (Advertisement, bool) {
        let is_extended = payload_builder.fcc0_service_data.is_some();
        let mut service_uuids = BTreeSet::new();
        if !is_extended {
            service_uuids.insert(XIAOMI_BLE_SERVICE_UUID);
        } else {
            service_uuids.insert(XIAOMI_BLE_SERVICE_UUID_FCC0);
        }

        let mut service_data = BTreeMap::new();
        if let Some(fcc0) = &payload_builder.fcc0_service_data {
            service_data.insert(XIAOMI_BLE_SERVICE_UUID_FCC0, fcc0.clone());
        }
        let mut manufacturer_data = BTreeMap::new();
        if !is_extended {
            let payload = payload_builder.build();
            manufacturer_data.insert(XIAOMI_MANUFACTURER_ID, payload);
        }

        let secondary_channel = None;

        let adv = Advertisement {
            advertisement_type: Type::Peripheral,
            service_uuids,
            service_data,
            manufacturer_data,
            discoverable: Some(true),
            local_name: if !is_extended {
                payload_builder.device_name.clone()
            } else {
                None
            },
            timeout: Some(Duration::from_secs(0)), // continuous
            min_interval: Some(Duration::from_millis(40)),
            max_interval: Some(Duration::from_millis(100)),
            secondary_channel,
            ..Default::default()
        };

        (adv, is_extended)
    }

    /// Linux legacy 广播：0xFDAA 服务 UUID + 0x038F 厂商数据 + 本地名，31 字节以内。
    fn build_legacy_adv(payload_builder: &XiaomiAdvPayloadBuilder) -> Advertisement {
        let mut service_uuids = BTreeSet::new();
        service_uuids.insert(XIAOMI_BLE_SERVICE_UUID);
        let mut manufacturer_data = BTreeMap::new();
        manufacturer_data.insert(XIAOMI_MANUFACTURER_ID, payload_builder.build());
        Advertisement {
            advertisement_type: Type::Peripheral,
            service_uuids,
            service_data: BTreeMap::new(),
            manufacturer_data,
            discoverable: Some(true),
            local_name: payload_builder.device_name.clone(),
            timeout: Some(Duration::from_secs(0)),
            min_interval: Some(Duration::from_millis(40)),
            max_interval: Some(Duration::from_millis(100)),
            secondary_channel: None,
            ..Default::default()
        }
    }

    /// Register an LE Advertisement with BlueZ.
    pub async fn start(
        adapter: &Adapter,
        payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<Self> {
        let (adv, is_extended) = Self::build_xiaomi_adv(payload_builder);
        info!("Registering Xiaomi BLE Advertisement with BlueZ (extended={is_extended})");
        match adapter.advertise(adv).await {
            Ok(handle) => {
                EXTENDED_ADV_SUPPORTED.store(is_extended, Ordering::Release);
                Ok(Self {
                    handle: Some(handle),
                })
            }
            Err(err) if is_extended => {
                // BlueZ/内核不支持长广播时，退回 legacy（只发厂商数据 + 本地名），
                // 至少保证手机能发现 PC；A2 剪贴板载荷改走 GATT 拉取。
                warn!(?err, "扩展广播注册失败，回退到 legacy 广播（不含 A2 剪贴板载荷）");
                let legacy = Self::build_legacy_adv(payload_builder);
                let handle = adapter
                    .advertise(legacy)
                    .await
                    .context("Failed to register legacy BLE advertisement with BlueZ")?;
                EXTENDED_ADV_SUPPORTED.store(false, Ordering::Release);
                Ok(Self {
                    handle: Some(handle),
                })
            }
            Err(err) => Err(err).context("Failed to register BLE advertisement with BlueZ"),
        }
    }

    pub async fn stop(&mut self) {
        let h = self.handle.take();
        if h.is_some() {
            info!("Unregistering Xiaomi BLE Advertisement");
            drop(h);
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    /// Update or replace current advertisement with updated payload.
    pub async fn update(
        &mut self,
        adapter: &Adapter,
        payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<()> {
        self.stop().await;

        let (adv, is_extended) = Self::build_xiaomi_adv(payload_builder);

        let mut last_err = None;
        for attempt in 0..4 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
            }
            info!("Registering Xiaomi BLE Advertisement with BlueZ (extended={is_extended})");
            match adapter.advertise(adv.clone()).await {
                Ok(h) => {
                    self.handle = Some(h);
                    return Ok(());
                }
                Err(err) => {
                    warn!(attempt, ?err, "Failed to register BLE advertisement, retrying...");
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.map(Into::into).unwrap_or_else(|| anyhow::anyhow!("Failed to register BLE advertisement")))
    }
}

#[cfg(target_os = "linux")]
impl Drop for BleAdvertiser {
    fn drop(&mut self) {
        if self.handle.is_some() {
            warn!("BleAdvertiser dropped without explicit stop");
        }
    }
}
#[cfg(target_os = "windows")]
pub struct BleAdvertiser {
    publisher: Option<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementPublisher>,
}

#[cfg(target_os = "windows")]
impl BleAdvertiser {
    pub async fn start(
        adapter: &Adapter,
        payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<Self> {
        crate::bluetooth::winrt::ensure_com_initialized();
        let extended_possible = adapter
            .winrt()
            .IsExtendedAdvertisingSupported()
            .unwrap_or(false);
        EXTENDED_ADV_SUPPORTED.store(extended_possible, Ordering::Release);

        // 0xFCC0 服务数据（A2 剪贴板载荷）约 46 字节起，legacy 31 字节装不下。
        if payload_builder.fcc0_service_data.is_some() && extended_possible {
            match build_publisher(payload_builder) {
                Ok(publisher) => match publisher.Start() {
                    Ok(()) => {
                        EXTENDED_ADV_SUPPORTED.store(true, Ordering::Release);
                        tracing::info!("WinRT 扩展广播已启动（含 0xFCC0 服务数据）");
                        return Ok(Self {
                            publisher: Some(publisher),
                        });
                    }
                    Err(err) => {
                        tracing::warn!(?err, "WinRT 扩展广播启动失败，回退到 legacy 厂商数据");
                        EXTENDED_ADV_SUPPORTED.store(false, Ordering::Release);
                    }
                },
                Err(err) => {
                    tracing::warn!(?err, "WinRT 扩展广播构造失败，回退到 legacy 厂商数据");
                    EXTENDED_ADV_SUPPORTED.store(false, Ordering::Release);
                }
            }
        }

        // legacy：只发 0x038F 厂商数据（build() 已把总长压到 26 字节以内）。
        let publisher = build_legacy_publisher(payload_builder)?;
        publisher.Start()?;
        tracing::info!("WinRT legacy 广播已启动（仅厂商数据，无 A2 剪贴板载荷）");
        Ok(Self {
            publisher: Some(publisher),
        })
    }

    pub async fn stop(&mut self) {
        if let Some(publisher) = self.publisher.take() {
            let _ = publisher.Stop();
        }
    }

    pub async fn update(
        &mut self,
        adapter: &Adapter,
        payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<()> {
        self.stop().await;
        *self = Self::start(adapter, payload_builder).await?;
        Ok(())
    }
}

#[cfg(target_os = "windows")]
impl Drop for BleAdvertiser {
    fn drop(&mut self) {
        if let Some(publisher) = self.publisher.take() {
            let _ = publisher.Stop();
        }
    }
}

/// 只含 0x038F 厂商数据的 legacy 广播（≤31 字节）。
#[cfg(target_os = "windows")]
fn build_legacy_publisher(
    payload_builder: &XiaomiAdvPayloadBuilder,
) -> Result<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementPublisher> {
    build_publisher_with(payload_builder, false)
}

/// 含 0xFCC0 服务数据的扩展广播（需要 `SetUseExtendedAdvertisement`）。
#[cfg(target_os = "windows")]
fn build_publisher(
    payload_builder: &XiaomiAdvPayloadBuilder,
) -> Result<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementPublisher> {
    build_publisher_with(payload_builder, true)
}

#[cfg(target_os = "windows")]
fn build_publisher_with(
    payload_builder: &XiaomiAdvPayloadBuilder,
    include_service_data: bool,
) -> Result<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementPublisher> {
    use windows::Devices::Bluetooth::Advertisement::{
        BluetoothLEAdvertisementDataSection, BluetoothLEAdvertisementDataTypes,
        BluetoothLEAdvertisementPublisher, BluetoothLEManufacturerData,
    };
    use windows::Storage::Streams::DataWriter;

    let publisher = BluetoothLEAdvertisementPublisher::new()?;
    let adv = publisher.Advertisement()?;

    let payload = payload_builder.build();
    let writer = DataWriter::new()?;
    writer.WriteBytes(&payload)?;
    let buffer = writer.DetachBuffer()?;
    let manufacturer = BluetoothLEManufacturerData::Create(XIAOMI_MANUFACTURER_ID, &buffer)?;
    adv.ManufacturerData()?.Append(&manufacturer)?;

    if include_service_data {
        if let Some(fcc0) = &payload_builder.fcc0_service_data {
            let mut data = Vec::with_capacity(2 + fcc0.len());
            data.extend_from_slice(&[0xC0, 0xFC]); // 0xFCC0 小端
            data.extend_from_slice(fcc0);
            let writer = DataWriter::new()?;
            writer.WriteBytes(&data)?;
            let buffer = writer.DetachBuffer()?;
            let section = BluetoothLEAdvertisementDataSection::Create(
                BluetoothLEAdvertisementDataTypes::ServiceData16BitUuids()?,
                &buffer,
            )?;
            adv.DataSections()?.Append(&section)?;
            // 服务数据 + 厂商数据已超 legacy 31 字节上限，显式启用扩展广播。
            publisher.SetUseExtendedAdvertisement(true)?;
        }
    }
    Ok(publisher)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub struct BleAdvertiser;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl BleAdvertiser {
    pub async fn start(
        _adapter: &Adapter,
        _payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<Self> {
        anyhow::bail!("Bluetooth LE advertiser is not supported on this platform")
    }
    pub async fn stop(&mut self) {}
    pub async fn update(
        &mut self,
        _adapter: &Adapter,
        _payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<()> {
        anyhow::bail!("Bluetooth LE advertiser is not supported on this platform")
    }
}

