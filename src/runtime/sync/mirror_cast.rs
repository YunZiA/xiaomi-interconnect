//! 妙享投屏的线路选择和开屏信令。优先使用 SDK 认证 WLAN，必要时经 BLE 刷新地址或协商直连。

mod native;

use super::{
    ble_credentials::BleBusinessCredentials, fallback_persisted_kcp_addr, save_peer_d2d_key,
};
use crate::{
    continuity::auth::d2d_cipher::DirectionalD2dKeys,
    runtime::Runtime,
    services::mirror::{
        ble_gatt::{BleMirrorLanPolicy, MirrorBleNegotiatedEndpoint, MirrorGattSession},
        protocol::{
            MirrorCastMessage, ProtoScreenAction, MIRROR_CAST_FULL_SERVICE_NAME,
            MIRROR_CAST_PACKAGE, MIRROR_CAST_TRUST_LEVEL,
        },
        session::CastSessionState,
    },
};
use anyhow::{bail, Context};
use interconnect_core::{
    driver_api::StopToken,
    sdk::{
        host_adapter::HostAdapter,
        protocol::{
            ble_session::business_request,
            p2p::{P2pDataChannel, P2pDial, P2pOpening},
        },
        P2pPreference, ShortDeviceId,
    },
};
use std::{
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

/// 数据通道已建立后等待手机下发 ON_CREATE 并开始 RTSP 推流的期限。
const MIRROR_DATA_STARTUP_TIMEOUT: Duration = Duration::from_secs(25);
const MIRROR_DATA_MAX_DURATION: Duration = Duration::from_secs(3600);

/// 当前发现地址能在活动接口上直达时，仅尝试同网投屏。历史缓存地址不能单独作此判断。
fn on_active_lan(
    addresses: &[String],
    interfaces: &[interconnect_core::driver_api::network::LocalInterfaceInfo],
) -> bool {
    addresses.iter().filter_map(|ip| ip.parse::<std::net::Ipv4Addr>().ok()).any(|ip| {
        !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local()
            && interfaces.iter().any(|iface| {
                iface.running && !iface.point_to_point && !iface.netmask.is_unspecified()
                    && iface.address != ip && (iface.address & iface.netmask) == (ip & iface.netmask)
            })
    })
}

/// 重新协商时排除本次操作中已经失败的局域网地址。
pub(crate) fn next_ble_lan_policy(
    failed_lan_addrs: &[SocketAddr],
    force_p2p: bool,
) -> BleMirrorLanPolicy {
    if force_p2p {
        BleMirrorLanPolicy::ForceP2p
    } else {
        BleMirrorLanPolicy::AllowExcept(failed_lan_addrs.to_vec())
    }
}

/// 在尚无已就绪 WLAN 会话时，判断是否应先执行 20 秒原生 WLAN 拨号再回退 BLE 协商。
/// 异网且存在可用 BLE 路由时跳过盲拨，直接交由 BLE 刷新地址或协商 P2P。
fn should_dial_native_wlan_before_ble(
    same_lan: bool,
    has_ble_route: bool,
    lan_addr: Option<SocketAddr>,
) -> bool {
    same_lan || !has_ble_route || lan_addr.is_some_and(|addr| addr.ip().is_loopback())
}

impl Runtime {
    fn persist_mirror_d2d_key(
        &self,
        generation: &Arc<super::ServiceGeneration>,
        stop: &StopToken,
        data_dir: &Path,
        dev_id_upper: &str,
        peer_did: Option<&str>,
        learned: ([u8; 32], u32),
    ) -> anyhow::Result<()> {
        stop.with_running(|| {
            self.check_native_mirror_run(stop)?;
            generation
                .peers
                .write()?
                .ble_learned_d2d
                .insert(dev_id_upper.to_string(), learned);
            if let Some(did) = peer_did {
                save_peer_d2d_key(data_dir, did, learned.0, learned.1, None);
            }
            Ok(())
        })
    }

    /// 返回值表示投屏操作是否已提交。建链和播放失败由所属操作异步报告。
    pub(crate) fn send_xiaomi_mirror_cast(self: &Arc<Self>, target_device_id: &str) -> bool {
        let Some(generation) = self.transport.current_generation() else {
            return false;
        };
        let Some(stop) = self.engine.stop_token() else {
            return false;
        };
        if self.check_native_mirror_run(&stop).is_err() {
            return false;
        }
        let target = target_device_id.trim().to_string();
        let devices = self.current_visible_discovered_devices();
        let matched_device = if target.is_empty() {
            devices
                .iter()
                .find(|d| d.capabilities().screen_mirror && !d.kcp_socket_addresses().is_empty())
                .or_else(|| devices.iter().find(|d| d.capabilities().screen_mirror))
        } else {
            match super::resolve_visible_device(&devices, &target) {
                Ok(Some(device)) if !device.capabilities().screen_mirror => {
                    self.set_last_error("该设备不支持镜像投屏");
                    return false;
                }
                Ok(device) => device,
                Err(error) => {
                    self.set_last_error(format!("投屏目标无效：{error}"));
                    return false;
                }
            }
        }
        .cloned();
        let Some(matched_device) = matched_device else {
            return false;
        };
        // 关闭旧操作的 cast 租约，避免无请求标识的停止命令或迟到响应误投给新操作。
        if self
            .plugin_host
            .cast
            .operation_for(&matched_device.device_id)
            .is_some_and(|operation| operation.is_stopped())
        {
            if let (Some(peer), Some(routes)) = (
                self.resolve_sdk_peer(&matched_device.device_id),
                self.engine.routing_handle(),
            ) {
                if let Some(sender) =
                    routes.sender_for(&peer.to_string(), MIRROR_CAST_FULL_SERVICE_NAME)
                {
                    sender.close();
                }
            }
        }
        let mut targets = vec![matched_device.device_id.as_str(), target.as_str()];
        targets.extend(matched_device.ip_addresses.iter().map(String::as_str));
        let operation = self.plugin_host.cast.begin_operation(&targets, &stop);
        let worker_operation = operation.clone();
        use crate::host::logging::{Operation, Reason, Stage, Timer, Trace};
        let trace = Trace::background(Operation::Cast);
        let runtime = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("xiaomi-mirror-initiator".into())
            .spawn(move || trace.run(|| {
                let timer = Timer::start(Stage::Connect);
                if let Err(err) = runtime.start_mirror_via_continuity_kcp(
                    &generation,
                    matched_device,
                    &worker_operation,
                ) {
                    timer.finish(Some(if worker_operation.is_stopped() { Reason::Cancelled } else { Reason::Unavailable }));
                    tracing::warn!(%target, ?err, "投屏线路开通失败");
                    if !worker_operation.is_stopped() {
                        runtime.plugin_host.cast.finish_operation(&worker_operation);
                        runtime.set_last_error(format!("投屏连接失败：{err}"));
                    }
                } else {
                    timer.finish(None);
                }
            }))
            .is_ok();
        if !spawned {
            self.plugin_host.cast.finish_operation(&operation);
        }
        spawned
    }

    fn start_mirror_via_continuity_kcp(
        self: &Arc<Self>,
        generation: &Arc<super::ServiceGeneration>,
        matched_device: crate::continuity::discovery::mdns::DiscoveredXiaomiDevice,
        stop: &Arc<StopToken>,
    ) -> anyhow::Result<()> {
        self.check_native_mirror_run(stop)?;
        let data_dir = self.identity_data_dir();
        let dev_id_upper = matched_device.device_id.trim().to_ascii_uppercase();
        let peer_did = self.current_credential().and_then(|account| {
            super::devices::peer_did_for_short_id_in_account(
                &data_dir,
                &dev_id_upper,
                &account.user_id,
            )
        });
        let pin = peer_did.as_deref().and_then(ShortDeviceId::from_cert_did);
        let BleBusinessCredentials {
            mut d2d_keys,
            mut peer_key_index,
            identity,
            local_cred,
            local_device_info,
        } = self.prepare_ble_credentials(Some(&dev_id_upper), peer_did.as_deref());
        let mut failed_lan_addrs = Vec::new();
        let mut lan_err = None;
        let interfaces = crate::platform::net_interfaces::ipv4_interfaces()?;
        let same_lan = on_active_lan(&matched_device.ip_addresses, &interfaces);
        let force_p2p = !same_lan && self.p2p_policy.p2p_preference() == P2pPreference::Always;
        let ble_route = self
            .admitted_ble_route_endpoint(&dev_id_upper)
            .zip(self.ble_central());
        if !force_p2p {
            if let Some(peer) = self.ready_native_mirror_peer(&matched_device, pin) {
                return self.open_native_mirror_cast(&peer, stop);
            }
            let kcp_addrs = matched_device.kcp_socket_addresses();
            let lan_addr = kcp_addrs
                .iter()
                .copied()
                .find(|addr| {
                    crate::continuity::transport::p2p::is_on_active_local_subnet(*addr, &interfaces)
                })
                .or_else(|| {
                    fallback_persisted_kcp_addr(
                        &data_dir,
                        &matched_device.device_id,
                        self.current_credential()
                            .as_ref()
                            .map(|token| token.user_id.as_str()),
                    )
                })
                .or_else(|| ble_route.is_none().then(|| kcp_addrs.first().copied()).flatten());
            if should_dial_native_wlan_before_ble(same_lan, ble_route.is_some(), lan_addr) {
                match self.wait_native_mirror_peer(&matched_device, pin, lan_addr, false, stop) {
                    Ok(peer) => return self.open_native_mirror_cast(&peer, stop),
                    Err(err) => {
                        self.check_native_mirror_run(stop)?;
                        if same_lan {
                            return Err(err).context("同网投屏连接失败，已保留当前 Wi-Fi");
                        }
                        if let Some(lan_addr) = lan_addr {
                            failed_lan_addrs.push(lan_addr);
                        }
                        tracing::warn!(?lan_addr, %err, "原生 WLAN 未就绪，尝试 BLE 网络协商");
                        lan_err = Some(err);
                    }
                }
            } else {
                if let Some(lan_addr) = lan_addr {
                    failed_lan_addrs.push(lan_addr);
                }
                tracing::warn!(?lan_addr, "原生 WLAN 未就绪，尝试 BLE 网络协商");
                lan_err = Some(anyhow::anyhow!("当前未处于同一局域网，直接经 BLE 协商网络"));
            }
        }

        let Some((endpoint, adapter)) = ble_route else {
            if let Some(err) = lan_err {
                bail!("局域网直连失败且当前无可用 BLE 路由回退至 Wi-Fi Direct：{err}");
            }
            bail!(
                "设备 {} 无局域网 KCP 地址且无可用 BLE 路由",
                matched_device.device_id
            );
        };
        if lan_err.is_some() {
            use crate::host::logging::{FallbackRoute, Reason, Timer};
            Timer::fallback(FallbackRoute::WlanToBle, Reason::Unavailable);
        }
        let account_generation = self.account_session_generation();
        {
            self.check_native_mirror_run(stop)?;
            let lan_policy = next_ble_lan_policy(&failed_lan_addrs, force_p2p);
            let local_dev_name = self.device_name();
            let can_connect = || {
                self.account_session_generation() == account_generation
                    && !stop.is_stopped()
                    && self.effective_mirror_relay_enabled()
                    && self.is_ble_endpoint_admitted(&dev_id_upper, &endpoint)
            };
            let (negotiated, ble_handoff) = crate::host::async_rt::block_on_borrowed(async {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => Err(interconnect_core::driver_api::StopRequested.into()),
                    result = MirrorGattSession::negotiate_mirror_p2p_over_gatt(
                        adapter.clone(), endpoint.clone(), self.local_ble_short_id(), &local_dev_name,
                        d2d_keys.clone(), peer_key_index, local_cred.clone(), identity.clone(),
                        local_device_info.clone(), lan_policy, &can_connect, &self.p2p_policy,
                    ) => result,
                }
            })?;
            self.check_native_mirror_run(stop)?;
            let learned = match &negotiated {
                MirrorBleNegotiatedEndpoint::Lan { learned_d2d, .. }
                | MirrorBleNegotiatedEndpoint::P2p { learned_d2d, .. }
                | MirrorBleNegotiatedEndpoint::LocalGo { learned_d2d, .. } => *learned_d2d,
            };
            if let Some(learned) = learned {
                self.persist_mirror_d2d_key(
                    generation,
                    stop,
                    &data_dir,
                    &dev_id_upper,
                    peer_did.as_deref(),
                    learned,
                )?;
                d2d_keys = Some(DirectionalD2dKeys::from_shared_session_key(learned.0));
                peer_key_index = Some(learned.1);
            }
            match negotiated {
                MirrorBleNegotiatedEndpoint::Lan { kcp_addr, .. } => {
                    drop(ble_handoff);
                    let peer = self.wait_native_mirror_peer(
                        &matched_device,
                        pin,
                        Some(kcp_addr),
                        true,
                        stop,
                    ).context("手机已报告同网地址，未切换到 Wi-Fi 直连")?;
                    self.open_native_mirror_cast(&peer, stop)
                }
                MirrorBleNegotiatedEndpoint::P2p {
                    p2p_config,
                    kcp_addr,
                    cast_local_id,
                    peer_logical_id,
                    logi_conn_id_cast,
                    channel_client,
                    ..
                } => {
                    let local = self.sdk_host.snapshot().local_device;
                    let dial = P2pDial {
                        opening: P2pOpening::Resume {
                            local: cast_local_id,
                            remote: peer_logical_id,
                            id: logi_conn_id_cast,
                        },
                        request: business_request(
                            true,
                            MIRROR_CAST_FULL_SERVICE_NAME.into(),
                            channel_client.connection_private_data_for_app(MIRROR_CAST_PACKAGE),
                            MIRROR_CAST_TRUST_LEVEL,
                            15_000,
                            32,
                        ),
                        channel: &channel_client,
                        identity: identity.as_ref(),
                        credential: local_cred.as_ref(),
                        keys: d2d_keys.as_ref(),
                        peer_key_index,
                        fallback_short_id: self.local_ble_short_id(),
                        device_name: &local.device_name,
                        device_type: identity.as_ref().map_or(local.device_type, |id| id.device_type),
                    };
                    let channel = dial.connect(
                        &self.p2p_policy,
                        &p2p_config,
                        kcp_addr,
                        stop,
                        || self.check_native_mirror_run(stop),
                        |key| {
                            self.persist_mirror_d2d_key(
                                generation,
                                stop,
                                &data_dir,
                                &dev_id_upper,
                                peer_did.as_deref(),
                                key,
                            )
                        },
                    )?;
                    // 数据协商完成才让后台 GATT 重新使用设备锁和通知订阅。
                    drop(ble_handoff);
                    self.run_mirror_data_loop(
                        &matched_device.device_id,
                        peer_did.as_deref(),
                        kcp_addr,
                        channel,
                        stop,
                    )?;
                    self.plugin_host.cast.finish_operation(stop);
                    Ok(())
                }
                MirrorBleNegotiatedEndpoint::LocalGo {
                    hosted,
                    cast_local_id,
                    peer_logical_id,
                    logi_conn_id_cast,
                    channel_client,
                    ..
                } => {
                    let local = self.sdk_host.snapshot().local_device;
                    let go_addr = std::net::SocketAddr::new(
                        std::net::IpAddr::V4(hosted.local_addr()),
                        0,
                    );
                    let dial = P2pDial {
                        opening: P2pOpening::Resume {
                            local: cast_local_id,
                            remote: peer_logical_id,
                            id: logi_conn_id_cast,
                        },
                        request: business_request(
                            true,
                            MIRROR_CAST_FULL_SERVICE_NAME.into(),
                            channel_client.connection_private_data_for_app(MIRROR_CAST_PACKAGE),
                            MIRROR_CAST_TRUST_LEVEL,
                            15_000,
                            32,
                        ),
                        channel: &channel_client,
                        identity: identity.as_ref(),
                        credential: local_cred.as_ref(),
                        keys: d2d_keys.as_ref(),
                        peer_key_index,
                        fallback_short_id: self.local_ble_short_id(),
                        device_name: &local.device_name,
                        device_type: identity.as_ref().map_or(local.device_type, |id| id.device_type),
                    };
                    let channel = dial.accept_hosted(
                        &self.p2p_policy,
                        hosted,
                        stop,
                        || self.check_native_mirror_run(stop),
                        |key| {
                            self.persist_mirror_d2d_key(
                                generation,
                                stop,
                                &data_dir,
                                &dev_id_upper,
                                peer_did.as_deref(),
                                key,
                            )
                        },
                    )?;
                    drop(ble_handoff);
                    self.run_mirror_data_loop(
                        &matched_device.device_id,
                        peer_did.as_deref(),
                        go_addr,
                        channel,
                        stop,
                    )?;
                    self.plugin_host.cast.finish_operation(stop);
                    Ok(())
                }
            }
        }
    }

    fn run_mirror_data_loop(
        &self,
        dev_id: &str,
        peer_did: Option<&str>,
        endpoint: SocketAddr,
        mut channel: P2pDataChannel,
        stop: &StopToken,
    ) -> anyhow::Result<()> {
        self.check_native_mirror_run(stop)?;
        *self.last_error.lock() = None;
        let ip = endpoint.ip().to_string();
        self.plugin_host.mirror_cast.set_peer_ip(dev_id, &ip);
        if let Some(did) = peer_did {
            self.plugin_host.mirror_cast.set_peer_ip(did, &ip);
        }
        let service = MIRROR_CAST_FULL_SERVICE_NAME;
        let sender = self.plugin_host.register_route_sender(dev_id, service);
        anyhow::ensure!(sender.mark_established(), "投屏数据通道租约已失效");
        let signaling = sender.sender();
        let lease = signaling.lease_id().key();
        let _guard = MirrorDataLease {
            runtime: self,
            peer: dev_id,
            lease,
            _heavy: crate::host::memory::begin_heavy_work("mirror_session_ended"),
        };
        let submit = |channel: &mut P2pDataChannel, bytes: &[u8]| {
            use crate::services::mirror::protocol::trace;
            trace::packet(dev_id, lease, "tx", "generated", bytes);
            let result = channel.send_rpc(bytes);
            self.plugin_host
                .mirror_cast
                .signal_result(dev_id, lease, bytes, result.is_ok());
            result
        };
        let session_id = interconnect_core::sdk::util::clock::unix_ms().max(1);
        let open_frame = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
            session_id, 0, 0, 0,
        ))
        .encode();
        self.check_native_mirror_run(stop)?;
        submit(&mut channel, &open_frame).context("提交投屏开通信令失败")?;
        for frame in self.plugin_host.mirror_cast.build_sink_bootstrap_frames() {
            self.check_native_mirror_run(stop)?;
            submit(&mut channel, &frame).context("提交投屏初始化握手信令失败")?;
        }
        channel
            .flush(Duration::from_secs(3))
            .context("等待投屏开通信令发送完成失败")?;
        let start = Instant::now();
        let mut heartbeat = start;
        let mut streaming = false;
        let mut timed_out = false;
        loop {
            if self.check_native_mirror_run(stop).is_err() || !sender.is_current() {
                break;
            }
            let pending = self.plugin_host.mirror_cast.poll_relay(dev_id, lease);
            let in_use = pending || self.plugin_host.cast.lease_active(dev_id, lease);
            if !in_use && start.elapsed() >= MIRROR_DATA_MAX_DURATION {
                break;
            }
            if !in_use && !streaming && start.elapsed() >= MIRROR_DATA_STARTUP_TIMEOUT {
                timed_out = true;
                break;
            }
            let due = heartbeat.elapsed() >= Duration::from_secs(2);
            if due {
                heartbeat = Instant::now();
                channel.send_rpc(&MirrorCastMessage::Heartbeat.encode())?;
            }
            self.plugin_host.flush_cast_broadcast();
            self.plugin_host.flush_route(dev_id, service);
            if let Some(payload) = channel.poll_rpc_observed(
                &sender,
                due,
                Duration::from_millis(2),
                |bytes, submitted| {
                    self.plugin_host
                        .mirror_cast
                        .signal_result(dev_id, lease, bytes, submitted)
                },
            )? {
                crate::services::mirror::protocol::trace::packet(
                    dev_id, lease, "rx", "received", &payload,
                );
                let replies = if self.plugin_host.is_mirror_relay_enabled() {
                    self.plugin_host
                        .mirror_cast
                        .handle_authenticated_channel_payload(dev_id, &payload, &signaling)?
                } else {
                    self.plugin_host
                        .mirror_cast
                        .reject_channel_payload(dev_id, &payload)?
                };
                for reply in replies {
                    submit(&mut channel, &reply)?;
                }
            }
            let state = self.plugin_host.cast.current_state_for(dev_id);
            streaming |= matches!(state, CastSessionState::Streaming);
            if self.plugin_host.cast.is_stop_requested_for(dev_id)
                || (streaming
                    && !self.plugin_host.mirror_cast.poll_relay(dev_id, lease)
                    && !self.plugin_host.cast.lease_active(dev_id, lease))
            {
                break;
            }
        }
        if !stop.is_stopped() {
            self.plugin_host.flush_cast_broadcast();
            self.plugin_host.flush_route(dev_id, service);
            let _ = channel.finish_rpc(&sender);
        }
        if timed_out {
            bail!("投屏数据通道已建立，但未在启动期限内开始媒体播放");
        }
        Ok(())
    }
}

