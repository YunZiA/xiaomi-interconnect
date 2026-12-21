//! 小米 MiPlay Lyra 广播比特流编解码器（`com.xiaomi.miplay.lyra`）。
//!
//! 对应组件：
//! - `com.xiaomi.miplay.lan.Constant`（`MI_PLAY_LYRA_URN = "00070727"`）
//! - `com.xiaomi.miplay.lyra.MiPlayTransDataUtil`（`getV1LyraAdvData`、`getMdnsExtendsData`）
//! - `com.xiaomi.miplay.lyra.transfer.LyraAdvCommand`（命令类型 `15`）
//! - `com.xiaomi.miplay.transfer.io.TransferBitOutputStream` / `TransferBitInputStream`
//!
//! `LyraAdvCommand` 线格式布局（共 22 字节）：
//! - Byte 0：`commandType`（8 位）= `15`
//! - Byte 1：`commandLength`（8 位）= `20`（`ceil(156 bits / 8)`）
//! - Byte 2：`(major_version:4 << 4) | (sub_version:4)`
//! - Bytes 3..5：`device_id`（`u16` 大端）
//! - Bytes 5..7：`extra_data`（`u16` 大端能力位掩码）
//! - Bytes 7..9：`extra_data_backup`（`u16` 大端）
//! - Bytes 9..21：`mac`（96 位 = 12 个无冒号 ASCII 十六进制字符）
//! - Byte 21：`(device_type:4 << 4)`（`3` = TV/Sink，用于 `LyraDiscovery.java:83` 选择局域网 IP）

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// `MiPlayLyraBase.initAsync` 注册的 NetBus 服务 URN（`Constant.java:30`）。
pub const MI_PLAY_LYRA_URN: &str = "00070727";

/// 服务 URN `00070727` 对应的 Lyra mDNS AppData TLV 标签。
pub const LYRA_MIPLAY_TYPE_FLAG: u8 = 0x27;

/// `MiPlayConstants.COMMAND_TYPE_LYRA_ADV`（`MiPlayConstants.java:7`）。
pub const COMMAND_TYPE_LYRA_ADV: u8 = 15;

/// `AbstractCommand.commandLength` 上报的正文长度（`(156 + 7) / 8 = 20` 字节）。
pub const LYRA_ADV_BODY_LEN: u8 = 20;

/// `LyraAdvCommand` 总编码长度（2 字节头 + 20 字节正文）。
pub const LYRA_ADV_TOTAL_LEN: usize = 22;

/// `LyraAdvCommand.extraData` 携带的能力标志位（`LyraAdvCommand.java:10-16`）。
pub mod ability {
    pub const SUPPORT_MIRROR_FLOW: u16 = 1;
    pub const SUPPORT_WEAR: u16 = 2;
    pub const SUPPORT_GC_STATION: u16 = 4;
    pub const SUPPORT_PIP: u16 = 16;
    pub const SUPPORT_NOTE: u16 = 32;
    pub const SUPPORT_SCREEN_SAVER: u16 = 64;
    pub const SUPPORT_DISCOVERY_SWITCH: u16 = 128;
}

/// `LyraAdvCommand` 内部使用的 `MiPlayConstants.DEVICE_TYPE_*` 设备类型值。
///
/// 注：`LyraDiscovery.java:83` 通过 `miPlayDevice.getDeviceType() == 3` 来选用
/// WLAN 局域网 IP（`mediumType` 64/128/256/512），而非仅走 P2P；
/// 该内部字段与外层 NetBus `device_type = 4`（PC）相互独立。
pub mod device_type {
    pub const COMPUTER: u8 = 1;
    pub const PHONE: u8 = 2;
    pub const TV: u8 = 3;
}

/// `MiPlayTransDataUtil.java:72-76` 定义的 `SubVersion` 版本值。
pub mod sub_version {
    /// 标准镜像流（不启用 4K 与 AES 流加密）。
    pub const V3_PLAIN: u8 = 3;
    /// 在 `MiPlayLyraClient.java:288` 中启用 4K 与 32 字节 AES 密钥协商。
    pub const V4_ENCRYPT: u8 = 4;
}

/// 位打包结构的 `LyraAdvCommand`（`commandType = 15`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyraAdvCommand {
    pub major_version: u8,
    pub sub_version: u8,
    pub device_id: u16,
    pub extra_data: u16,
    pub extra_data_backup: u16,
    /// 不含冒号/连字符的 12 位十六进制 MAC 字符串（如 `"AABBCCDDEEFF"`）。
    pub mac: String,
    pub device_type: u8,
}

impl LyraAdvCommand {
    /// 构造默认局域网可达的投屏接收端广播命令。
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

    /// 编码为与 `CommandFactory.encodeCommand` 一致的 22 字节比特流。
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

    /// 从 `CommandFactory.decodeCommand` 的 22 字节缓冲解码。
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

/// mDNS 广播中携带的 JSON `extendData`（`MiPlayTransDataUtil.getMdnsExtendsData`）。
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

/// 剥离 MAC 地址中的 `:` 与 `-` 并校验其为 12 位十六进制字符
///（对应 `MiPlayTransDataUtil.formatMac(String)`）。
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

/// 每 2 个十六进制字符插入分隔符 `sep`（对应 `MiPlayTransDataUtil.formatMac(String, String)`）。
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

/// 按 `com.xiaomi.miplay.utils.ByteUtils.getCrc16` 的 CRC-16 算法计算 16 位 `MiPlay.ID`。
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
        assert_eq!(encoded[2], 0x03); // 主版本 0，子版本 3
        assert_eq!(&encoded[3..5], &[0x4A, 0x2B]);
        assert_eq!(&encoded[9..21], b"AABBCC112233");
        assert_eq!(encoded[21], 0x30); // 高半字节为 deviceType = 3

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
/// 生成 mDNS 投屏扩展记录，由宿主按能力注册。
pub fn discovery_extensions(miplay_id: u16, wlan_mac: &str) -> anyhow::Result<Vec<(u8, Vec<u8>)>> {
    let command = LyraAdvCommand::new_sink(miplay_id, wlan_mac)?;
    let ext = MdnsExtendsData::new(wlan_mac, false);
    Ok(vec![(LYRA_MIPLAY_TYPE_FLAG, command.encode()?.to_vec()), (LYRA_MIPLAY_TYPE_FLAG, ext.to_bytes())])
}
