//! Xiaomi MiPlay Lyra advertisement bitstream codec (`com.xiaomi.miplay.lyra`).
//!
//! Mirrors:
//! - `com.xiaomi.miplay.lan.Constant` (`MI_PLAY_LYRA_URN = "00070727"`)
//! - `com.xiaomi.miplay.lyra.MiPlayTransDataUtil` (`getV1LyraAdvData`, `getMdnsExtendsData`)
//! - `com.xiaomi.miplay.lyra.transfer.LyraAdvCommand` (command type `15`)
//! - `com.xiaomi.miplay.transfer.io.TransferBitOutputStream` / `TransferBitInputStream`
//!
//! Wire layout of `LyraAdvCommand` (22 bytes total):
//! - Byte 0: `commandType` (8 bits) = `15`
//! - Byte 1: `commandLength` (8 bits) = `20` (`ceil(156 bits / 8)`)
//! - Byte 2: `(major_version:4 << 4) | (sub_version:4)`
//! - Bytes 3..5: `device_id` (`u16` BE)
//! - Bytes 5..7: `extra_data` (`u16` BE capability bitmask)
//! - Bytes 7..9: `extra_data_backup` (`u16` BE)
//! - Bytes 9..21: `mac` (96 bits = 12 ASCII hex characters without colons)
//! - Byte 21: `(device_type:4 << 4)` (`3` = TV/Sink for LAN IP selection in `LyraDiscovery.java:83`)

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// NetBus service URN registered by `MiPlayLyraBase.initAsync` (`Constant.java:30`).
pub const MI_PLAY_LYRA_URN: &str = "00070727";

/// Lyra mDNS AppData TLV tag corresponding to service URN `00070727`.
pub const LYRA_MIPLAY_TYPE_FLAG: u8 = 0x27;

/// `MiPlayConstants.COMMAND_TYPE_LYRA_ADV` (`MiPlayConstants.java:7`).
pub const COMMAND_TYPE_LYRA_ADV: u8 = 15;

/// Body length in bytes reported in `AbstractCommand.commandLength` (`(156 + 7) / 8 = 20`).
pub const LYRA_ADV_BODY_LEN: u8 = 20;

/// Total encoded byte length of `LyraAdvCommand` (2-byte header + 20-byte body).
pub const LYRA_ADV_TOTAL_LEN: usize = 22;

/// Capability flags carried in `LyraAdvCommand.extraData` (`LyraAdvCommand.java:10-16`).
pub mod ability {
    pub const SUPPORT_MIRROR_FLOW: u16 = 1;
    pub const SUPPORT_WEAR: u16 = 2;
    pub const SUPPORT_GC_STATION: u16 = 4;
    pub const SUPPORT_PIP: u16 = 16;
    pub const SUPPORT_NOTE: u16 = 32;
    pub const SUPPORT_SCREEN_SAVER: u16 = 64;
    pub const SUPPORT_DISCOVERY_SWITCH: u16 = 128;
}

/// `MiPlayConstants.DEVICE_TYPE_*` values used inside `LyraAdvCommand`.
///
/// Note: `LyraDiscovery.java:83` checks `miPlayDevice.getDeviceType() == 3` to
/// select WLAN LAN IP addresses (`mediumType` 64/128/256/512) instead of P2P-only.
/// This inner field is independent of the outer NetBus `device_type = 4` (PC).
pub mod device_type {
    pub const COMPUTER: u8 = 1;
    pub const PHONE: u8 = 2;
    pub const TV: u8 = 3;
}

/// `SubVersion` values from `MiPlayTransDataUtil.java:72-76`.
pub mod sub_version {
    /// Standard mirror stream without 4K/AES stream encryption.
    pub const V3_PLAIN: u8 = 3;
    /// Enables 4K and 32-byte AES key generation in `MiPlayLyraClient.java:288`.
    pub const V4_ENCRYPT: u8 = 4;
}

/// Bit-packed `LyraAdvCommand` (`commandType = 15`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyraAdvCommand {
    pub major_version: u8,
    pub sub_version: u8,
    pub device_id: u16,
    pub extra_data: u16,
    pub extra_data_backup: u16,
    /// 12-character hex MAC without colons/dashes (e.g. `"AABBCCDDEEFF"`).
    pub mac: String,
    pub device_type: u8,
}

impl LyraAdvCommand {
    /// Construct a default LAN-reachable mirror sink advertisement.
    pub fn new_sink(device_id: u16, wlan_mac: &str) -> Result<Self> {
        let mac = format_mac_compact(wlan_mac)?;
        Ok(Self {
            major_version: 0,
            sub_version: sub_version::V3_PLAIN,
            device_id,
            extra_data: ability::SUPPORT_MIRROR_FLOW
                | ability::SUPPORT_DISCOVERY_SWITCH
                | ability::SUPPORT_PIP,
            extra_data_backup: 0,
            mac,
            device_type: device_type::TV,
        })
    }

    /// Encode into the exact 22-byte bitstream produced by `CommandFactory.encodeCommand`.
    pub fn encode(&self) -> Result<[u8; LYRA_ADV_TOTAL_LEN]> {
        let mac_compact = format_mac_compact(&self.mac)?;
        let mac_bytes = mac_compact.as_bytes();

        let mut buf = [0u8; LYRA_ADV_TOTAL_LEN];
        buf[0] = COMMAND_TYPE_LYRA_ADV;
        buf[1] = LYRA_ADV_BODY_LEN;
        buf[2] = ((self.major_version & 0x0F) << 4) | (self.sub_version & 0x0F);
        buf[3..5].copy_from_slice(&self.device_id.to_be_bytes());
        buf[5..7].copy_from_slice(&self.extra_data.to_be_bytes());
        buf[7..9].copy_from_slice(&self.extra_data_backup.to_be_bytes());
        buf[9..21].copy_from_slice(&mac_bytes[..12]);
        buf[21] = (self.device_type & 0x0F) << 4;
        Ok(buf)
    }

