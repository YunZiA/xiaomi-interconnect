#![allow(unused_imports)]
use super::*;

pub(super) fn make_physical_request(
    config: &AppConfig,
    physical_device_id: &str,
    account_uid: &str,
    private_data: &[u8],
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
            device_name: config.device_name.clone(),
            field7_unknown: 0,
            field8_unknown: String::new(),
            group_id: 0,
            wifi_capabilities: Some(WifiCapabilites { value: 0x0078_bcef }),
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
        network_infos: vec![
            NetworkInfo {
                medium_type: WIFI_LAN1_MEDIUM_TYPE,
                state: 0,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            },
            NetworkInfo {
                medium_type: 32,
                state: 0,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            },
        ],
        ext_options: Some(PhysConnExtOptions {
            exclusive_conn: Some(OptionalBool { value: false }),
        }),
    })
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

pub(super) fn print_success(
    success: &AttemptSuccess,
    update: TrustUpdate,
    trusted_count: usize,
    d2d_update: D2dKeyUpdate,
    d2d_key_count: usize,
    adv_update: AdvKeyUpdate,
    remote_adv_key_count: usize,
) {
    let subject = &success.peer.subject;
    println!("双向同账号 AccountPair/DeviceAuth 已完成。");
    println!(
        "手机证书：Lyra=是，UID 长度={}，DID 长度={}，设备类型={}，能力字段={}。",
        subject.uid.len(),
        subject.did.len(),
        subject.device_type,
        if subject.ability.is_some() {
            "存在"
        } else {
            "不存在"
        },
    );
    println!(
        "通道状态：物理设备类型={}，手机认证帧={}，Linux 认证帧={}，认证私有数据={} 字节，逻辑响应私有数据={} 字节，D2D 密钥已安装={}。",
        success.physical_device_type,
        success.auth_frames,
        success.client_auth_payloads,
        success.peer_private_data_len,
        success.logical_response_private_data_len,
        yes_no(success.d2d_keys_installed),
    );
    println!(
        "可信设备记录：本次={}，当前同账号记录数={}。",
        match update {
            TrustUpdate::Inserted => "新增",
            TrustUpdate::Unchanged => "未变化",
            TrustUpdate::Rotated => "已安全轮换公钥",
        },
        trusted_count,
    );
    println!(
        "D2D 会话密钥记录：本次={}，当前可快速连接记录数={}。",
        match d2d_update {
            D2dKeyUpdate::Inserted => "新增",
            D2dKeyUpdate::Unchanged => "未变化",
            D2dKeyUpdate::Replaced => "已安全替换",
        },
        d2d_key_count,
    );
    println!(
        "Networking 通道：收到载荷={}，其中其他载荷={}，MessageCenter 载荷={}，TrustedDeviceInfo 应答={}，已收到手机设备信息={}，已取得手机 AdvKey=是，已向手机回复 Linux AdvKey={}。",
        success.networking_payloads_received,
        success.other_networking_payloads_received,
        success.message_center_payloads_received,
        yes_no(success.device_info_reply_received),
        yes_no(success.remote_device_info_received),
        yes_no(success.local_adv_key_sent),
    );
    println!(
        "AdvKey 记录：本次={}，当前远端记录数={}。",
        match adv_update {
            AdvKeyUpdate::Inserted => "新增",
            AdvKeyUpdate::Unchanged => "未变化",
            AdvKeyUpdate::Rotated => "已安全轮换",
        },
        remote_adv_key_count,
    );
    if success.clipboard_send_requested || success.clipboard_expect_requested {
        println!(
            "剪贴板通道：请求发送={}，实际发送={}，收到 universalClipboard={}，其中可解析文本={}，期望哈希匹配={}。",
            yes_no(success.clipboard_send_requested),
            yes_no(success.clipboard_sent),
            success.clipboard_messages_received,
            success.clipboard_text_messages_received,
            yes_no(success.clipboard_expected_match),
        );
    }
}

