//! Xiaomi HyperOS LE Advertisement builder and BlueZ advertiser.
#![cfg_attr(not(target_os = "linux"), allow(unused_imports, dead_code))]

use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use bluer::adv::{Advertisement, AdvertisementHandle, Type};
use super::bluez_adapter::Adapter;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tracing::{info, warn};

use super::constants::{
    XIAOMI_BLE_SERVICE_UUID, XIAOMI_BLE_SERVICE_UUID_FCC0, XIAOMI_MANUFACTURER_ID,
};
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

    pub fn with_apps_data(mut self, data: Vec<u8>) -> Self {
        self.apps_data = data;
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

/// Build MiShare (互传联盟) PC ability packet for Manufacturer Data 0x038F (911).
/// Matches Xiaomi `PCBlePacketHelper.getPCAbilityData` and `d2.c.b`.
pub fn build_mishare_pc_ability_packet(device_name: &str, device_id_short: u16) -> Vec<u8> {
    let mut name = device_name.to_string();
    while name.len() > 12 {
        name.pop();
    }
    let name_bytes = name.as_bytes();
    let name_len = name_bytes.len();
    let total_len = name_len + 12;
    let mut buf = Vec::with_capacity(total_len + 1);

    buf.push(total_len as u8); // byte 0: total length excluding byte 0
    buf.push(0x11);            // byte 1: 17
    buf.push(0x00);            // byte 2: 0
    buf.push(0x11);            // byte 3: 17
    buf.push(0x12);            // byte 4: 18
    buf.push(((name_len as u8) << 4) | 0x03); // byte 5: Tag 3 (Name), length in upper nibble
    buf.extend_from_slice(name_bytes);        // bytes 6..6+name_len: UTF-8 name bytes

    buf.push(0x24);            // Tag 4 (DeviceCode), len 2
    buf.push((device_id_short & 0xFF) as u8);
    buf.push(((device_id_short >> 8) & 0xFF) as u8);

    buf.push(0x38);            // Tag 8 (Capabilities/App0), len 3
    buf.push(0x08);            // Wi-Fi STA only, NO P2P (bit 6 cleared)
    buf.push(0x78);            // Features
    buf.push(0x00);            // Vendor code offset

    buf
}

/// Builds the dynamic 16-bit Service UUID `0000<b0><b1>-0000-1000-8000-00805f9b34fb`
/// used by `Lh1/d;->c(BB)` (`PCBlePacketHelper`) in the MiShare APK.
pub fn build_pc_service_uuid_16(high_byte: u8, low_byte: u8) -> uuid::Uuid {
    let short = u16::from_be_bytes([low_byte, high_byte]) as u128;
    uuid::Uuid::from_u128((short << 96) | 0x0000_0000_1000_8000_00805f9b34fb)
}

/// Builds the 27-byte MiShare PC scan-response ServiceData payload (`Lh1/d;->g` in APK):
/// - `bytes[0..10]`: right-aligned `id_bytes` (up to 10 bytes)
/// - `bytes[10..26]`: UTF-8 `device_name` (if > 15 bytes, truncated on a valid UTF-8 boundary + `'\t'`)
/// - `bytes[26]`: `0x01`
pub fn build_pc_scan_response_service_data(id_bytes: &[u8], device_name: &str) -> [u8; 27] {
    let mut out = [0u8; 27];
    let id_take = id_bytes.len().min(10);
    let id_start = 10 - id_take;
    out[id_start..10].copy_from_slice(&id_bytes[..id_take]);

    let name_bytes = if device_name.len() > 15 {
        let mut end = 15;
        while end > 0 && !device_name.is_char_boundary(end) {
            end -= 1;
        }
        let mut truncated = device_name[..end].as_bytes().to_vec();
        truncated.push(b'\t');
        truncated
    } else {
        device_name.as_bytes().to_vec()
    };
    let name_take = name_bytes.len().min(16);
    out[10..10 + name_take].copy_from_slice(&name_bytes[..name_take]);
    out[26] = 1;
    out
}

/// P-256 X.509 SubjectPublicKeyInfo (SPKI) DER prefix for uncompressed 65-byte EC points (26 bytes).
const P256_SPKI_DER_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

/// Fixed 16-byte AES-CTR IV used by `Lj1/b;->i()` (`BleSecurity`) in MiShare APK.
pub const MISHARE_BLE_SECURITY_IV: &[u8; 16] = b"0102030405060708";

/// Implements `Lj1/b;` (`BleSecurity`) from the MiShare APK:
/// P-256 ECDH over X.509 SPKI Base64 public keys -> 32-byte shared secret -> AES-256-CTR with IV `"0102030405060708"`.
pub struct MiShareBleSecurity {
    aes_key: [u8; 32],
    local_public_spki_b64: String,
}

impl MiShareBleSecurity {
    /// Generate a fresh P-256 keypair and derive the shared AES-256 key against `peer_spki_b64`.
    pub fn new_with_peer_public_key(peer_spki_b64: &str) -> Result<Self> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use p256::{
            ecdh::diffie_hellman, elliptic_curve::sec1::ToEncodedPoint, PublicKey as P256PublicKey,
            SecretKey as P256SecretKey,
        };
        use rand::rngs::OsRng;

        let peer_der = STANDARD
            .decode(peer_spki_b64.trim())
            .context("Failed to Base64-decode peer MiShare BLE SPKI public key")?;
        let sec1_bytes = if peer_der.len() == 91 && peer_der.starts_with(&P256_SPKI_DER_PREFIX) {
            &peer_der[26..]
        } else {
            &peer_der[..]
        };
        let peer_pub = P256PublicKey::from_sec1_bytes(sec1_bytes)
            .map_err(|_| anyhow::anyhow!("Invalid peer P-256 public key in MiShare BleSecurity"))?;

        let local_secret = P256SecretKey::random(&mut OsRng);
        let local_pub_sec1 = local_secret.public_key().to_encoded_point(false);
        let mut local_spki = Vec::with_capacity(91);
        local_spki.extend_from_slice(&P256_SPKI_DER_PREFIX);
        local_spki.extend_from_slice(local_pub_sec1.as_bytes());

        let shared = diffie_hellman(local_secret.to_nonzero_scalar(), peer_pub.as_affine());
        let mut aes_key = [0u8; 32];
        aes_key.copy_from_slice(shared.raw_secret_bytes().as_slice());

        Ok(Self {
            aes_key,
            local_public_spki_b64: STANDARD.encode(local_spki),
        })
    }

    /// Construct from an existing local `P256SecretKey` and peer SPKI Base64 public key.
    pub fn from_secret_and_peer(
        local_secret: &p256::SecretKey,
        peer_spki_b64: &str,
    ) -> Result<Self> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use p256::{
            ecdh::diffie_hellman, elliptic_curve::sec1::ToEncodedPoint, PublicKey as P256PublicKey,
        };

        let peer_der = STANDARD
            .decode(peer_spki_b64.trim())
            .context("Failed to Base64-decode peer MiShare BLE SPKI public key")?;
        let sec1_bytes = if peer_der.len() == 91 && peer_der.starts_with(&P256_SPKI_DER_PREFIX) {
            &peer_der[26..]
        } else {
            &peer_der[..]
        };
        let peer_pub = P256PublicKey::from_sec1_bytes(sec1_bytes)
            .map_err(|_| anyhow::anyhow!("Invalid peer P-256 public key in MiShare BleSecurity"))?;
        let local_pub_sec1 = local_secret.public_key().to_encoded_point(false);
        let mut local_spki = Vec::with_capacity(91);
        local_spki.extend_from_slice(&P256_SPKI_DER_PREFIX);
        local_spki.extend_from_slice(local_pub_sec1.as_bytes());

        let shared = diffie_hellman(local_secret.to_nonzero_scalar(), peer_pub.as_affine());
        let mut aes_key = [0u8; 32];
        aes_key.copy_from_slice(shared.raw_secret_bytes().as_slice());

        Ok(Self {
            aes_key,
            local_public_spki_b64: STANDARD.encode(local_spki),
        })
    }

    pub fn encode_public_key_spki_b64(secret: &p256::SecretKey) -> String {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use p256::elliptic_curve::sec1::ToEncodedPoint;
        let pt = secret.public_key().to_encoded_point(false);
        let mut spki = Vec::with_capacity(91);
        spki.extend_from_slice(&P256_SPKI_DER_PREFIX);
        spki.extend_from_slice(pt.as_bytes());
        STANDARD.encode(spki)
    }

    pub fn local_public_key_b64(&self) -> &str {
        &self.local_public_spki_b64
    }

    /// Encrypts a UTF-8 field with AES-256-CTR (IV `"0102030405060708"`) and returns Base64 (`Lj1/b;->a`).
    pub fn encrypt_str(&self, plaintext: &str) -> String {
        use aes::Aes256;
        use base64::{engine::general_purpose::STANDARD, Engine};
        use ctr::cipher::{KeyIvInit, StreamCipher};
        type Aes256Ctr = ctr::Ctr128BE<Aes256>;

        let mut buf = plaintext.as_bytes().to_vec();
        let mut cipher = Aes256Ctr::new((&self.aes_key).into(), MISHARE_BLE_SECURITY_IV.into());
        cipher.apply_keystream(&mut buf);
        STANDARD.encode(buf)
    }

    /// Decrypts a Base64 field with AES-256-CTR (IV `"0102030405060708"`) (`Lj1/b;->b`).
    pub fn decrypt_str(&self, ciphertext_b64: &str) -> Result<String> {
        use aes::Aes256;
        use base64::{engine::general_purpose::STANDARD, Engine};
        use ctr::cipher::{KeyIvInit, StreamCipher};
        type Aes256Ctr = ctr::Ctr128BE<Aes256>;

        let mut buf = STANDARD
            .decode(ciphertext_b64.trim())
            .context("Failed to Base64-decode MiShare BleSecurity field")?;
        let mut cipher = Aes256Ctr::new((&self.aes_key).into(), MISHARE_BLE_SECURITY_IV.into());
        cipher.apply_keystream(&mut buf);
        String::from_utf8(buf).context("Decrypted MiShare BleSecurity field is not valid UTF-8")
    }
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

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

