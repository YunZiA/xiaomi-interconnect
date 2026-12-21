#![allow(unused_imports)]
use super::*;

pub fn probe_main() -> anyhow::Result<()> {
    let options = parse_options()?;
    let clipboard_request = load_clipboard_probe_request(&options)?;
    let target_ip = options
        .target_ip_file
        .as_deref()
        .map(read_private_target_ip)
        .transpose()?;
    if let Some(ready_file) = clipboard_request.ready_file.as_deref() {
        match std::fs::remove_file(ready_file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("remove stale Xiaomi probe ready file"),
        }
    }
    let data_dir = default_data_dir()?;
    let config = AppConfig::load_or_default(data_dir.clone());
    let paths = BootstrapPaths::for_data_dir(&data_dir);
    let profile =
        LinuxDeviceProfile::load_or_create(&paths.profile, &LinuxHardwareDescriptor::detect())
            .context("load Linux Xiaomi device profile")?;
    let identity = load_enrolled_identity(&data_dir)
        .context("load enrolled Xiaomi PC identity before AccountPair probe")?;
    if identity.did != profile.device_id_hash_base64() {
        bail!("local Xiaomi certificate DID does not match the raw device-id hash");
    }
    let mut adv_store = AdvKeyStore::load_or_create(&paths.adv_keys, &identity)
        .context("load Xiaomi adv-key store")?;
    let local_adv_key = *adv_store.local_key();
    let local_device_info =
        build_linux_trusted_device_info(&config, &profile, &identity, &local_adv_key)?;

    println!("本机状态：小米账号、三级设备证书和原始设备标识已就绪。");
    if clipboard_request.enabled() {
        println!(
            "剪贴板验证模式：发送={}，接收哈希匹配={}，内容不写入输出。",
            yes_no(clipboard_request.send_text.is_some()),
            yes_no(clipboard_request.expected_sha256.is_some()),
        );
    }
    println!(
        "正在被动发现小米设备（{} 秒）…",
        options.scan_timeout.as_secs()
    );
    let devices = discovery::scan_once(options.scan_timeout).context("scan Xiaomi Lyra peers")?;
    let endpoints = unique_kcp_endpoints(&devices, target_ip);
    println!(
        "发现 {} 台设备，得到 {} 个 KCP 候选端点。",
        devices.len(),
        endpoints.len()
    );
    if endpoints.is_empty() {
        bail!("未发现带 wifi_lan1 KCP 地址的小米设备");
    }

    let mut failures = Vec::new();
    for (index, endpoint) in endpoints.into_iter().enumerate() {
        let attempt = index + 1;
        println!("正在执行完整同账号认证 {attempt}…");
        match probe_endpoint(
            endpoint,
            &config,
            &profile,
            &identity,
            &local_adv_key,
            &local_device_info,
            &clipboard_request,
            options.response_timeout,
            None,
        ) {
            Ok(success) => {
                let mut store = TrustedPeerStore::load(&paths.trusted_peers, &identity)
                    .context("load Xiaomi trusted-peer store")?;
                let trust_update = store
                    .record_account_pair(&success.peer)
                    .context("persist authenticated Xiaomi peer")?;
                let mut d2d_store = D2dKeyStore::load(&paths.d2d_keys, &identity, &store)
                    .context("load Xiaomi D2D key store")?;
                let d2d_update = d2d_store
                    .record_device_auth(
                        &success.peer,
                        success.local_key_index,
                        success.peer_key_index,
                        success.shared_session_key,
                        &store,
                    )
                    .context("persist authenticated Xiaomi D2D session key")?;
                let adv_update = adv_store
                    .record_authenticated_remote(&success.peer, success.remote_adv_key)
                    .context("persist authenticated Xiaomi remote adv-key")?;
                print_success(
                    &success,
                    trust_update,
                    store.len(),
                    d2d_update,
                    d2d_store.len(),
                    adv_update,
                    adv_store.remote_len(),
                );
                return Ok(());
            }
            Err(error) => {
                println!("认证尝试 {attempt} 未完成：{error}");
                failures.push(error);
            }
        }
    }

    bail!(
        "所有 {} 个 KCP 候选端点均未完成双向 AccountPair/DeviceAuth",
        failures.len()
    )
}

