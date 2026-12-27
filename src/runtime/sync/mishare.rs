//! 显式绑定到 [`Runtime`] 的出站小米互传（MiShare）文件传输路由（WLAN KCP -> ExpressChannel TCP -> BLE GATT）。

use crate::runtime::Runtime;
use crate::host::logging::{FallbackRoute, Reason, Stage, Timer};
use super::{fallback_persisted_kcp_addr, ble_credentials::BleBusinessCredentials};
use super::devices::peer_did_for_short_id_in_account;
use anyhow::Context;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod hotspot;

/// 仅许可明确属于介质不可用的连接失败。SDK 新增分类默认拒绝回退。
fn permits_medium_fallback(code: interconnect_core::sdk::SdkErrorCode) -> bool {
    use interconnect_core::sdk::SdkErrorCode::*;
    matches!(code, NotFound | NotSupported | ServiceUnavailable | Timeout | Transport)
}

/// 只有 WLAN 业务请求尚未发出时，才允许把同一任务交给另一种介质。
fn native_wlan_fallback_is_safe(phase: Option<crate::services::file_transfer::engine::TransferPhase>) -> bool {
    phase.is_none_or(|phase| phase == crate::services::file_transfer::engine::TransferPhase::Connecting)
}

impl Runtime {
    pub(crate) fn send_mishare_to_device(
        self: &Arc<Self>,
        file_path: &Path,
        meta: &crate::services::file_transfer::protocol::FileTransferMetaRequest,
        target: &str,
    ) -> anyhow::Result<(String, &'static str)> {
        let transfer_id = meta.transfer_id.as_str();
        let account_generation = self.account_session_generation();
        let stop = self.engine.stop_token();
        let mode = self.device_mode();
        if self.file_transfer.is_cancelled(transfer_id) {
            anyhow::bail!("MiShare transfer cancelled by user");
        }
        let devices = self.current_visible_discovered_devices();
        let matched_device = super::select_mishare_target(&devices, target)?.cloned();
        if target.trim().is_empty() && matched_device.is_none() { anyhow::bail!("没有可自动选择的手机或平板"); }

        let target_name = matched_device
            .as_ref()
            .map(|d| d.device_name.clone())
            .unwrap_or_else(|| target.to_string());
        let data_dir = self.identity_data_dir();
        let account = self.current_credential();
        let target_id = matched_device.as_ref().map_or(target, |d| d.device_id.as_str());
        let peer_did = account.as_ref().and_then(|account| {
            peer_did_for_short_id_in_account(&data_dir, target_id, &account.user_id)
        });
        let native = mode == crate::host::device_profile::DeviceMode::MacBook;
        let hotspot_session = self.plugin_host.hotspot.wifi_session(target_id);
        let mut last_err: Option<anyhow::Error> = None;
        let mut fallback_reason = Reason::Unavailable;

        // WLAN 一律由 SDK 认证、建连及数据通道协商。只有认证线路尚不可建立时才选择其他介质；
        // 已发送业务请求后的拒绝或失败不会触发另一条线路的重复确认。
        if matched_device.is_some() || hotspot_session.is_some() {
            anyhow::ensure!(stop.as_ref().is_some_and(|token| !token.is_stopped()), "互传所属 SDK 运行代次未就绪");
            let known_pin = peer_did.as_deref().and_then(interconnect_core::sdk::protocol::peer::ShortDeviceId::from_cert_did);
            let wlan_peer = || {
                let resolved = known_pin.or_else(|| self.resolve_sdk_peer(target_id))?;
                self.engine.snapshot().message_center_peers.iter().any(|entry| {
                    entry.peer.short_id == resolved && entry.medium == interconnect_core::sdk::MediumKind::Wlan
                }).then_some(resolved)
            };
            let mut ready = if let Some((token, _)) = hotspot_session {
                self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                Some(self.wait_for_hotspot_peer(target_id, token, peer_did.as_deref(), || {
                    self.file_transfer.is_cancelled(transfer_id)
                        || self.account_session_generation() != account_generation
                        || !self.cross_device_flow_enabled()
                        || stop.as_ref().is_none_or(|token| token.is_stopped())
                })?)
            } else {
                wlan_peer()
            };
            if ready.is_none() && stop.as_ref().is_some_and(|token| !token.is_stopped()) {
                let requested = match self.engine.connect_discovered_peer_with_pin(target_id, known_pin) {
                    Ok(task) => Ok(task),
                    Err(error) if crate::runtime::sdk_errors::permits_cached_endpoint(error.code()) => {
                        let endpoint = fallback_persisted_kcp_addr(&data_dir, target_id, account.as_ref().map(|account| account.user_id.as_str()));
                        match (known_pin, endpoint) {
                            (Some(pinned), Some(endpoint)) => self.engine.connect_verified_endpoint(pinned, endpoint),
                            _ => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                };
                if let Ok(task) = requested {
                    let deadline = Instant::now() + Duration::from_secs(25);
                    while ready.is_none() {
                        if !(!self.file_transfer.is_cancelled(transfer_id)
                            && self.account_session_generation() == account_generation
                            && self.cross_device_flow_enabled()
                            && stop.as_ref().is_some_and(|token| !token.is_stopped())) {
                            task.cancel();
                            anyhow::bail!("互传认证等待已取消");
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let snapshot = task.wait_ready(remaining.min(Duration::from_millis(100)));
                        if snapshot.state == interconnect_core::sdk::ConnectionState::Ready {
                            ready = Some(snapshot.peer.context("SDK 就绪连接缺少认证对端")?.short_id);
                        } else if snapshot.state.is_terminal() {
                            let failure = snapshot.failure.context("互传连接终止但缺少可分类失败原因")?;
                            tracing::warn!(code = failure.code.as_str(), "互传 WLAN 连接未就绪");
                            fallback_reason = Reason::from_code(failure.code.as_str()).unwrap_or(Reason::Unavailable);
                            if snapshot.state == interconnect_core::sdk::ConnectionState::Cancelled || !permits_medium_fallback(failure.code) {
                                anyhow::bail!("互传连接失败（{}）：{}", failure.code.as_str(), failure.detail);
                            }
                            last_err = Some(anyhow::anyhow!("互传连接失败：{}", failure.detail));
                            break;
                        }
                        if Instant::now() >= deadline && task.cancel() {
                            fallback_reason = Reason::Timeout;
                            // 只有成功撤销未就绪任务才按本地等待超时回退；若终态并发到达，
                            // 下一轮读取真实错误码，不把认证失败或代次撤销误当超时。
                            last_err = Some(anyhow::anyhow!("等待 SDK WLAN 认证线路就绪超时"));
                            break;
                        }
                    }
                } else if let Err(error) = requested {
                    tracing::warn!(code = error.code().as_str(), "互传 WLAN 建连请求失败");
                    fallback_reason = Reason::from_code(error.code().as_str()).unwrap_or(Reason::Unavailable);
                    if !permits_medium_fallback(error.code()) {
                        return Err(error.into());
                    }
                    last_err = Some(error.into());
                }
            }
            anyhow::ensure!(self.account_session_generation() == account_generation
                && self.cross_device_flow_enabled() && !self.file_transfer.is_cancelled(transfer_id)
                && stop.as_ref().is_some_and(|token| !token.is_stopped()), "互传认证等待已取消");
            if let Some(peer) = ready {
                let routes = self.engine.routing_handle().context("互传所属认证路由已撤销")?;
                self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                let timer = Timer::start(Stage::Wlan);
                let result = self.file_transfer.send_file_via_native_wlan(
                    &routes, peer, file_path, meta.clone(), &self.device_name(), mode.mishare().target,
                );
                timer.finish(result.is_err().then_some(Reason::Unavailable));
                match result {
                    Ok(_) => {
                        self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                        return Ok((target_name, "continuity_kcp"));
                    }
                    Err(error) => {
                        let phase = self.file_transfer.get_progress(transfer_id).map(|progress| progress.phase);
                        if hotspot_session.is_some() || !native_wlan_fallback_is_safe(phase) {
                            // 已显式选择热点时不能再次切网；业务已开始时也不能重复请求接收。
                            return Err(error);
                        }
                        tracing::warn!(?phase, "WLAN 互传在业务请求前不可用，准备回退其他介质");
                        fallback_reason = Reason::Unavailable;
                        last_err = Some(error);
                    }
                }
            }
        }

        let direct_mode = self.wifi_direct_mode();
        let express_ip = target.parse::<std::net::IpAddr>().ok().filter(|_| !native);
        // 统一经由策略引擎 `strategy.rs` 计算异网可用路径，杜绝业务层与策略层漂移。
        let outbound_paths = self.p2p_policy.select_outbound_paths_for_service(
            mode.mishare().target,
            false,
            false,
            true,
            !native,
            hotspot_session.is_some(),
        );
        let has_p2p_path = outbound_paths.iter().any(|path| {
            matches!(
                path,
                interconnect_core::sdk::ConnectionPath::ConcurrentStaGoScc
                    | interconnect_core::sdk::ConnectionPath::ConcurrentStaGc
                    | interconnect_core::sdk::ConnectionPath::ConcurrentMultiChannel
                    | interconnect_core::sdk::ConnectionPath::LegacySwitchToPhoneGo
            )
        });
        let has_ble_path =
            outbound_paths.contains(&interconnect_core::sdk::ConnectionPath::BleGatt);
        // `LanOnly`（仅使用局域网）模式下严格零 P2P、零 BLE GATT 文件回退；无同网路由立即快速失败。
        if direct_mode == crate::host::device_profile::WifiDirectMode::LanOnly && express_ip.is_none() {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可用的局域网连接")))
                .context("当前为「仅使用局域网」模式，请将手机和电脑接入同一局域网后重试");
        }
        // Mac 同网互传只使用已认证 WLAN；异网场景由单源策略引擎裁决是否存在可用直连路径。
        if native && !has_p2p_path {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可用的局域网连接")))
                .context("请接入同一局域网，或在设备详情中开启并连接手机个人热点后重试");
        }
        if !has_p2p_path && !has_ble_path && express_ip.is_none() {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可用的直连或蓝牙传输路径")))
                .context("请将手机和电脑接入同一局域网后重试");
        }
        // 2. 电脑兼容模式对明确 IP 地址保留 ExpressChannel TCP 直连通道。
        if self.file_transfer.is_cancelled(transfer_id) || self.account_session_generation() != account_generation
            || self.device_mode() != mode || !self.cross_device_flow_enabled()
            || stop.as_ref().is_some_and(|token| token.is_stopped())
        {
            anyhow::bail!("互传已取消或所属身份已变更");
        }
        if let Some(ip) = express_ip {
            if last_err.is_some() {
                Timer::fallback(FallbackRoute::WlanToExpress, fallback_reason);
            }
            let timer = Timer::start(Stage::Express);
            let ft = Arc::clone(&self.file_transfer);
            let path_buf = file_path.to_path_buf();
            let addr = std::net::SocketAddr::new(
                ip,
                crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
            );
            let tid = transfer_id.to_string();
            let result = crate::host::async_rt::block_on(async move {
                ft.send_file_via_express_channel(addr, &path_buf, &tid, None).await
            });
            timer.finish(result.is_err().then_some(Reason::Unavailable));
            match result {
                Ok(_) => return Ok((target_name, "express_channel")),
                Err(error) => {
                    if !self.file_transfer.get_progress(transfer_id).is_some_and(|progress| progress.phase == crate::services::file_transfer::engine::TransferPhase::Connecting)
                        || !error.is::<crate::services::file_transfer::engine::ExpressConnectUnavailable>() {
                        return Err(error);
                    }
                    fallback_reason = Reason::Unavailable;
                    last_err = Some(error);
                }
            }
        }

        // 3. 回退尝试 BLE GATT 互联通道（`com.miui.mishare.connectivity:miShareBasic`）
        // `LanOnly` 模式下即使显式 IP Express TCP 失败，亦严禁回退 BLE GATT 传文件。
        if direct_mode == crate::host::device_profile::WifiDirectMode::LanOnly {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可用的局域网连接")))
                .context("当前为「仅使用局域网」模式，请将手机和电脑接入同一局域网后重试");
        }
        if let Some(dev) = matched_device.as_ref() {
            let ble_endpoint = self.admitted_ble_route_endpoint(&dev.device_id);
            let adapter = self.ble_central();
            if self.file_transfer.is_cancelled(transfer_id) {
                anyhow::bail!("MiShare transfer cancelled by user");
            }
            if let (Some(endpoint), Some(adapter)) = (ble_endpoint, adapter) {
                anyhow::ensure!(self.account_session_generation() == account_generation, "互传所属账号已变化");
                let p2p_stop = stop.context("互传所属 SDK 运行代次未就绪")?;
                p2p_stop.check()?;
                let BleBusinessCredentials { d2d_keys, peer_key_index, identity, local_cred, local_device_info } =
                    self.prepare_ble_credentials(Some(&dev.device_id), peer_did.as_deref());
                anyhow::ensure!(!native || identity.as_ref().is_some_and(|id| id.device_type == mode.certificate_type()),
                    "MacBook 认证身份不可用，请恢复连接后重试");
                p2p_stop.check()?;
                let cancel_stop = p2p_stop.clone();
                let cancel_runtime = Arc::downgrade(self);
                self.file_transfer.begin_outbound_progress(meta);
                self.file_transfer.set_transfer_context(
                    transfer_id,
                    &target_name,
                    "蓝牙",
                    Some(file_path),
                );
                let ft = Arc::clone(&self.file_transfer);
                let cancel_handle = Arc::clone(&self.file_transfer);
                let cancel_tid = transfer_id.to_string();
                let cancel: Arc<dyn Fn() -> bool + Send + Sync> =
                    Arc::new(move || cancel_handle.is_cancelled(&cancel_tid) || cancel_stop.is_stopped()
                        || cancel_runtime.upgrade().is_none_or(|runtime| runtime.account_session_generation() != account_generation || !runtime.cross_device_flow_enabled()));
                let tid = transfer_id.to_string();
                let dev_name = self.device_name();
                let path_buf = file_path.to_path_buf();
                let local_device_info = local_device_info.clone();
                let route_runtime = Arc::clone(self);
                let route_id = dev.device_id.clone();
                let endpoint_for_cmd = endpoint.clone();
                if last_err.is_some() {
                    let route = if express_ip.is_some() {
                        FallbackRoute::ExpressToBle
                    } else {
                        FallbackRoute::WlanToBle
                    };
                    Timer::fallback(route, fallback_reason);
                }
                let timer = Timer::start(Stage::Ble);
                let res = crate::host::async_rt::block_on(async move {
                    let can_connect = || !route_runtime.file_transfer.is_cancelled(&tid) && !p2p_stop.is_stopped() && route_runtime.account_session_generation() == account_generation
                        && route_runtime.cross_device_flow_enabled() && route_runtime.is_ble_endpoint_admitted(&route_id, &endpoint_for_cmd);
                    crate::services::file_transfer::ble_gatt::MiShareGattSession::send_mishare_file(
                        adapter,
                        ft.clone(),
                        endpoint_for_cmd.clone(),
                        route_runtime.local_ble_short_id(),
                        &path_buf,
                        &tid,
                        &dev_name,
                        d2d_keys,
                        peer_key_index,
                        local_cred,
                        identity,
                        local_device_info,
                        |transferred, done| {
                            ft.update_outbound_progress(&tid, transferred, done);
                        },
                        cancel,
                        &can_connect,
                        &route_runtime.p2p_policy,
                        &p2p_stop,
                    )
                    .await
                });
                timer.finish(res.is_err().then_some(Reason::Unavailable));
                {
                    match res {
                        Ok(channel_desc) => {
                            self.file_transfer.set_transfer_context(
                                transfer_id,
                                &target_name,
                                &channel_desc,
                                Some(file_path),
                            );
                            let tag = if channel_desc == "Wi-Fi 直连" {
                                tracing::info!("互传通过 Wi-Fi Direct 完成");
                                "continuity_p2p_kcp"
                            } else {
                                "continuity_ble_gatt"
                            };
                            return Ok((target_name, tag));
                        }
                        Err(err) => {
                            if interconnect_core::sdk::ble::is_gatt_peer_disconnected(&err) { return Err(err); }
                            tracing::warn!(%endpoint, ?err, "MiShare BLE GATT transfer attempt failed");
                            last_err = Some(err);
                        }
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可连接的隔空互传目标设备")))
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::SdkErrorCode;

    #[test]
    fn only_explicit_medium_availability_failures_allow_fallback() {
        for code in [SdkErrorCode::NotFound, SdkErrorCode::NotSupported, SdkErrorCode::Timeout, SdkErrorCode::ServiceUnavailable, SdkErrorCode::Transport] {
            assert!(permits_medium_fallback(code));
        }
        for code in [SdkErrorCode::AuthenticationFailed, SdkErrorCode::Cancelled, SdkErrorCode::InvalidArgument,
            SdkErrorCode::InvalidState, SdkErrorCode::Disconnected, SdkErrorCode::Backpressure, SdkErrorCode::Internal] {
            assert!(!permits_medium_fallback(code), "不允许回退的错误：{code:?}");
        }
    }

    #[test]
    fn native_wlan_fallback_stops_after_business_phase_begins() {
        use crate::services::file_transfer::engine::TransferPhase;
        assert!(native_wlan_fallback_is_safe(None));
        assert!(native_wlan_fallback_is_safe(Some(TransferPhase::Connecting)));
        for phase in [
            TransferPhase::AwaitingAcceptance,
            TransferPhase::Transferring,
            TransferPhase::AwaitingConfirmation,
            TransferPhase::Completed,
            TransferPhase::Failed,
            TransferPhase::Cancelled,
            TransferPhase::OutcomeUnknown,
        ] {
            assert!(!native_wlan_fallback_is_safe(Some(phase)), "业务阶段不应切换介质：{phase:?}");
        }
    }
}
