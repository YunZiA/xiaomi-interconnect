//! 小米广播的纯字节编解码，不调用平台 API。

use crate::driver_api::BleAddress as Address;
use crate::driver_api::BleEndpoint;

/// 从小米 BLE 广播中提取的观察数据；这些字段不是认证凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XiaomiBleAdvertisement {
    pub address: Address,
    /// 原生扫描驱动签发的端点；纯字节解码不创建端点。
    pub endpoint: Option<BleEndpoint>,
    pub rssi: Option<i16>,
    pub version: Option<(u8, u8)>,
    pub id_hash: Option<Vec<u8>>,
    pub device_type: Option<u8>,
    pub uid_hash: Option<[u8; 2]>,
    pub name: Option<String>,
    pub apps_data: Option<Vec<u8>>,
    pub raw_data: Vec<u8>,
    pub is_fcc0: bool,
    pub fcc0_a2_payload: Option<Vec<u8>>,
}

pub(super) struct XiaomiPeerPolicy;

impl crate::driver_api::BlePeerPolicy for XiaomiPeerPolicy {
    fn gatt_profiles(&self) -> &[crate::driver_api::GattClientProfile] {
        use crate::{wire::ble_constants::*, driver_api::GattClientProfile};
        const PROFILES: [GattClientProfile; 2] = [
            GattClientProfile { service_uuid: XIAOMI_BLE_SERVICE_UUID_FCC0, write_uuid: GATT_CHAR_FCC0_WRITE_UUID, notify_uuid: GATT_CHAR_FCC0_NOTIFY_UUID },
            GattClientProfile { service_uuid: XIAOMI_BLE_SERVICE_UUID, write_uuid: GATT_CHAR_PRIMARY_UUID, notify_uuid: GATT_CHAR_NOTIFY_UUID },
        ];
        &PROFILES
    }
    fn has_le_evidence(&self, observation: &crate::driver_api::BleScanObservation) -> bool {
        use crate::wire::ble_constants::*;
        observation.service_data.get(&XIAOMI_BLE_SERVICE_UUID_FCC0)
            .is_some_and(|bytes| XiaomiBleAdvertisement::parse_fcc0(observation.address, None, bytes).is_some())
            || observation.service_data.get(&XIAOMI_BLE_SERVICE_UUID_FC66)
                .is_some_and(|bytes| XiaomiBleAdvertisement::parse_fc66(observation.address, None, bytes).is_some())
            || observation.service_data.get(&XIAOMI_BLE_SERVICE_UUID).is_some_and(|bytes| !bytes.is_empty())
    }

    fn has_peer_hint(&self, observation: &crate::driver_api::BleScanObservation) -> bool {
        XiaomiBleAdvertisement::from_observation(observation.clone())
            .and_then(|adv| adv.id_hash).is_some_and(|id| id.len() == 4)
    }

    fn same_observed_peer(&self, target: &crate::driver_api::BleScanObservation, candidate: &crate::driver_api::BleScanObservation) -> bool {
        let (Some(target), Some(candidate)) = (XiaomiBleAdvertisement::from_observation(target.clone()), XiaomiBleAdvertisement::from_observation(candidate.clone())) else { return false; };
        target.id_hash.as_deref().is_some_and(|id| id.len() == 4 && candidate.id_hash.as_deref() == Some(id))
            && target.uid_hash.is_none_or(|hash| candidate.uid_hash == Some(hash))
            && target.device_type.is_none_or(|kind| candidate.device_type == Some(kind))
    }
}

impl XiaomiBleAdvertisement {
    pub(crate) fn scan_filter() -> crate::driver_api::BleScanFilter {
        use crate::wire::ble_constants::*;
        crate::driver_api::BleScanFilter {
            manufacturer_ids: vec![XIAOMI_MANUFACTURER_ID],
            service_uuids: vec![
                XIAOMI_BLE_SERVICE_UUID_FCC0,
                XIAOMI_BLE_SERVICE_UUID_FC66,
                XIAOMI_BLE_SERVICE_UUID,
            ],
        }
    }

