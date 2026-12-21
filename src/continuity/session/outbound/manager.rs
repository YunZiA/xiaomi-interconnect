use super::*;

fn cached_automatic_device_type(value: &serde_json::Value) -> Option<u8> {
    crate::continuity::discovery::endpoint_cache::automatic_cached_type(value)
}

#[cfg(test)]
mod admission_tests {
    use super::cached_automatic_device_type;

    #[test]
    fn cached_endpoints_require_a_known_mobile_type() {
        for kind in [1, 2] {
            assert_eq!(cached_automatic_device_type(&serde_json::json!({ "device_type": kind })), Some(kind));
        }
        for value in [serde_json::json!({}), serde_json::json!({ "device_type": "phone" }),
            serde_json::json!({ "device_type": 0 }), serde_json::json!({ "device_type": 3 }),
            serde_json::json!({ "device_type": 4 }), serde_json::json!({ "device_type": 19 }),
            serde_json::json!({ "device_type": 257 })] {
            assert_eq!(cached_automatic_device_type(&value), None);
        }
    }
}

/// 为同账号手机和平板保持经过认证的 KCP/MessageCenter 会话。
/// 自动建链白名单不影响发现以及由对端发起的连接。
#[allow(clippy::too_many_arguments)]
pub fn spawn_realtime_outbound_manager(
    shared_discovery: Option<Arc<discovery::ContinuityDiscovery>>,
    host: Arc<dyn crate::continuity::sdk::host_adapter::HostAdapter>,
    config: Arc<EngineConfig>,
    profile: Arc<LinuxDeviceProfile>,
    identity: Arc<DeviceIdentity>,
    local_adv_key: [u8; ADV_KEY_LEN],
    local_device_info: Arc<Mutex<PublishedDeviceInfo>>,
    commands: Arc<XiaomiServiceCommandBus>,
    connection_tracker: Arc<XiaomiServiceConnectionTracker>,
    bindings: SessionBindings,
) -> anyhow::Result<()> {
    let (discovery, owns_discovery) = match shared_discovery {
        Some(existing) => (existing, false),
        None => {
            let created = discovery::ContinuityDiscovery::new(bindings.p2p.policy.clone(), host.clone())
                .context("create Xiaomi realtime outbound discovery")?;
            created
                .start_browsing()
                .context("start Xiaomi realtime outbound discovery")?;
            (Arc::new(created), true)
        }
    };

    thread::Builder::new()
        .name("xiaomi-outbound-manager".to_owned())
        .spawn(move || {
            realtime_outbound_manager_loop(
                discovery,
                owns_discovery,
                host,
                config,
                profile,
                identity,
                local_adv_key,
                local_device_info,
                commands,
                connection_tracker,
                bindings,
            );
        })
        .context("start Xiaomi realtime outbound manager")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn realtime_outbound_manager_loop(
    discovery: Arc<discovery::ContinuityDiscovery>,
    owns_discovery: bool,
    host: Arc<dyn crate::continuity::sdk::host_adapter::HostAdapter>,
    config: Arc<EngineConfig>,
    profile: Arc<LinuxDeviceProfile>,
    identity: Arc<DeviceIdentity>,
    local_adv_key: [u8; ADV_KEY_LEN],
    local_device_info: Arc<Mutex<PublishedDeviceInfo>>,
    commands: Arc<XiaomiServiceCommandBus>,
    connection_tracker: Arc<XiaomiServiceConnectionTracker>,
    bindings: SessionBindings,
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
        if commands.is_stopped() {
            if owns_discovery {
                discovery.shutdown();
            }
            break;
        }
        let mut candidates =
            HashMap::<String, (String, Vec<discovery::DiscoveredXiaomiDevice>)>::new();
        let observed = discovery.get_xiaomi_candidates();
        // 缓存只属于其登录账号；旧版未记录类型的端点等下一次真实设备信息交换再使用。
        if let Some(map) = crate::continuity::discovery::endpoint_cache::load_account_endpoints(&config.data_dir, Some(&identity.uid)) {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                for val in map.values() {
                    let Some(device_type) = cached_automatic_device_type(val) else {
                        continue;
                    };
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
                            let local_ip = interconnect_core::sdk::protocol::lan_ip::preferred_lan_ipv4(
                                host.local_interfaces(),
                            );
                            if !crate::continuity::discovery::endpoint_cache::is_same_ipv4_subnet(
                                local_ip, ip, false,
                            ) {
                                continue;
                            }
                            // 缓存仅作为候选回退，不能写回实时发现，否则每轮循环都会
                            // 用旧端口覆盖手机监听器重启后刚刚通告的新端口。
                            let device_id_lower = did.trim().to_ascii_lowercase();
                            if !device_id_lower.is_empty() && device_id_lower != local_device_id {
                                if observed.iter().any(|device| {
                                    device.device_id.eq_ignore_ascii_case(&device_id_lower)
                                        && (!device.supports_automatic_session()
                                            || !device.matches_account_hash(expected_account_hash))
                                }) {
                                    continue;
                                }
                                let synth = discovery::DiscoveredXiaomiDevice {
                                    device_id: did.to_string(),
                                    account_hash: Some(expected_account_hash),
                                    device_name: name.to_string(),
                                    name_source: "ble_00150323".to_string(),
                                    device_type: discovery::lyra_device_type_label(device_type),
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
                                    trust_state: discovery::TrustState::Unknown,
                                    connection_state: discovery::ConnectionState::NotConnected,
                                    sync_capable: false,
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
        for device in observed {
            // 短账号哈希仅用于候选筛选，AccountPair 才负责后续证书认证。
            if !device.matches_account_hash(expected_account_hash) {
                continue;
            }
            let device_id = device.device_id.trim().to_ascii_lowercase();
            if device_id.is_empty()
                || device_id == local_device_id
                || !device.supports_automatic_session()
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
                bindings.events.emit_xiaomi_service_diagnostic("peer_discovered");
            }

            let endpoints = unique_kcp_endpoints(&devices, None);
            if endpoints.is_empty() {
                bindings.events.emit_xiaomi_service_diagnostic("kcp_endpoint_missing");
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
            let bindings = bindings.clone();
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
                        bindings: &bindings,
                        local_device_info: &local_device_info,
                    };
                    let initial_device_info = local_device_info
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let mut any_ok = false;
                    for endpoint in endpoints {
                        bindings.events.emit_xiaomi_service_diagnostic("kcp_connecting");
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
                            Err(error) => bindings.events.emit_xiaomi_service_diagnostic(error.diagnostic_code()),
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
            if commands.is_stopped() {
                discovery.shutdown();
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
}