pub(super) fn build_linux_trusted_device_info(
    config: &AppConfig,
    profile: &LinuxDeviceProfile,
    identity: &DeviceIdentity,
    local_adv_key: &[u8; ADV_KEY_LEN],
) -> anyhow::Result<TrustedDeviceInfoFrame> {
    if identity.uid.is_empty() {
        bail!("Xiaomi account UID is unavailable for trusted-device sync");
    }
    let account_id = hex::encode(Sha256::digest(identity.uid.as_bytes()));
    let device_name = if config.device_name.trim().is_empty() {
        "Linux PC".to_owned()
    } else {
        config.device_name.chars().take(128).collect()
    };
    let same_account_credential = build_same_account_certificate_credential(identity)?;
    let state_ver = 30000
        + ((std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            % 2700) as u32);
    let (wifi_mac, _) = crate::platform::wifi_p2p::local_wifi_mac_and_freq();
    let bt_mac = crate::platform::wifi_p2p::local_bluetooth_mac();
    let mut online_codes = std::collections::HashMap::new();
    for medium in [256_u32, 128, 32, 16384, 2] {
        online_codes.insert(medium, state_ver);
    }
    Ok(TrustedDeviceInfoFrame {
        device_name,
        device_type: 2,
        device_id: profile.device_id_short_hex(),
        device_id_short: profile.device_id_short_hex(),
        br_mac: bt_mac.clone(),
        wifi_mac,
        softbus_features: 0xbfef,
        account_id,
        business_services: sync_frame::linux_pc_business_services(),
        adv_key: local_adv_key.to_vec(),
        trusted_group: Some(TrustedGroupInfoFrame {
            trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
            same_account_credential,
            ..Default::default()
        }),
        // HyperOS only runs DeviceUtils::Merge when one of its tracked fields
        // changes. BuildRegion itself is not part of CheckForDeviceUpdates, so
        // a zero/reused state version can leave an older region cached forever.
        // A fresh positive int16-compatible value forces the native merge, which
        // then copies BuildRegion together with the rest of the device record.
        state_version: state_ver,
        mdns_online_code: state_ver,
        online_codes,
        build_region: "cn".to_owned(),
        market_name: "Linux PC".to_owned(),
        medium_types: WIFI_LAN_MEDIUM_GROUP | 32 | 2,
        model_name: "Linux PC".to_owned(),
        wifi_switch: 1,
        wifi_connect_status: 1,
        ble_switch: 1,
        lyra_switch: 1,
        os_version: std::env::consts::OS.to_owned(),
        bond_ble_mac: bt_mac,
        origin_account_id: identity.uid.clone(),
        // The phone's channel layer resolves the peer address from these
        // fields; without them its channel request fails with 15011
        // ("logical conn no device link addr").
        kcp_port: u32::from(discovery::FIXED_INBOUND_KCP_PORT),
        uid: identity.uid.parse::<u32>().unwrap_or(0),
        ip: lan_address::preferred_lan_ipv4().unwrap_or_default(),
        ssid: lan_address::preferred_lan_ssid().unwrap_or_default(),
        ..Default::default()
    })
}