impl MiShareP2pInfo {
    /// Encrypt `ssid`, `psk`, and `mac` using peer's EC public key (`Lh1/d;->b`).
    pub fn to_encrypted_bytes(&self, peer_public_key_b64: Option<&str>) -> Result<Vec<u8>> {
        let mut clone = self.clone();
        if let Some(peer_key) = peer_public_key_b64.filter(|s| !s.trim().is_empty()) {
            let sec = MiShareBleSecurity::new_with_peer_public_key(peer_key)?;
            if !clone.ssid.is_empty() {
                clone.ssid = sec.encrypt_str(&clone.ssid);
            }
            if !clone.psk.is_empty() {
                clone.psk = sec.encrypt_str(&clone.psk);
            }
            if !clone.mac.is_empty() {
                clone.mac = sec.encrypt_str(&clone.mac);
            }
            clone.key = sec.local_public_key_b64().to_string();
        }
        Ok(serde_json::to_vec(&clone)?)
    }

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

    /// Parse from JSON bytes and optionally decrypt `ssid`, `psk`, and `mac` (`Lh1/d;->a`).
    pub fn from_bytes_decrypted(
        bytes: &[u8],
        local_secret: Option<&p256::SecretKey>,
    ) -> Result<Self> {
        let mut info: Self = serde_json::from_slice(bytes).context("Failed to parse MiShare P2pInfo JSON")?;
        if let Some(secret) = local_secret {
            info.decrypt(secret)?;
        }
        Ok(info)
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

        let secondary_channel = if is_extended {
            Some(bluer::adv::SecondaryChannel::OneM)
        } else {
            None
        };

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

    /// Register an LE Advertisement with BlueZ.
    pub async fn start(
        adapter: &Adapter,
        payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<Self> {
        let (adv, is_extended) = Self::build_xiaomi_adv(payload_builder);
        info!("Registering Xiaomi BLE Advertisement with BlueZ (extended={is_extended})");
        let handle = adapter
            .advertise(adv)
            .await
            .context("Failed to register BLE advertisement with BlueZ")?;

        Ok(Self {
            handle: Some(handle),
        })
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
#[cfg(not(target_os = "linux"))]
pub struct BleAdvertiser;

#[cfg(not(target_os = "linux"))]
impl BleAdvertiser {
    pub async fn start(
        _adapter: &Adapter,
        _payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<Self> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn stop(&mut self) {}
    pub async fn update(
        &mut self,
        _adapter: &Adapter,
        _payload_builder: &XiaomiAdvPayloadBuilder,
    ) -> Result<()> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_xiaomi_adv_payload() {
        let builder = XiaomiAdvPayloadBuilder::new(0x04, [0x11, 0x22, 0x33, 0x44])
            .with_uid_hash([0xAA, 0xBB])
            .with_device_name("Linux-PC");
        let bytes = builder.build();

        // 2-byte prefix: [tlv_body.len(), 0x11]
        assert_eq!(bytes[0] as usize, bytes.len() - 2);
        assert_eq!(bytes[1], 0x11);

        // Tag 0 (version 2.0 packed nibble)
        assert_eq!(bytes[2], 0x10);
        assert_eq!(bytes[3], 0x20);

        // Tag 1 (Apps) and Tag 2 (Flags)
        assert_eq!(bytes[4], 0x11);
        assert_eq!(bytes[5], 0x22);

        // Tag 4 (id_hash 4 bytes)
        assert_eq!(bytes[6], 0x44);
        assert_eq!(&bytes[7..11], &[0x11, 0x22, 0x33, 0x44]);

        // Tag 5 (device_type 0x04 in upper nibble, 0 extra bytes)
        assert_eq!(bytes[11], 0x45);

        // Tag 9 (uid_hash 2 bytes)
        assert_eq!(bytes[12], 0x29);
        assert_eq!(&bytes[13..15], &[0xAA, 0xBB]);

        // Tag 3 (device_name)
        assert_eq!(bytes[15], (8 << 4) | 0x03);
        assert_eq!(&bytes[16..], b"Linux-PC");
    }

    #[test]
    fn builds_mishare_pc_ability_packet() {
        let pkt = build_mishare_pc_ability_packet("Linux-PC", 0xb94f);
        assert_eq!(pkt[0], (8 + 12) as u8);
        assert_eq!(pkt.len(), 8 + 13);
        assert_eq!(pkt[1], 0x11);
        assert_eq!(pkt[2], 0x00);
        assert_eq!(pkt[3], 0x11);
        assert_eq!(pkt[4], 0x12);
        assert_eq!(pkt[5] & 0x0F, 0x03);
        assert_eq!(&pkt[6..14], b"Linux-PC");
        assert_eq!(pkt[14], 0x24);
        assert_eq!(pkt[17], 0x38);
        assert_eq!(pkt[18], 0x08);
        assert_eq!(pkt[19], 0x78);
        assert_eq!(pkt[20], 0x00);

        let uuid = build_pc_service_uuid_16(0x12, 0x34);
        assert_eq!(
            uuid.to_string(),
            "00003412-0000-1000-8000-00805f9b34fb"
        );
    }

    #[test]
    fn builds_pc_scan_response_and_encrypts_p2p_info() {
        let sd = build_pc_scan_response_service_data(&[1, 2, 3, 4, 5, 6], "MyLinuxDesktopPCName");
        assert_eq!(&sd[4..10], &[1, 2, 3, 4, 5, 6]);
        assert_eq!(sd[25], b'\t');
        assert_eq!(sd[26], 1);

        let receiver_secret = p256::SecretKey::random(&mut rand::rngs::OsRng);
        let receiver_pub_b64 = MiShareBleSecurity::encode_public_key_spki_b64(&receiver_secret);

        let orig = MiShareP2pInfo {
            id: "abcd".to_string(),
            mac: "aa:bb:cc:dd:ee:ff".to_string(),
            port: 14930,
            freq: 5180,
            guiding_network_type: 1,
            main_network_type: 2,
            protocol_type: 1,
            ssid: "DIRECT-XY-MiShare".to_string(),
            psk: "12345678".to_string(),
            key: String::new(),
            transfer_mode: 1,
        };
        let encrypted_json = orig.to_encrypted_bytes(Some(&receiver_pub_b64)).unwrap();
        let decrypted =
            MiShareP2pInfo::from_bytes_decrypted(&encrypted_json, Some(&receiver_secret)).unwrap();
        assert_eq!(decrypted.ssid, orig.ssid);
        assert_eq!(decrypted.psk, orig.psk);
        assert_eq!(decrypted.mac, orig.mac);
        assert_eq!(decrypted.port, 14930);
    }
}
