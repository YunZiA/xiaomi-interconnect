use super::*;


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
    // 上次尝试时使用的端点；端点变化（手机换 IP/端口，例如重新入网）时跳过重试节流，
    // 让新端点在 2 s 发现循环内立即被尝试，而不是再等最多 3 s。
    let mut last_attempted_endpoint = HashMap::<String, SocketAddr>::new();
    let mut announced_devices = HashSet::<String>::new();

    loop {
        if crate::runtime::service_bus::service_stop_requested() {
            discovery.shutdown();
            break;
        }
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
                    if now_ms.saturating_sub(updated_at) > 86_400_000 {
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
                                continue;
                            }
                            // 缓存仅作为候选回退，不能写回实时发现，否则每轮循环都会
                            // 用旧端口覆盖手机监听器重启后刚刚通告的新端口。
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
            // 端点与上次尝试的不同：视为手机重新入网，立即尝试。
            let endpoint_changed = last_attempted_endpoint
                .get(&device_id)
                .is_some_and(|previous| *previous != endpoints[0]);
            if active_devices
                .lock()
                .map(|active| active.contains(&device_id))
                .unwrap_or(true)
                || (!endpoint_changed
                    && last_attempt.get(&device_id).is_some_and(|attempted_at| {
                        now.duration_since(*attempted_at) < REALTIME_RETRY_INTERVAL
                    }))
            {
                continue;
            }

            last_attempt.insert(device_id.clone(), now);
            last_attempted_endpoint.insert(device_id.clone(), endpoints[0]);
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
                    let _ = any_ok;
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

        let deadline = Instant::now() + REALTIME_DISCOVERY_INTERVAL;
        while Instant::now() < deadline {
            if crate::runtime::service_bus::service_stop_requested() {
                discovery.shutdown();
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
}

