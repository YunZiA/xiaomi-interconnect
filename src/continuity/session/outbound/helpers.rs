use super::*;

pub(super) fn make_physical_request(
    config: &AppConfig,
    physical_device_id: &str,
    account_uid: &str,
    private_data: &[u8],
    peer_on_lan: Option<bool>,
) -> anyhow::Result<PhysConnSyncDeviceInfoRequestFrame> {
    let uid_hash_hex = if !account_uid.is_empty() {
        hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(account_uid))
    } else {
        String::new()
    };
    Ok(PhysConnSyncDeviceInfoRequestFrame {
        timestamp_ms: unix_timestamp_ms()?,
        device_info: Some(DeviceInfo {
            field1_unknown: 0,
            // Keep physical routing aligned with the eight-character Lyra
            // discovery ID. The raw profile UUID belongs only in certificate
            // and trusted-device identity fields.
            device_id: physical_device_id.to_owned(),
            has_temp_device_id: !uid_hash_hex.is_empty(),
            temp_device_id: uid_hash_hex,
            device_type: 4,
            device_name: config.current_device_name(),
            field7_unknown: 0,
            field8_unknown: String::new(),
            group_id: 0,
            wifi_capabilities: Some(WifiCapabilites {
                value: crate::platform::wifi_p2p::wifi_capabilities(peer_on_lan),
            }),
            field11_unknown: None,
            field12_unknown: None,
            field13_unknown: 0,
            field14_unknown: 0,
            field15_unknown: String::new(),
            field16_unknown: String::new(),
        }),
        local_medium_type: WIFI_LAN1_MEDIUM_TYPE,
        conn_private_data: private_data.to_vec(),
        request_medium_group: WIFI_LAN_MEDIUM_GROUP,
        network_infos: {
            let mut infos = vec![NetworkInfo {
                medium_type: WIFI_LAN1_MEDIUM_TYPE,
                state: 0,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            }];
            // 只有确实能加入 Wi-Fi Direct 组的平台才声明 P2P 介质，否则手机会
            // 先升级 P2P、再等自己的建组超时，白拖十几秒才回落 WLAN。
            if crate::platform::wifi_p2p::p2p_advertise_medium_for(peer_on_lan) {
                infos.push(NetworkInfo {
                    medium_type: crate::platform::wifi_p2p::P2P_MEDIUM_TYPE,
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                });
            }
            infos
        },
        ext_options: Some(PhysConnExtOptions {
            exclusive_conn: Some(OptionalBool { value: false }),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> AppConfig {
        AppConfig {
            device_id: "test-device".to_string(),
            device_name: "Test PC".to_string(),
            sync_port: 14929,
            poll_interval_ms: 500,
            max_history: 10,
            persist_clipboard_history: false,
            ttl_seconds: 0,
            notifications_enabled: false,
            tray_flash_enabled: false,
            cross_device_flow_enabled: true,
            notification_relay_enabled: true,
            mirror_relay_enabled: true,
            spoof_as_pad: false,
            data_dir: std::path::PathBuf::from("."),
        }
    }

    #[test]
    fn physical_info_only_lists_p2p_medium_when_supported() {
        let request =
            make_physical_request(&test_config(), "DEV12345", "", b"", Some(true)).expect("request");
        assert!(request.device_info.is_some());
        let declares_p2p = request
            .network_infos
            .iter()
            .any(|entry| entry.medium_type == crate::platform::wifi_p2p::P2P_MEDIUM_TYPE);
        assert_eq!(
            declares_p2p,
            crate::platform::wifi_p2p::p2p_advertise_medium_for(Some(true))
        );
        assert!(
            request
                .network_infos
                .iter()
                .any(|entry| entry.medium_type == WIFI_LAN1_MEDIUM_TYPE)
        );
    }

    /// 平台支持 P2P 时，物理同步帧即使在同一局域网也保留 P2P 能力位与 medium 32，
    /// 避免手机端 `pcmanager:miLyraShareTransfer` 因 36018 拒绝建链并显示「PC正忙」。
    #[test]
    fn lan_peer_retains_p2p_capabilities_when_supported() {
        let request =
            make_physical_request(&test_config(), "DEV12345", "", b"", Some(true)).expect("request");
        let caps = request
            .device_info
            .and_then(|info| info.wifi_capabilities)
            .expect("wifi capabilities")
            .value;
        assert_eq!(
            caps,
            crate::platform::wifi_p2p::wifi_capabilities(Some(true))
        );
        assert_eq!(
            request
                .network_infos
                .iter()
                .any(|entry| entry.medium_type == crate::platform::wifi_p2p::P2P_MEDIUM_TYPE),
            crate::platform::wifi_p2p::p2p_advertise_medium_for(Some(true))
        );
    }
}

/// Returns `Some(code)` for an Alert frame and `None` for a non-Alert frame.
/// An Alert with an unknown payload encoding is represented as `Some(None)`.
pub(super) fn classify_handshake_error(error: &anyhow::Error) -> HandshakeFailureKind {
    let message = format!("{error:#}");
    if message.contains("authenticate Xiaomi AccountPair server confirmation") {
        HandshakeFailureKind::ConfirmationAuthentication
    } else if message.contains("server confirmation does not match transcript") {
        HandshakeFailureKind::ConfirmationMismatch
    } else if message.contains("authenticate Xiaomi AccountPair private data") {
        HandshakeFailureKind::PrivateDataAuthentication
    } else if message.contains("AccountServerFinishedFrame")
        || message.contains("AccountPairFrame")
        || message.contains("server-finished")
    {
        HandshakeFailureKind::FrameShape
    } else {
        HandshakeFailureKind::Other
    }
}

pub(super) fn handshake_alert(data: &[u8]) -> Option<Option<u64>> {
    let outer = HandshakeFrame::parse(data).ok()?;
    (outer.msg_type == HandshakeMessageType::Alert)
        .then(|| decode_first_field_varint(&outer.payload))
}

pub(super) fn decode_first_field_varint(bytes: &[u8]) -> Option<u64> {
    if bytes.first().copied()? != 0x08 {
        return None;
    }
    let mut value = 0u64;
    let mut shift = 0u32;
    for byte in bytes.iter().copied().skip(1).take(10) {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
    None
}



pub(super) fn unique_kcp_endpoints(
    devices: &[discovery::DiscoveredXiaomiDevice],
    target_ip: Option<IpAddr>,
) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    // 同设备的实时 mDNS AppData 优先于可能保留旧端口的 BLE 缓存；
    // mDNS 缺少可用地址时仍保留缓存回退。
    let live_peers: HashSet<_> = devices
        .iter()
        .filter(|device| device.protocol == discovery::DiscoveryProtocol::XiaomiLyraMdns)
        .filter(|device| {
            device.kcp_socket_addresses().iter().any(|endpoint| {
                endpoint.is_ipv4()
                    && endpoint.port() != 0
                    && target_ip.map_or(true, |target| endpoint.ip() == target)
            })
        })
        .map(|device| device.device_id.to_ascii_lowercase())
        .collect();
    for endpoint in devices
        .iter()
        .filter(|device| {
            device.protocol != discovery::DiscoveryProtocol::XiaomiBle
                || !live_peers.contains(&device.device_id.to_ascii_lowercase())
        })
        .flat_map(discovery::DiscoveredXiaomiDevice::kcp_socket_addresses)
    {
        // HyperOS 4 advertises the same KCP port on IPv6, but its native
        // transport classifies that route as `wifi_lan` (0x80) instead of the
        // advertised `wifi_lan1` (0x100). The phone then rejects the physical
        // sync with 16037. Lyra's usable clipboard route is the IPv4
        // `wifi_lan1` endpoint, so do not create a noisy doomed IPv6 attempt.
        if endpoint.is_ipv6() || endpoint.port() == 0 {
            continue;
        }
        if target_ip.is_some_and(|target| endpoint.ip() != target) {
            continue;
        }
        if seen.insert(endpoint) {
            endpoints.push(endpoint);
        }
    }
    endpoints.sort_by_key(|endpoint| endpoint.is_ipv6());
    endpoints
}


pub(super) fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub(super) const MAX_REALTIME_CLIPBOARD_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const MAX_INLINE_IMAGE_THUMBNAIL_BYTES: usize = 256 * 1024;

pub(super) fn load_realtime_clipboard_file(path: &str) -> anyhow::Result<Vec<u8>> {
    let path = Path::new(path);
    let metadata = std::fs::metadata(path).context("inspect Xiaomi clipboard file")?;
    if !metadata.is_file()
        || metadata.len() == 0
        || metadata.len() > MAX_REALTIME_CLIPBOARD_FILE_BYTES
    {
        bail!("Xiaomi clipboard file must contain 1..={MAX_REALTIME_CLIPBOARD_FILE_BYTES} bytes");
    }
    let bytes = std::fs::read(path).context("read Xiaomi clipboard file")?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_REALTIME_CLIPBOARD_FILE_BYTES {
        bail!("Xiaomi clipboard file changed while it was being read");
    }
    Ok(bytes)
}

pub(super) fn image_thumbnail(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() <= MAX_INLINE_IMAGE_THUMBNAIL_BYTES {
        return bytes.to_vec();
    }
    let Ok(image) = image::load_from_memory(bytes) else {
        return Vec::new();
    };
    let thumbnail = image.thumbnail(320, 320);
    let mut encoded = Cursor::new(Vec::new());
    if thumbnail
        .write_to(&mut encoded, image::ImageFormat::Png)
        .is_ok()
        && encoded.get_ref().len() <= MAX_INLINE_IMAGE_THUMBNAIL_BYTES
    {
        encoded.into_inner()
    } else {
        Vec::new()
    }
}



pub(super) fn write_ready_signal(path: &Path) -> anyhow::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .context("create Xiaomi probe ready file")?;
    file.write_all(b"ready\n")
        .context("write Xiaomi probe ready file")?;
    file.sync_all().context("sync Xiaomi probe ready file")?;
    Ok(())
}


pub(super) fn default_data_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/share/clipboard-sync"))
}

pub(super) fn unix_timestamp_ms() -> anyhow::Result<u64> {
    let value = chrono::Utc::now().timestamp_millis();
    if value <= 0 {
        bail!("system clock is invalid for Xiaomi protocol timestamp");
    }
    Ok(value as u64)
}

pub(super) fn linux_monotonic_ms() -> Option<u64> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds = uptime.split_whitespace().next()?.parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some((seconds * 1000.0) as u64)
}

pub(super) fn random_nonzero_u32() -> u32 {
    loop {
        let value = rand::rng().next_u32();
        if value != 0 {
            return value;
        }
    }
}

pub(super) fn random_nonzero_u8() -> u8 {
    loop {
        let value = (rand::rng().next_u32() & 0xff) as u8;
        if value != 0 {
            return value;
        }
    }
}

pub(super) fn yes_no(value: bool) -> &'static str {
    if value {
        "是"
    } else {
        "否"
    }
}