/// P2P 数据循环可能因任一收发错误提前返回，统一撤销该租约的屏幕和鉴权。
struct MirrorDataLease<'a> {
    runtime: &'a Runtime,
    peer: &'a str,
    lease: interconnect_core::sdk::ChannelLeaseKey,
    _heavy: crate::host::memory::HeavyWorkGuard,
}

impl Drop for MirrorDataLease<'_> {
    fn drop(&mut self) {
        self.runtime
            .plugin_host
            .cast
            .stop_lease(self.peer, self.lease);
        self.runtime
            .plugin_host
            .mirror_cast
            .close_signaling_lease(self.peer, self.lease);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_lan_address_disables_direct_fallback_even_with_other_candidates() {
        let mut iface = interconnect_core::driver_api::network::LocalInterfaceInfo {
            name: "fixture".into(),
            address: "192.0.2.6".parse().unwrap(),
            netmask: "255.255.255.248".parse().unwrap(),
            running: true,
            point_to_point: false,
        };
        let addresses = ["192.0.2.10".into(), "192.0.2.1".into()];
        let local = |iface: &_| on_active_lan(&addresses, std::slice::from_ref(iface));
        assert!(local(&iface));
        assert!(!on_active_lan(&addresses[..1], std::slice::from_ref(&iface)));
        assert!(!on_active_lan(&[], std::slice::from_ref(&iface)));
        iface.running = false;
        assert!(!local(&iface));
        iface.running = true;
        iface.point_to_point = true;
        assert!(!local(&iface));
    }
    #[test]
    fn old_operation_cleanup_cannot_stop_restarted_cast() {
        let cast = crate::services::mirror::session::CastSession::new();
        let parent = StopToken::default();
        let first = cast.begin_operation(&["FIXTURE_PHONE", "fixture-alias"], &parent);
        let next = cast.begin_operation(&["FIXTURE_PHONE", "fixture-alias"], &parent);
        assert!(first.is_stopped());
        assert_eq!(
            cast.state_for_operation(&first),
            CastSessionState::Terminated
        );
        assert_eq!(
            cast.state_for_operation(&next),
            CastSessionState::Negotiating
        );
        cast.finish_operation(&first);
        assert!(!next.is_stopped());
        assert!(cast.is_operation_active("fixture-alias"));
        cast.stop_device("FIXTURE_PHONE");
        assert!(next.is_stopped());
    }

    #[test]
    fn next_ble_lan_policy_respects_failed_addrs_and_force_p2p() {
        let failed: SocketAddr = "192.0.2.1:12345".parse().unwrap();
        assert_eq!(
            next_ble_lan_policy(&[failed], false),
            BleMirrorLanPolicy::AllowExcept(vec![failed])
        );
        assert_eq!(
            next_ble_lan_policy(&[failed], true),
            BleMirrorLanPolicy::ForceP2p
        );
    }

    #[test]
    fn off_lan_with_ble_skips_blind_wlan_dial_while_preserving_lan_and_loopback() {
        let lan: SocketAddr = "192.0.2.10:52117".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:52117".parse().unwrap();
        assert!(should_dial_native_wlan_before_ble(true, true, Some(lan)));
        assert!(!should_dial_native_wlan_before_ble(false, true, Some(lan)));
        assert!(!should_dial_native_wlan_before_ble(false, true, None));
        assert!(should_dial_native_wlan_before_ble(false, false, Some(lan)));
        assert!(should_dial_native_wlan_before_ble(false, true, Some(loopback)));
    }
}