pub(super) fn unique_kcp_endpoints(
    devices: &[discovery::DiscoveredXiaomiDevice],
    target_ip: Option<IpAddr>,
) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    for endpoint in devices
        .iter()
        .flat_map(discovery::DiscoveredXiaomiDevice::kcp_socket_addresses)
    {
        // HyperOS 4 advertises the same KCP port on IPv6, but its native
        // transport classifies that route as `wifi_lan` (0x80) instead of the
        // advertised `wifi_lan1` (0x100). The phone then rejects the physical
        // sync with 16037. Lyra's usable clipboard route is the IPv4
        // `wifi_lan1` endpoint, so do not create a noisy doomed IPv6 attempt.
        if endpoint.is_ipv6() {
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

pub(super) fn read_private_target_ip(path: &Path) -> anyhow::Result<IpAddr> {
    let metadata = std::fs::metadata(path).context("inspect private target-ip file")?;
    if metadata.len() == 0 || metadata.len() > 128 {
        bail!("private target-ip file must contain 1..=128 bytes");
    }
    let value = std::fs::read_to_string(path).context("read private target-ip file")?;
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        bail!("private target-ip file is invalid");
    }
    value
        .parse::<IpAddr>()
        .context("parse private target-ip file")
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

pub(super) fn read_private_probe_file(path: &Path, purpose: &str) -> anyhow::Result<Vec<u8>> {
    let mut file = OpenOptions::new()
        .read(true)
        .open(path)
        .with_context(|| format!("open private {purpose} file"))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("inspect private {purpose} file"))?;
    let maximum = ADVANCED_TEXT_THRESHOLD_BYTES as u64;
    if metadata.len() == 0 || metadata.len() > maximum {
        bail!("private {purpose} file must contain 1..={ADVANCED_TEXT_THRESHOLD_BYTES} bytes");
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read private {purpose} file"))?;
    if bytes.is_empty() || bytes.len() > ADVANCED_TEXT_THRESHOLD_BYTES {
        bail!("private {purpose} file must contain 1..={ADVANCED_TEXT_THRESHOLD_BYTES} bytes");
    }
    Ok(bytes)
}

pub(super) fn load_clipboard_probe_request(options: &Options) -> anyhow::Result<ClipboardProbeRequest> {
    let send_text = options
        .clipboard_send_file
        .as_deref()
        .map(|path| {
            let bytes = read_private_probe_file(path, "clipboard-send")?;
            String::from_utf8(bytes).context("private clipboard-send file is not UTF-8")
        })
        .transpose()?;
    let expected_sha256 = options
        .clipboard_expect_file
        .as_deref()
        .map(|path| {
            read_private_probe_file(path, "clipboard-expect").map(|bytes| sha256_bytes(&bytes))
        })
        .transpose()?;

    Ok(ClipboardProbeRequest {
        send_text,
        expected_sha256,
        ready_file: options.ready_file.clone(),
        settle_time: options.clipboard_wait,
    })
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

pub(super) fn parse_options() -> anyhow::Result<Options> {
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scan-seconds" => {
                let value = args
                    .next()
                    .context("--scan-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --scan-seconds")?;
                options.scan_timeout = Duration::from_secs(value.clamp(1, 60));
            }
            "--response-seconds" => {
                let value = args
                    .next()
                    .context("--response-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --response-seconds")?;
                options.response_timeout = Duration::from_secs(value.clamp(1, 300));
            }
            "--clipboard-wait-seconds" => {
                let value = args
                    .next()
                    .context("--clipboard-wait-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --clipboard-wait-seconds")?;
                options.clipboard_wait = Duration::from_secs(value.clamp(1, 60));
            }
            "--clipboard-send-file" => {
                options.clipboard_send_file = Some(PathBuf::from(
                    args.next()
                        .context("--clipboard-send-file requires a path")?,
                ));
            }
            "--clipboard-expect-file" => {
                options.clipboard_expect_file = Some(PathBuf::from(
                    args.next()
                        .context("--clipboard-expect-file requires a path")?,
                ));
            }
            "--ready-file" => {
                options.ready_file = Some(PathBuf::from(
                    args.next().context("--ready-file requires a path")?,
                ));
            }
            "--target-ip-file" => {
                options.target_ip_file = Some(PathBuf::from(
                    args.next().context("--target-ip-file requires a path")?,
                ));
            }
            "--help" | "-h" => {
                println!(
                    "用法: cargo run --bin xiaomi_account_pair_probe -- [--scan-seconds N] [--response-seconds N] [--clipboard-send-file PATH] [--clipboard-expect-file PATH] [--clipboard-wait-seconds N] [--ready-file PATH] [--target-ip-file PATH]"
                );
                std::process::exit(0);
            }
            _ => bail!("unknown argument {arg}"),
        }
    }
    Ok(options)
}

pub(super) fn default_data_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/share/clipboard-sync"))
}

pub(super) fn current_lyra_state_version() -> anyhow::Result<u16> {
    let seconds = chrono::Utc::now().timestamp();
    if seconds <= 0 {
        bail!("system clock is invalid for Xiaomi Lyra state version");
    }
    // TrustedDeviceInfoInner stores this field as a signed 16-bit value. Keep
    // it positive while changing it at least once per second so HyperOS does
    // not suppress a device-info merge as an unchanged record.
    let version = (seconds % i64::from(i16::MAX)) as u16;
    Ok(version.max(1))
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
        let value = OsRng.next_u32();
        if value != 0 {
            return value;
        }
    }
}

pub(super) fn random_nonzero_u8() -> u8 {
    loop {
        let value = (OsRng.next_u32() & 0xff) as u8;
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