    /// Decode from a 22-byte `CommandFactory.decodeCommand` buffer.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < LYRA_ADV_TOTAL_LEN {
            bail!(
                "LyraAdvCommand buffer too short: {} < {}",
                bytes.len(),
                LYRA_ADV_TOTAL_LEN
            );
        }
        let cmd_type = bytes[0];
        if cmd_type != COMMAND_TYPE_LYRA_ADV {
            bail!(
                "Unexpected MiPlay command type: expected {}, got {}",
                COMMAND_TYPE_LYRA_ADV,
                cmd_type
            );
        }
        let cmd_len = bytes[1];
        if cmd_len != LYRA_ADV_BODY_LEN || bytes.len() != (cmd_len as usize + 2) {
            bail!(
                "Invalid LyraAdvCommand length header: cmd_len={}, total={}",
                cmd_len,
                bytes.len()
            );
        }
        let major_version = (bytes[2] >> 4) & 0x0F;
        let sub_version = bytes[2] & 0x0F;
        let device_id = u16::from_be_bytes([bytes[3], bytes[4]]);
        let extra_data = u16::from_be_bytes([bytes[5], bytes[6]]);
        let extra_data_backup = u16::from_be_bytes([bytes[7], bytes[8]]);
        let mac_slice = &bytes[9..21];
        let end = mac_slice
            .iter()
            .rposition(|&b| b != 0)
            .map(|idx| idx + 1)
            .unwrap_or(0);
        let mac = std::str::from_utf8(&mac_slice[..end])
            .context("LyraAdvCommand mac is not valid UTF-8")?
            .to_string();
        let device_type = (bytes[21] >> 4) & 0x0F;

        Ok(Self {
            major_version,
            sub_version,
            device_id,
            extra_data,
            extra_data_backup,
            mac,
            device_type,
        })
    }
}

/// JSON `extendData` carried in mDNS advertisements (`MiPlayTransDataUtil.getMdnsExtendsData`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MdnsExtendsData {
    #[serde(rename = "wlanMac")]
    pub wlan_mac: String,
    #[serde(rename = "isCarTV", default)]
    pub is_car_tv: bool,
}

impl MdnsExtendsData {
    pub fn new(wlan_mac: impl Into<String>, is_car_tv: bool) -> Self {
        Self {
            wlan_mac: wlan_mac.into(),
            is_car_tv,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("Failed to parse MiPlay MdnsExtendsData JSON")
    }
}

/// Strip `:` and `-` from a MAC address and verify it is 12 hex digits
/// (`MiPlayTransDataUtil.formatMac(String)`).
pub fn format_mac_compact(mac: &str) -> Result<String> {
    let cleaned: String = mac
        .chars()
        .filter(|&c| c != ':' && c != '-')
        .collect();
    if cleaned.len() != 12 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("Invalid MAC address format: {mac}");
    }
    Ok(cleaned)
}

/// Insert separator `sep` between every 2 hex digits (`MiPlayTransDataUtil.formatMac(String, String)`).
pub fn format_mac_with_sep(compact_mac: &str, sep: &str) -> Result<String> {
    if compact_mac.len() != 12 || !compact_mac.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("Compact MAC must be 12 hex characters: {compact_mac}");
    }
    let mut out = String::with_capacity(12 + 5 * sep.len());
    for (i, ch) in compact_mac.chars().enumerate() {
        out.push(ch);
        if (i & 1) == 1 && i <= 9 {
            out.push_str(sep);
        }
    }
    Ok(out)
}

/// Compute the 16-bit `MiPlay.ID` using the exact CRC-16 algorithm in
/// `com.xiaomi.miplay.utils.ByteUtils.getCrc16`.
pub fn crc16_miplay_id(seed: &str) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in seed.as_bytes() {
        crc = (crc >> 8) | (crc << 8);
        crc ^= u16::from(byte);
        crc ^= (crc & 0xFF) >> 4;
        crc ^= (crc << 8) << 4;
        crc ^= ((crc & 0xFF) << 4) << 1;
    }
    if crc == 0 {
        1
    } else {
        crc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lyra_adv_command_roundtrip_matches_apk_bitstream() {
        let cmd = LyraAdvCommand::new_sink(0x4A2B, "AA:BB:CC:11:22:33").unwrap();
        let encoded = cmd.encode().unwrap();
        assert_eq!(encoded.len(), LYRA_ADV_TOTAL_LEN);
        assert_eq!(encoded[0], 15);
        assert_eq!(encoded[1], 20);
        assert_eq!(encoded[2], 0x03); // major 0, sub 3
        assert_eq!(&encoded[3..5], &[0x4A, 0x2B]);
        assert_eq!(&encoded[9..21], b"AABBCC112233");
        assert_eq!(encoded[21], 0x30); // deviceType = 3 in high nibble

        let decoded = LyraAdvCommand::decode(&encoded).unwrap();
        assert_eq!(decoded, cmd);
        assert_eq!(
            format_mac_with_sep(&decoded.mac, ":").unwrap(),
            "AA:BB:CC:11:22:33"
        );
    }

    #[test]
    fn mdns_extends_data_roundtrip() {
        let ext = MdnsExtendsData::new("aa:bb:cc:11:22:33", false);
        let bytes = ext.to_bytes();
        let parsed = MdnsExtendsData::from_bytes(&bytes).unwrap();
        assert_eq!(parsed, ext);
    }
}