    /// 统一解释平台观察；按 0xFCC0 > 0xFC66 > 0x038F/0xFDAA 优先级解析。
    pub(crate) fn from_observation(observation: crate::driver_api::BleScanObservation) -> Option<Self> {
        use crate::wire::ble_constants::*;
        let mut parsed = observation
            .service_data
            .get(&XIAOMI_BLE_SERVICE_UUID_FCC0)
            .and_then(|bytes| Self::parse_fcc0(observation.address, observation.rssi, bytes))
            .or_else(|| {
                observation
                    .service_data
                    .get(&XIAOMI_BLE_SERVICE_UUID_FC66)
                    .and_then(|bytes| Self::parse_fc66(observation.address, observation.rssi, bytes))
            });
        if parsed.is_none() {
            let mut data = observation.manufacturer_data.get(&XIAOMI_MANUFACTURER_ID).cloned().unwrap_or_default();
            if let Some(bytes) = observation.service_data.get(&XIAOMI_BLE_SERVICE_UUID) { data.extend_from_slice(bytes); }
            parsed = Self::parse(observation.address, observation.rssi, &data);
        }
        let mut parsed = parsed?;
        parsed.endpoint = observation.endpoint;
        if parsed.name.is_none() { parsed.name = observation.local_name; }
        Some(parsed)
    }

    /// 解析 HyperOS 待机/息屏态紧凑型发现广播（0xFC66），提取设备类型、规范 4 字节短 ID 与可选账号哈希。
    pub fn parse_fc66(address: Address, rssi: Option<i16>, bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 7 || (bytes[0] != 0x02 && bytes[0] != 0x03) {
            return None;
        }
        let has_uid_hash = (bytes[1] & 0x01) != 0;
        if has_uid_hash && bytes.len() < 9 {
            return None;
        }
        let device_type = (bytes[2] != 0).then_some(bytes[2]);
        let id_hash = Some(bytes[3..7].to_vec());
        let uid_hash = has_uid_hash.then(|| [bytes[7], bytes[8]]);
        Some(Self {
            address,
            endpoint: None,
            rssi,
            version: Some((bytes[0], 0)),
            id_hash,
            device_type,
            uid_hash,
            name: None,
            apps_data: None,
            raw_data: bytes.to_vec(),
            is_fcc0: false,
            fcc0_a2_payload: None,
        })
    }
    /// 解析小米厂商数据（0x038F）的 TLV 字节。
    pub fn parse(address: Address, rssi: Option<i16>, bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }

        if bytes.starts_with(&[0x03, 0x49]) {
            if let Some(fcc0) = Self::parse_fcc0(address, rssi, bytes) {
                return Some(fcc0);
            }
        }

        let mut parsed = Self {
            address,
            endpoint: None,
            rssi,
            version: None,
            id_hash: None,
            device_type: None,
            uid_hash: None,
            name: None,
            apps_data: None,
            raw_data: bytes.to_vec(),
            is_fcc0: false,
            fcc0_a2_payload: None,
        };
        // 若存在 12 字节 MiNearby 块则跳过（bt/l.java:58-79）。
        let after_nearby = if bytes.len() >= 2 && bytes[1] == 0x10 {
            let nearby_len = (bytes[0] as usize) + 2;
            if bytes.len() > nearby_len {
                &bytes[nearby_len..]
            } else {
                return None;
            }
        } else {
            bytes
        };

        // 去除小米 0x038F 头部：[len, 0x11]（IDM）或 [len, 0x12]（Lyra）。
        let payload = if after_nearby.len() >= 2
            && (after_nearby[1] == 0x11 || after_nearby[1] == 0x12)
        {
            &after_nearby[2..]
        } else if after_nearby.len() >= 2 && after_nearby[0] == 0x10 && after_nearby[1] == 0x20 {
            after_nearby
        } else {
            return None;
        };

