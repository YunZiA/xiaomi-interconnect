//! 显式绑定到 [`Runtime`] 的出站小米互传（MiShare）文件传输路由（WLAN KCP -> ExpressChannel TCP -> BLE GATT）。

use crate::runtime::Runtime;
use super::{fallback_persisted_kcp_addr, ble_credentials::BleBusinessCredentials};
use super::devices::peer_did_for_short_id_in_account;
use anyhow::Context;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 仅许可明确属于介质不可用的连接失败。SDK 新增分类默认拒绝回退。
fn permits_medium_fallback(code: interconnect_core::sdk::SdkErrorCode) -> bool {
    use interconnect_core::sdk::SdkErrorCode::*;
    matches!(code, NotFound | NotSupported | ServiceUnavailable | Timeout | Transport)
}

impl Runtime {
    pub(crate) fn send_mishare_to_device(
        self: &Arc<Self>,
        file_path: &Path,
        transfer_id: &str,
        target: &str,
    ) -> anyhow::Result<(String, &'static str)> {
        let account_generation = self.account_session_generation();
        let stop = self.engine.stop_token();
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
        let data_dir = self.config.data_dir.clone();
        let account = self.current_credential();
        let peer_did = matched_device
            .as_ref()
            .and_then(|d| account.as_ref().and_then(|account| {
                peer_did_for_short_id_in_account(&data_dir, &d.device_id, &account.user_id)
            }));
        let BleBusinessCredentials { d2d_keys, peer_key_index, identity, local_cred, local_device_info } =
            self.prepare_ble_credentials(matched_device.as_ref().map(|device| device.device_id.as_str()), peer_did.as_deref());

        let mut last_err: Option<anyhow::Error> = None;

        // WLAN 一律由 SDK 认证、建连及数据通道协商。只有认证线路尚不可建立时才选择其他介质；
        // 已发送业务请求后的拒绝或失败不会触发另一条线路的重复确认。
        if let Some(dev) = matched_device.as_ref() {
            anyhow::ensure!(stop.as_ref().is_some_and(|token| !token.is_stopped()), "互传所属 SDK 运行代次未就绪");
            let known_pin = peer_did.as_deref().and_then(interconnect_core::sdk::protocol::peer::ShortDeviceId::from_cert_did);
            let wlan_peer = || {
                let resolved = known_pin.or_else(|| self.resolve_sdk_peer(&dev.device_id))?;
                self.engine.snapshot().message_center_peers.iter().any(|entry| {
                    entry.peer.short_id == resolved && entry.medium == interconnect_core::sdk::MediumKind::Wlan
                }).then_some(resolved)
            };
            let mut ready = wlan_peer();
            if ready.is_none() && stop.as_ref().is_some_and(|token| !token.is_stopped()) {
                let requested = match self.engine.connect_discovered_peer_with_pin(&dev.device_id, known_pin) {
                    Ok(task) => Ok(task),
                    Err(error) if crate::runtime::sdk_errors::permits_cached_endpoint(error.code()) => {
                        let endpoint = fallback_persisted_kcp_addr(&data_dir, &dev.device_id, account.as_ref().map(|account| account.user_id.as_str()));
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
                            if snapshot.state == interconnect_core::sdk::ConnectionState::Cancelled || !permits_medium_fallback(failure.code) {
                                anyhow::bail!("互传连接失败（{}）：{}", failure.code.as_str(), failure.detail);
                            }
                            last_err = Some(anyhow::anyhow!("互传连接失败：{}", failure.detail));
                            break;
                        }
                        if Instant::now() >= deadline && task.cancel() {
                            // 只有成功撤销未就绪任务才按本地等待超时回退；若终态并发到达，
                            // 下一轮读取真实错误码，不把认证失败或代次撤销误当超时。
                            last_err = Some(anyhow::anyhow!("等待 SDK WLAN 认证线路就绪超时"));
                            break;
                        }
                    }
                } else if let Err(error) = requested {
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
                    self.file_transfer.send_file_via_native_wlan(&routes, peer, file_path, transfer_id, &self.device_name())?;
                    self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                    return Ok((target_name, "continuity_kcp"));
            }
        }

        // 2. 若已知明确 IP 地址，尝试 ExpressChannel TCP 直连通道
        let target_ip: Option<std::net::IpAddr> = target.parse().ok();
        if self.file_transfer.is_cancelled(transfer_id) || self.account_session_generation() != account_generation || !self.cross_device_flow_enabled() {
            anyhow::bail!("MiShare transfer cancelled by user");
        }
        if let Some(ip) = target_ip {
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
            match result {
                Ok(_) => return Ok((target_name, "express_channel")),
                Err(error) => {
                    if !self.file_transfer.get_progress(transfer_id).is_some_and(|progress| progress.phase == crate::services::file_transfer::engine::TransferPhase::Connecting)
                        || !error.is::<crate::services::file_transfer::engine::ExpressConnectUnavailable>() {
                        return Err(error);
                    }
                    last_err = Some(error);
                }
            }
        }

        // 3. 回退尝试 BLE GATT 互联通道（`com.miui.mishare.connectivity:miShareBasic`）
        if let Some(dev) = matched_device.as_ref() {
            let ble_addr = self.admitted_ble_route_address(&dev.device_id);
            let adapter = self.ble_central();
            if self.file_transfer.is_cancelled(transfer_id) {
                anyhow::bail!("MiShare transfer cancelled by user");
            }
            if let (Some(addr), Some(adapter)) = (ble_addr, adapter) {
                anyhow::ensure!(self.account_session_generation() == account_generation, "互传所属账号已变化");
                let p2p_stop = stop.context("互传所属 SDK 运行代次未就绪")?;
                p2p_stop.check()?;
                let cancel_stop = p2p_stop.clone();
                let cancel_runtime = Arc::downgrade(self);
                let meta =
                    crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta(
                        file_path,
                        transfer_id,
                    )?;
                self.file_transfer.begin_outbound_progress(&meta);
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
                let res = crate::host::async_rt::block_on(async move {
                    let can_connect = || !route_runtime.file_transfer.is_cancelled(&tid) && !p2p_stop.is_stopped() && route_runtime.account_session_generation() == account_generation
                        && route_runtime.cross_device_flow_enabled() && route_runtime.admitted_ble_route_address(&route_id) == Some(addr);
                    crate::services::file_transfer::ble_gatt::MiShareGattSession::send_mishare_file(
                        adapter,
                        ft.clone(),
                        addr,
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
                                "continuity_p2p_kcp"
                            } else {
                                "continuity_ble_gatt"
                            };
                            return Ok((target_name, tag));
                        }
                        Err(err) => {
                            if interconnect_core::sdk::ble::is_gatt_peer_disconnected(&err) { return Err(err); }
                            tracing::warn!(%addr, ?err, "MiShare BLE GATT transfer attempt failed");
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
}