/// Starts a background client that continuously discovers every non-PC Xiaomi
/// peer and keeps one authenticated KCP/MessageCenter session alive per device.
/// The long-lived physical route is what makes HyperOS mark this Linux PC as a
/// direct clipboard target instead of waiting for a phone-initiated route that
/// newer devices may never open on their own.
#[allow(clippy::too_many_arguments)]
pub fn spawn_realtime_outbound_manager(
    config: Arc<AppConfig>,
    profile: Arc<LinuxDeviceProfile>,
    identity: Arc<DeviceIdentity>,
    local_adv_key: [u8; ADV_KEY_LEN],
    local_device_info: Arc<Mutex<TrustedDeviceInfoFrame>>,
    commands: Arc<XiaomiServiceCommandBus>,
    connection_tracker: Arc<XiaomiServiceConnectionTracker>,
    outbound_clipboards: OutboundClipboardHistory,
) -> anyhow::Result<()> {
    let discovery = discovery::ContinuityDiscovery::new()
        .context("create Xiaomi realtime outbound discovery")?;
    discovery
        .start_browsing()
        .context("start Xiaomi realtime outbound discovery")?;

    thread::Builder::new()
        .name("xiaomi-outbound-manager".to_owned())
        .spawn(move || {
            realtime_outbound_manager_loop(
                discovery,
                config,
                profile,
                identity,
                local_adv_key,
                local_device_info,
                commands,
                connection_tracker,
                outbound_clipboards,
            );
        })
        .context("start Xiaomi realtime outbound manager")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn realtime_outbound_manager_loop(
    discovery: discovery::ContinuityDiscovery,
    config: Arc<AppConfig>,
    profile: Arc<LinuxDeviceProfile>,
    identity: Arc<DeviceIdentity>,
    local_adv_key: [u8; ADV_KEY_LEN],
    local_device_info: Arc<Mutex<TrustedDeviceInfoFrame>>,
    commands: Arc<XiaomiServiceCommandBus>,
    connection_tracker: Arc<XiaomiServiceConnectionTracker>,
    outbound_clipboards: OutboundClipboardHistory,
) {
    let local_device_id = profile.device_id_short_hex().to_ascii_lowercase();
    let expected_account_hash = discovery::account_hash_for_uid(&identity.uid);
    let active_devices = Arc::new(Mutex::new(HashSet::<String>::new()));
    let mut last_attempt = HashMap::<String, Instant>::new();
    let mut announced_devices = HashSet::<String>::new();

    loop {
        let mut candidates =
            HashMap::<String, (String, Vec<discovery::DiscoveredXiaomiDevice>)>::new();
        let endpoints_path = config.data_dir.join("xiaomi").join("ble-wlan-endpoints.json");
        if let Ok(bytes) = std::fs::read(&endpoints_path) {
            if let Ok(map) = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes) {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                for val in map.values() {
                    let updated_at = val.get("updated_at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
                    if now_ms.saturating_sub(updated_at) > 180_000 {
                        continue;
                    }
                    if let (Some(did), Some(name), Some(ip), Some(port)) = (
                        val.get("device_id").and_then(|v| v.as_str()),
                        val.get("device_name").and_then(|v| v.as_str()),
                        val.get("ip").and_then(|v| v.as_str()),
                        val.get("kcp_port").and_then(|v| v.as_u64()),
                    ) {
                        let model_name = val
                            .get("model_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let market_name = val
                            .get("market_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !ip.is_empty() && port > 0 && port <= u16::MAX as u64 {
                            let same_subnet = match (
                                lan_address::preferred_lan_ipv4()
                                    .and_then(|s| s.parse::<std::net::Ipv4Addr>().ok()),
                                ip.parse::<std::net::Ipv4Addr>().ok(),
                            ) {
                                (Some(local_ip), Some(peer_ip)) => {
                                    local_ip.octets()[..3] == peer_ip.octets()[..3]
                                }
                                _ => true,
                            };
                            if !same_subnet {
                                discovery.clear_device_wlan_endpoint(did);
                                continue;
                            }
                            discovery.update_device_wlan_endpoint(did, name, ip, port as u16);
                            discovery.update_device_metadata(
                                did,
                                name,
                                &model_name,
                                &market_name,
                            );
                            let device_id_lower = did.trim().to_ascii_lowercase();
                            if !device_id_lower.is_empty() && device_id_lower != local_device_id {
                                let synth = discovery::DiscoveredXiaomiDevice {
                                    device_id: did.to_string(),
                                    account_hash: Some(expected_account_hash),
                                    device_name: name.to_string(),
                                    name_source: "ble_00150323".to_string(),
                                    device_type: "phone".to_string(),
                                    model_name,
                                    market_name,
                                    ip_addresses: vec![ip.to_string()],
                                    hostname: format!("{did}.ble.local."),
                                    discovery_port: 0,
                                    kcp_port: Some(port as u16),
                                    kcp_endpoint_source: Some("ble_00150323".to_string()),
                                    service_type: "_xiaomi-ble._ble.local.".to_string(),
                                    service_fullname: format!("{did}._xiaomi-ble._ble.local."),
                                    protocol: discovery::DiscoveryProtocol::XiaomiBle,
                                    transport: "wlan + ble".to_string(),
                                    medium_type: Some(256 | 2),
                                    wifi_channel: None,
                                    advertised_at_ms: None,
                                    observed_at_ms: updated_at,
                                    app_data_len: None,
                                    app_data_sha256: None,
                                    trust_state: discovery::TrustState::Authenticated,
                                    connection_state: discovery::ConnectionState::Connected,
                                    sync_capable: true,
                                };
                                let entry = candidates
                                    .entry(device_id_lower)
                                    .or_insert_with(|| (name.to_string(), Vec::new()));
                                if !name.trim().is_empty() {
                                    entry.0 = name.to_string();
                                }
                                entry.1.push(synth);
                            }
                        } else {
                            discovery.clear_device_wlan_endpoint(did);
                        }
                    }
                }
            }
        }
        for device in discovery.get_xiaomi_candidates() {
            // short account hash only admits a candidate; AccountPair later
            // performs the certificate-backed trust decision.
            if !device.matches_account_hash(expected_account_hash) {
                continue;
            }
            let device_id = device.device_id.trim().to_ascii_lowercase();
            // All PC advertisements are excluded, not only the canonical local
            // id. This also hides stale mDNS aliases for this machine
            // and prevents a loopback Xiaomi AccountPair attempt.
            if device_id.is_empty()
                || device_id == local_device_id
                || device.device_type == "xiaomi_pc"
            {
                continue;
            }
            let entry = candidates
                .entry(device_id)
                .or_insert_with(|| (device.device_name.clone(), Vec::new()));
            if !device.device_name.trim().is_empty() {
                entry.0 = device.device_name.clone();
            }
            entry.1.push(device);
        }

        let now = Instant::now();
        for (device_id, (device_name, devices)) in candidates {
            if announced_devices.len() >= 256 {
                announced_devices.clear();
            }
            if announced_devices.insert(device_id.clone()) {
                emit_xiaomi_service_diagnostic("peer_discovered");
            }

            let endpoints = unique_kcp_endpoints(&devices, None);
            if endpoints.is_empty() {
                emit_xiaomi_service_diagnostic("kcp_endpoint_missing");
                continue;
            }
            if active_devices
                .lock()
                .map(|active| active.contains(&device_id))
                .unwrap_or(true)
                || last_attempt.get(&device_id).is_some_and(|attempted_at| {
                    now.duration_since(*attempted_at) < REALTIME_RETRY_INTERVAL
                })
            {
                continue;
            }

            last_attempt.insert(device_id.clone(), now);
            let inserted = active_devices
                .lock()
                .map(|mut active| active.insert(device_id.clone()))
                .unwrap_or(false);
            if !inserted {
                continue;
            }

            let config = Arc::clone(&config);
            let profile = Arc::clone(&profile);
            let identity = Arc::clone(&identity);
            let local_device_info = Arc::clone(&local_device_info);
            let commands = Arc::clone(&commands);
            let connection_tracker = Arc::clone(&connection_tracker);
            let outbound_clipboards = outbound_clipboards.clone();
            let active_devices_for_worker = Arc::clone(&active_devices);
            let device_id_for_worker = device_id.clone();
            let spawn_result = thread::Builder::new()
                .name("xiaomi-outbound-peer".to_owned())
                .spawn(move || {
                    let clipboard_request = ClipboardProbeRequest {
                        send_text: None,
                        expected_sha256: None,
                        ready_file: None,
                        settle_time: Duration::ZERO,
                    };
                    let realtime = RealtimeSessionContext {
                        discovery_device_id: &device_id_for_worker,
                        discovery_name: &device_name,
                        commands: commands.as_ref(),
                        connection_tracker: &connection_tracker,
                        outbound_clipboards: &outbound_clipboards,
                        local_device_info: &local_device_info,
                    };
                    let initial_device_info = local_device_info
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let mut any_ok = false;
                    for endpoint in endpoints {
                        emit_xiaomi_service_diagnostic("kcp_connecting");
                        match probe_endpoint(
                            endpoint,
                            &config,
                            &profile,
                            &identity,
                            &local_adv_key,
                            &initial_device_info,
                            &clipboard_request,
                            REALTIME_CONNECT_TIMEOUT,
                            Some(&realtime),
                        ) {
                            Ok(_) => {
                                any_ok = true;
                                break;
                            }
                            Err(error) => emit_xiaomi_service_diagnostic(error.diagnostic_code()),
                        }
                    }
                    if !any_ok {
                        let endpoints_path =
                            config.data_dir.join("xiaomi").join("ble-wlan-endpoints.json");
                        if let Ok(bytes) = std::fs::read(&endpoints_path) {
                            if let Ok(mut map) =
                                serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(
                                    &bytes,
                                )
                            {
                                let id_upper = device_id_for_worker.to_ascii_uppercase();
                                if let Some(entry) =
                                    map.get_mut(&id_upper).and_then(|v| v.as_object_mut())
                                {
                                    entry.insert("ip".to_string(), serde_json::Value::String(String::new()));
                                    entry.insert("kcp_port".to_string(), serde_json::Value::from(0));
                                    if let Ok(out) = serde_json::to_vec(&map) {
                                        let _ = std::fs::write(&endpoints_path, out);
                                    }
                                }
                            }
                        }
                    }
                    if let Ok(mut active) = active_devices_for_worker.lock() {
                        active.remove(&device_id_for_worker);
                    }
                });
            if spawn_result.is_err() {
                if let Ok(mut active) = active_devices.lock() {
                    active.remove(&device_id);
                }
            }
        }

        thread::sleep(REALTIME_DISCOVERY_INTERVAL);
    }
}