        let mut name_chunks: Vec<u8> = Vec::new();
        let mut idx = 0;
        while idx < payload.len() {
            let header = payload[idx];
            let tag = header & 0x0F;
            let len_code = (header >> 4) & 0x0F;
            idx += 1;

            match tag {
                0 => {
                    // 版本（f1.java:59-94）
                    if len_code == 0 {
                        parsed.version = Some((0, 0));
                    } else if len_code == 1 && idx < payload.len() {
                        let b = payload[idx];
                        parsed.version = Some(((b >> 4) & 0x0F, b & 0x0F));
                        idx += 1;
                    } else if len_code >= 2 && idx + 2 <= payload.len() {
                        parsed.version = Some((payload[idx], payload[idx + 1]));
                        idx += (len_code as usize).min(payload.len().saturating_sub(idx));
                    } else {
                        idx = payload.len();
                    }
                }
                1 => {
                    // 应用位图（f1.java:95-164）
                    if len_code == 0 {
                        if idx >= payload.len() {
                            break;
                        }
                        let count = payload[idx] as usize;
                        idx += 1;
                        for _ in 0..count {
                            if idx >= payload.len() {
                                break;
                            }
                            if (payload[idx] & 0x80) != 0 || ((payload[idx] >> 6) & 0x03) == 1 {
                                idx = (idx + 2).min(payload.len());
                            } else {
                                idx += 1;
                            }
                        }
                    }
                }
                2 => {
                    // 标志位（f1.java:165-182）
                    if (len_code & 0x08) != 0 {
                        idx = (idx + 1).min(payload.len());
                    }
                }
                3 => {
                    // 设备名称片段（f1.java:183-201）
                    let len = (len_code as usize).min(payload.len().saturating_sub(idx));
                    name_chunks.extend_from_slice(&payload[idx..idx + len]);
                    idx += len;
                }
                4 => {
                    // 发现 ID / ID 哈希（f1.java:202-221）
                    let len = (len_code as usize).min(payload.len().saturating_sub(idx));
                    if len >= 1 {
                        parsed.id_hash = Some(payload[idx..idx + len].to_vec());
                    }
                    idx += len;
                }
                5 => {
                    // 设备类型（f1.java:222-288）
                    if len_code == 13 {
                        if idx < payload.len() {
                            parsed.device_type = Some(payload[idx].saturating_add(16));
                            idx += 1;
                        }
                    } else if len_code == 14 {
                        if idx + 3 <= payload.len() {
                            parsed.device_type = Some(payload[idx]);
                        }
                        idx = (idx + 3).min(payload.len());
                    } else {
                        parsed.device_type = Some(len_code);
                    }
                }
                6 => {
                    // 安全模式（f1.java:289-295），无额外字节。
                }
                7 => {
                    // 应用数据（f1.java:296-324）
                    let actual_len = if len_code == 0 {
                        if idx >= payload.len() {
                            break;
                        }
                        let ext_len = payload[idx] as usize;
                        idx += 1;
                        ext_len
                    } else {
                        len_code as usize
                    };
                    let len = actual_len.min(payload.len().saturating_sub(idx));
                    parsed.apps_data = Some(payload[idx..idx + len].to_vec());
                    idx += len;
                }
                8 => {
                    // 公共数据（f1.java:325-355），每个 0x_8 字节无额外数据。
                }
                9 => {
                    // 账号 UID 哈希（f1.java:356-371）
                    let len = (len_code as usize).min(payload.len().saturating_sub(idx));
                    if len >= 2 {
                        let mut uid = [0u8; 2];
                        uid.copy_from_slice(&payload[idx..idx + 2]);
                        parsed.uid_hash = Some(uid);
                    }
                    idx += len;
                }
                _ => {
                    let skip_len = len_code as usize;
                    if idx + skip_len <= payload.len() {
                        idx += skip_len;
                    } else {
                        break;
                    }
                }
            }
        }
        if !name_chunks.is_empty() {
            let clean_str = String::from_utf8_lossy(&name_chunks)
                .trim_matches(|c: char| c.is_control() || c == '\0')
                .trim()
                .to_string();
            if !clean_str.is_empty() {
                parsed.name = Some(clean_str);
            }
        }

        if parsed.id_hash.is_some() || parsed.uid_hash.is_some() {
            Some(parsed)
        } else {
            None
        }
    }

    /// 解析已知格式的 0xFCC0 扩展广播；未识别的格式不得推断设备类型。
    pub fn parse_fcc0(address: Address, rssi: Option<i16>, bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 9 || bytes[0] != 0x03 {
            return None;
        }

        // 该格式第三字节是设备类型，与 build_fcc0_service_data 对应；0 表示未知。
        let device_type = (bytes[2] != 0).then_some(bytes[2]);
        let id_hash = bytes[3..7].to_vec();
        let uid_hash = [bytes[7], bytes[8]];

        let mut a2_payload = None;
        let mut name = None;

        // 查找 0xA2 标签（MessageCenter 密文载荷）。
        let mut a2_range: Option<std::ops::Range<usize>> = None;
        for i in 0..bytes.len().saturating_sub(2) {
            if bytes[i] == 0xA2 {
                let len = bytes[i + 1] as usize;
                if i + 2 + len <= bytes.len() && len >= 8 {
                    a2_range = Some(i..(i + 2 + len));
                    a2_payload = Some(bytes[i + 2..i + 2 + len].to_vec());
                    break;
                }
            }
        }
        // 在 0xA2 之前查找 UTF-8 设备名。
        if let Some(pos_x) = bytes
            .windows(6)
            .position(|w| w == b"Xiaomi" || w == b"xiaomi")
        {
            let mut end = pos_x + 6;
            while end < bytes.len()
                && bytes[end] != 0xA2
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b' ')
            {
                end += 1;
            }

            let mut start = pos_x;
            while start > 9 {
                let prev = bytes[start - 1];
                if (prev.is_ascii_alphanumeric()
                    || prev >= 0x80
                    || prev == b' '
                    || prev == b'-'
                    || prev == b'_')
                    && prev != b'/'
                    && prev != b'\\'
                    && prev != b':'
                {
                    start -= 1;
                } else {
                    break;
                }
            }

            if let Ok(base_name) = std::str::from_utf8(&bytes[start..end]) {
                let trimmed = base_name.trim();
                if !trimmed.is_empty() {
                    let mut full_name = trimmed.to_string();
                    if full_name.ends_with("Xiaomi") || full_name.ends_with("xiaomi") {
                        for j in 0..bytes.len().saturating_sub(6) {
                            if a2_range.as_ref().is_some_and(|r| r.contains(&j)) {
                                continue;
                            }
                            if bytes[j] == 0xBC && j + 2 <= bytes.len() {
                                let len = bytes[j + 1] as usize;
                                if j + 2 + len <= bytes.len() && len >= 3 {
                                    let suffix_bytes = &bytes[j + 2..j + 2 + len];
                                    for s_idx in 0..suffix_bytes.len() {
                                        if let Ok(suffix_str) =
                                            std::str::from_utf8(&suffix_bytes[s_idx..])
                                        {
                                            let s_trim = suffix_str.trim();
                                            if !s_trim.is_empty()
                                                && s_trim
                                                    .chars()
                                                    .next()
                                                    .is_some_and(|c| c.is_ascii_digit())
                                                && s_trim
                                                    .chars()
                                                    .all(|c| c.is_ascii_alphanumeric() || c == ' ')
                                            {
                                                if !full_name.ends_with(s_trim) {
                                                    full_name = format!("{full_name} {s_trim}");
                                                }
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    name = Some(full_name);
                }
            }
        }

        Some(Self {
            address,
            endpoint: None,
            rssi,
            version: None,
            id_hash: Some(id_hash),
            device_type,
            uid_hash: Some(uid_hash),
            name,
            apps_data: a2_payload.clone(),
            raw_data: bytes.to_vec(),
            is_fcc0: true,
            fcc0_a2_payload: a2_payload,
        })
    }
}

#[cfg(test)]
mod device_type_tests {
    use super::*;

    #[test]
    fn observation_policy_preserves_extension_priority_and_rejects_mismatched_siblings() {
        use crate::{driver_api::{BlePeerPolicy, BleScanObservation}, wire::ble_constants::*};
        let observation = |id: [u8; 4], hash: [u8; 2], kind: u8| {
            let mut data = super::build_fcc0_service_data(id, hash, "示例设备", &[3, 4, 5]);
            data[2] = kind;
            BleScanObservation {
                service_data: [(XIAOMI_BLE_SERVICE_UUID_FCC0, data)].into_iter().collect(),
                manufacturer_data: [(XIAOMI_MANUFACTURER_ID, XiaomiAdvPayloadBuilder::new(2, [9; 4]).build())].into_iter().collect(),
                ..Default::default()
            }
        };
        let target = observation([1, 2, 3, 4], [5, 6], 1);
        let parsed = XiaomiBleAdvertisement::from_observation(target.clone()).unwrap();
        assert!(parsed.is_fcc0);
        assert_eq!(parsed.id_hash.as_deref(), Some(&[1, 2, 3, 4][..]));
        assert!(XiaomiPeerPolicy.same_observed_peer(&target, &observation([1, 2, 3, 4], [5, 6], 1)));
        assert!(!XiaomiPeerPolicy.same_observed_peer(&target, &observation([1, 2, 3, 5], [5, 6], 1)));
        assert!(!XiaomiPeerPolicy.same_observed_peer(&target, &observation([1, 2, 3, 4], [5, 7], 1)));
        assert!(!XiaomiPeerPolicy.same_observed_peer(&target, &observation([1, 2, 3, 4], [5, 6], 4)));
    }
    use crate::ble_proto::{build_fcc0_service_data, XiaomiAdvPayloadBuilder};

    #[test]
    fn fcc0_reads_native_type_without_treating_it_as_version() {
        let mut bytes = build_fcc0_service_data([1, 2, 3, 4], [5, 6], "示例设备", &[]);
        for kind in [1, 2, 3, 4, 5, 19, 255] {
            bytes[2] = kind;
            for parsed in [
                XiaomiBleAdvertisement::parse_fcc0(Address::default(), None, &bytes),
                XiaomiBleAdvertisement::parse(Address::default(), None, &bytes),
            ] {
                let parsed = parsed.unwrap();
                assert_eq!(parsed.device_type, Some(kind));
                assert_eq!(parsed.version, None);
                assert_eq!(parsed.id_hash, Some(vec![1, 2, 3, 4]));
                assert_eq!(parsed.uid_hash, Some([5, 6]));
                assert!(parsed.is_fcc0);
            }
        }
        bytes[2] = 0;
        assert_eq!(XiaomiBleAdvertisement::parse_fcc0(Address::default(), None, &bytes).unwrap().device_type, None);
        assert!(XiaomiBleAdvertisement::parse_fcc0(Address::default(), None, &bytes[..8]).is_none());
        bytes[0] = 0xff;
        assert!(XiaomiBleAdvertisement::parse_fcc0(Address::default(), None, &bytes).is_none());
    }

    #[test]
    fn manufacturer_device_type_round_trip_preserves_following_fields() {
        for kind in [1, 2, 4, 12, 13, 14, 15, 16, 17, 21, 255] {
            let bytes = XiaomiAdvPayloadBuilder::new(kind, [1, 2, 3, 4])
                .with_uid_hash([5, 6]).with_device_name("示例").build();
            let parsed = XiaomiBleAdvertisement::parse(Address::default(), None, &bytes).unwrap();
            assert_eq!(parsed.device_type, Some(kind));
            assert_eq!(parsed.uid_hash, Some([5, 6]));
            if matches!(kind, 13 | 14) {
                assert!(bytes.windows(4).any(|part| part == [0xe5, kind, 0, 0]));
            }
        }
    }

    #[test]
    fn legacy_preserves_explicit_and_missing_device_type() {
        let bytes = XiaomiAdvPayloadBuilder::new(2, [1, 2, 3, 4]).build();
        assert_eq!(XiaomiBleAdvertisement::parse(Address::default(), None, &bytes).unwrap().device_type, Some(2));
        let bytes = [5, 0x11, 0x44, 1, 2, 3, 4];
        assert_eq!(XiaomiBleAdvertisement::parse(Address::default(), None, &bytes).unwrap().device_type, None);
    }

    #[test]
    fn fc66_parses_canonical_short_id_uid_hash_and_device_type() {
        use crate::{
            driver_api::{BlePeerPolicy, BleScanObservation},
            wire::ble_constants::*,
        };

        // 含账号哈希（flags bit 0 = 1）且带额外尾随字节。
        let with_uid = [0x02, 0x01, 0x01, 0xA1, 0xB2, 0xC3, 0xD4, 0x55, 0x66, 0x00];
        let parsed = XiaomiBleAdvertisement::parse_fc66(Address::default(), Some(-60), &with_uid)
            .expect("应解析含账号哈希的 0xFC66 载荷");
        assert_eq!(parsed.device_type, Some(1));
        assert_eq!(parsed.id_hash, Some(vec![0xA1, 0xB2, 0xC3, 0xD4]));
        assert_eq!(parsed.uid_hash, Some([0x55, 0x66]));
        assert_eq!(parsed.version, Some((0x02, 0)));
        assert!(!parsed.is_fcc0);
        assert!(parsed.fcc0_a2_payload.is_none());
        assert_eq!(parsed.raw_data, with_uid);

        // 不含账号哈希（flags bit 0 = 0）且版本号为 0x03。
        let without_uid = [0x03, 0x00, 0x02, 0x11, 0x22, 0x33, 0x44];
        let parsed = XiaomiBleAdvertisement::parse_fc66(Address::default(), None, &without_uid)
            .expect("应解析不含账号哈希的 0xFC66 载荷");
        assert_eq!(parsed.device_type, Some(2));
        assert_eq!(parsed.id_hash, Some(vec![0x11, 0x22, 0x33, 0x44]));
        assert_eq!(parsed.uid_hash, None);
        assert_eq!(parsed.version, Some((0x03, 0)));

        // device_type == 0 映射为 None。
        let zero_type = [0x02, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44];
        assert_eq!(
            XiaomiBleAdvertisement::parse_fc66(Address::default(), None, &zero_type)
                .unwrap()
                .device_type,
            None
        );

        // 非法版本与截断长度均返回 None。
        assert!(XiaomiBleAdvertisement::parse_fc66(Address::default(), None, &[0x01, 0x00, 1, 1, 2, 3, 4]).is_none());
        assert!(XiaomiBleAdvertisement::parse_fc66(Address::default(), None, &[0x04, 0x00, 1, 1, 2, 3, 4]).is_none());
        assert!(XiaomiBleAdvertisement::parse_fc66(Address::default(), None, &[0x02, 0x00, 1, 1, 2, 3]).is_none());
        assert!(XiaomiBleAdvertisement::parse_fc66(Address::default(), None, &[0x02, 0x01, 1, 1, 2, 3, 4, 0x55]).is_none());

        // 纯 0xFC66 观察可命中扫描过滤与 LE 证据校验。
        let fc66_only = BleScanObservation {
            service_data: [(XIAOMI_BLE_SERVICE_UUID_FC66, with_uid.to_vec())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        assert!(XiaomiBleAdvertisement::scan_filter().matches(&fc66_only));
        assert!(XiaomiPeerPolicy.has_le_evidence(&fc66_only));

        let invalid_fc66 = BleScanObservation {
            service_data: [(XIAOMI_BLE_SERVICE_UUID_FC66, vec![0x02, 0x01, 0x01])]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        assert!(!XiaomiPeerPolicy.has_le_evidence(&invalid_fc66));

        // 优先级验证：0xFCC0 > 0xFC66 > 0x038F/0xFDAA。
        let fcc0_bytes = build_fcc0_service_data([0x10, 0x20, 0x30, 0x40], [0x77, 0x88], "示例设备", &[]);
        let legacy_bytes = XiaomiAdvPayloadBuilder::new(2, [0x99; 4]).build();
        let all_three = BleScanObservation {
            service_data: [
                (XIAOMI_BLE_SERVICE_UUID_FCC0, fcc0_bytes),
                (XIAOMI_BLE_SERVICE_UUID_FC66, with_uid.to_vec()),
            ]
            .into_iter()
            .collect(),
            manufacturer_data: [(XIAOMI_MANUFACTURER_ID, legacy_bytes.clone())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let from_all = XiaomiBleAdvertisement::from_observation(all_three).unwrap();
        assert!(from_all.is_fcc0);
        assert_eq!(from_all.id_hash, Some(vec![0x10, 0x20, 0x30, 0x40]));

        // 同包携带 0x038F 0x13 载荷与 0xFC66 时，优先由 0xFC66 解出 4 字节短 ID。
        let fc66_and_mfr13 = BleScanObservation {
            service_data: [(XIAOMI_BLE_SERVICE_UUID_FC66, with_uid.to_vec())]
                .into_iter()
                .collect(),
            manufacturer_data: [(XIAOMI_MANUFACTURER_ID, vec![0x05, 0x13, 0xAA, 0xBB, 0xCC, 0xDD])]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let from_fc66 = XiaomiBleAdvertisement::from_observation(fc66_and_mfr13).unwrap();
        assert!(!from_fc66.is_fcc0);
        assert_eq!(from_fc66.id_hash, Some(vec![0xA1, 0xB2, 0xC3, 0xD4]));
        assert_eq!(from_fc66.uid_hash, Some([0x55, 0x66]));

        // 仅含 0x038F 时回退旧版 TLV 解析。
        let legacy_only = BleScanObservation {
            manufacturer_data: [(XIAOMI_MANUFACTURER_ID, legacy_bytes)]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let from_legacy = XiaomiBleAdvertisement::from_observation(legacy_only).unwrap();
        assert!(!from_legacy.is_fcc0);
        assert_eq!(from_legacy.id_hash, Some(vec![0x99; 4]));
    }
}

/// 按照 HyperOS `MiConnectAdvData` 生成 0x038F 厂商广播载荷。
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

    /// 将已编码的广播交给驱动，避免原生后端重复构造协议字节。
    pub fn driver_config(&self) -> crate::driver_api::BleAdvConfig {
        crate::driver_api::BleAdvConfig {
            manufacturer_id: crate::wire::ble_constants::XIAOMI_MANUFACTURER_ID,
            manufacturer_data: self.build(),
            legacy_service_uuid: crate::wire::ble_constants::XIAOMI_BLE_SERVICE_UUID,
            extended_service_data: self.fcc0_service_data.clone().map(|bytes| (crate::wire::ble_constants::XIAOMI_BLE_SERVICE_UUID_FCC0, bytes)),
            local_name: self.device_name.clone(),
        }
    }

    /// 构造小米厂商数据（0x038F）的二进制 TLV。
    ///
    /// 字段布局（`MiConnectAdvData.java`、`f1.java`）：
    /// - 头部：          `[tlv_body.len() as u8, 0x11]`
    /// - Tag 0 (Version): `[0x10][(major << 4) | minor]`
    /// - Tag 1 (Apps):    `[0x11]`
    /// - Tag 2 (Flags):   `[0x22]`
    /// - Tag 4 (IdHash):  `[0x44][4 字节 id_hash]`
    /// - Tag 5 (DevType)：短值、D5 偏移编码或 E5 三字节扩展编码。
    /// - Tag 9 (UidHash): `[0x29][2 字节 uid_hash]` （存在时）
    /// - Tag 7 (AppsData):`[len << 4 | 0x07][载荷字节]` 或 `[0x07, len][载荷字节]` （非空时）
    /// - Tag 3 (Name):    `[len << 4 | 0x03][name_utf8]` （存在且空间足够时）
    pub fn build(&self) -> Vec<u8> {
        let mut tlv_body = Vec::with_capacity(32);

        // 标签 0：版本（高四位主版本、低四位次版本）。
        tlv_body.push(0x10);
        tlv_body.push(((self.version_major & 0x0F) << 4) | (self.version_minor & 0x0F));

        // 标签 1：应用位图为 1，无额外字节。
        tlv_body.push(0x11);

        // 标签 2：标志位为 2，无额外字节。
        tlv_body.push(0x22);

        // 标签 4：发现 ID / ID 哈希（4 字节）。
        tlv_body.push(0x44);
        tlv_body.extend_from_slice(&self.id_hash);

        // 标签 5：设备类型。
        // D、E 在解析器中是扩展标记，13/14 无法用 D5 的 16 偏移表示。
        match self.device_type {
            13 | 14 => tlv_body.extend_from_slice(&[0xe5, self.device_type, 0, 0]),
            16.. => tlv_body.extend_from_slice(&[0xd5, self.device_type - 16]),
            kind => tlv_body.push((kind << 4) | 0x05),
        }

        // 标签 9：账号 UID 哈希（2 字节）。
        if let Some(uid_hash) = self.uid_hash {
            tlv_body.push(0x29);
            tlv_body.extend_from_slice(&uid_hash);
        }

        // 标签 7：应用数据。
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

        // 标签 3：可选设备名，按 UTF-8 边界截断，最多 15 字节且不超过剩余容量。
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

/// 构造完整的 0xFCC0 BLE 5.0 扩展广播服务数据。
pub fn build_fcc0_service_data(
    id_hash: [u8; 4],
    uid_hash: [u8; 2],
    device_name: &str,
    a2_payload: &[u8],
) -> Vec<u8> {
    build_fcc0_service_data_for_type(4, id_hash, uid_hash, device_name, a2_payload)
}

/// FCC0 的设备类型字段来自当前宿主快照，而非固定的电脑类型。
pub(crate) fn build_fcc0_service_data_for_type(
    device_type: u8,
    id_hash: [u8; 4],
    uid_hash: [u8; 2],
    device_name: &str,
    a2_payload: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(64 + a2_payload.len());
    buf.push(0x03);
    buf.push(0x49);
    buf.push(device_type);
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
    buf.push(0xA2);
    buf.push(effective_a2.len() as u8);
    buf.extend_from_slice(effective_a2);
    buf.extend_from_slice(&[
        0xA6, 0x06, 0x00, 0x04, 0x1A, 0xA5, 0x70, 0xCD, 0xB1, 0x02, 0x01, 0x01,
    ]);
    buf
}
