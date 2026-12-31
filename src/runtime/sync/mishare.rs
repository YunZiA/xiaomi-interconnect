//! 小米互传出站选路。单批直连只协商 P2P，自动发送先检查已认证的 WLAN。

use crate::runtime::Runtime;
use crate::host::logging::{FallbackRoute, Reason, Stage, Timer};
use super::fallback_persisted_kcp_addr;
use crate::host::device_profile::{Business, DeviceMode};
use crate::services::file_transfer::protocol::FileTransferMetaRequest;
use interconnect_core::driver_api::StopToken;
use interconnect_core::sdk::InterconnectEngine;
use super::devices::peer_did_for_short_id_in_account;
use anyhow::Context;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod ble;
mod hotspot;

/// 从选定文件到队列消费始终持有同一身份的 SDK 代次。副身份退出后不能借用主身份重试。
pub(in crate::runtime) struct MiShareSender {
    mode: DeviceMode,
    engine: Arc<InterconnectEngine>,
    stop: StopToken,
    primary: bool,
}

impl MiShareSender {
    pub(in crate::runtime) fn wlan_only(&self) -> bool {
        !self.primary || self.mode == DeviceMode::OtherPc
    }

    pub(in crate::runtime) fn revoked(&self, runtime: &Runtime) -> bool {
        self.stop.is_stopped()
            || runtime.business_mode(Business::Send) != Some(self.mode)
            || !runtime.business_engine(Business::Send)
                .is_some_and(|engine| Arc::ptr_eq(&engine, &self.engine))
    }
}

/// 同一文件的所有候选线路绑定到首次选定的账号、身份和 SDK 运行代次。
struct OutboundFile<'a> {
    runtime: &'a Runtime,
    meta: &'a FileTransferMetaRequest,
    file_path: &'a Path,
    target_id: &'a str,
    target_name: &'a str,
    peer_did: Option<&'a str>,
    account_generation: u64,
    mode: DeviceMode,
    stop: &'a StopToken,
}

impl OutboundFile<'_> {
    fn cancelled(&self) -> bool {
        self.stop.is_stopped()
            || self.runtime.file_transfer.is_cancelled(&self.meta.transfer_id)
            || self.runtime.account_session_generation() != self.account_generation
            || self.runtime.business_mode(Business::Send) != Some(self.mode)
            || !self.runtime.cross_device_flow_enabled()
    }
}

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
    pub(in crate::runtime) fn mishare_sender(&self) -> anyhow::Result<MiShareSender> {
        let mode = self.business_mode(Business::Send).context("未分配互传发送身份")?;
        let engine = self.business_engine(Business::Send).context("互传发送身份未上线")?;
        let stop = engine.stop_token().context("互传所属 SDK 运行代次未就绪")?;
        let primary = Arc::ptr_eq(&engine, &self.engine);
        Ok(MiShareSender { mode, engine, stop, primary })
    }

    #[cfg(test)]
    pub(in crate::runtime) fn send_mishare_to_device(
        self: &Arc<Self>,
        file_path: &Path,
        meta: &FileTransferMetaRequest,
        target: &str,
        direct: Option<&ble::DirectSend>,
    ) -> anyhow::Result<(String, &'static str)> {
        self.send_bound_mishare(&self.mishare_sender()?, file_path, meta, target, direct)
    }

    pub(in crate::runtime) fn send_bound_mishare(
        self: &Arc<Self>,
        sender: &MiShareSender,
        file_path: &Path,
        meta: &FileTransferMetaRequest,
        target: &str,
        direct: Option<&ble::DirectSend>,
    ) -> anyhow::Result<(String, &'static str)> {
        let transfer_id = meta.transfer_id.as_str();
        let account_generation = self.account_session_generation();
        anyhow::ensure!(!sender.revoked(self), "互传发送身份已变更");
        let mode = sender.mode;
        let engine = &sender.engine;
        let wlan_only = sender.wlan_only();
        if wlan_only {
            anyhow::ensure!(direct.is_none(), "当前发送身份仅支持同账号局域网互传");
        }
        if self.file_transfer.is_cancelled(transfer_id) {
            anyhow::bail!("MiShare transfer cancelled by user");
        }
        let devices = self.current_visible_discovered_devices();
        let matched_device = super::select_mishare_target(&devices, target)?;
        if target.trim().is_empty() && matched_device.is_none() { anyhow::bail!("没有可自动选择的手机或平板"); }

        let target_name = matched_device
            .map(|d| d.device_name.clone())
            .unwrap_or_else(|| target.to_string());
        let account = self.current_credential();
        let data_dir = if sender.primary {
            self.identity_data_dir()
        } else {
            anyhow::ensure!(account.is_some(), "副身份互传需要登录账号");
            engine.config().data_dir.clone()
        };
        let target_id = matched_device.map_or(target, |d| d.device_id.as_str());
        let peer_did = account.as_ref().and_then(|account| {
            peer_did_for_short_id_in_account(&data_dir, target_id, &account.user_id)
        });
        let native = mode.is_independent();
        let explicit_ip = target.parse::<std::net::IpAddr>().ok();
        let express_ip = explicit_ip.filter(|_| !native && !wlan_only);
        let stop = match direct {
            Some(request) => request.stop.clone(),
            None => sender.stop.clone(),
        };
        let send = OutboundFile {
            runtime: self, meta, file_path, target_id, target_name: &target_name,
            peer_did: peer_did.as_deref(), account_generation, mode, stop: &stop,
        };
        let hotspot_session = if sender.primary {
            self.plugin_host.hotspot.wifi_session(target_id)
        } else {
            None
        };
        if let Some(request) = direct {
            anyhow::ensure!(matched_device.is_some() && hotspot_session.is_none(), "直连设备已离线或已切换到个人热点");
            let tag = send.send_direct(request)?;
            return Ok((target_name, tag));
        }
        let mut last_err: Option<anyhow::Error> = None;
        let mut fallback_reason = Reason::Unavailable;

        // 先建立认证控制连接，尚不发出文件请求。可用的 WLAN 也可留作并发直连失败后的备选。
        if !sender.primary || matched_device.is_some() || hotspot_session.is_some()
            || self.resolve_business_peer(Business::Send, target_id).is_some()
        {
            anyhow::ensure!(!send.cancelled(), "互传已取消或所属身份已变更");
            let known_pin = peer_did.as_deref().and_then(interconnect_core::sdk::protocol::peer::ShortDeviceId::from_cert_did);
            let wlan_peer = || {
                let resolved = known_pin.or_else(|| self.resolve_business_peer(Business::Send, target_id))?;
                engine.snapshot().message_center_peers.iter().any(|entry| {
                    entry.peer.short_id == resolved && entry.medium == interconnect_core::sdk::MediumKind::Wlan
                }).then_some(resolved)
            };
            let mut ready = if let Some((token, _)) = hotspot_session {
                self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                Some(self.wait_for_hotspot_peer(target_id, token, peer_did.as_deref(), || {
                    send.cancelled()
                })?)
            } else {
                wlan_peer()
            };
            if ready.is_none() && !send.cancelled() {
                let requested = match engine.connect_discovered_peer_with_pin(target_id, known_pin) {
                    Ok(task) => Ok(task),
                    Err(error) if crate::runtime::sdk_errors::permits_cached_endpoint(error.code()) => {
                        let endpoint = fallback_persisted_kcp_addr(&data_dir, target_id, account.as_ref().map(|account| account.user_id.as_str()));
                        match (known_pin, endpoint) {
                            (Some(pinned), Some(endpoint)) => engine.connect_verified_endpoint(pinned, endpoint),
                            _ => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                };
                if let Ok(task) = requested {
                    let deadline = Instant::now() + Duration::from_secs(25);
                    while ready.is_none() {
                        if send.cancelled() {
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
            anyhow::ensure!(!send.cancelled(), "互传认证等待已取消");
            if let Some(peer) = ready {
                let mut tried_direct = false;
                if !wlan_only && matched_device.is_some()
                    && explicit_ip.is_none() && hotspot_session.is_none()
                {
                    match send.concurrent_before_wlan(peer)? {
                        ble::ConcurrentResult::Sent(tag) => return Ok((target_name, tag)),
                        ble::ConcurrentResult::Unavailable(reason) => {
                            Timer::fallback(FallbackRoute::P2pToWlan, reason);
                            tried_direct = true;
                        }
                        ble::ConcurrentResult::Skipped => {}
                    }
                }
                anyhow::ensure!(!send.cancelled(), "互传已取消或所属身份已变更");
                let routes = engine.routing_handle().context("互传所属认证路由已撤销")?;
                let local_name = self.business_device_name(Business::Send).context("互传发送身份已下线")?;
                anyhow::ensure!(!sender.revoked(self), "互传发送身份已变更");
                if let Some(expected) = peer_did.as_deref() {
                    anyhow::ensure!(
                        routes.resolve_peer(&peer.to_string()).is_some_and(|identity| identity.cert_did == expected),
                        "互传认证对端已变更"
                    );
                }
                self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                let timer = Timer::start(Stage::Wlan);
                let result = self.file_transfer.send_file_via_native_wlan(
                    &routes, peer, file_path, meta.clone(), &local_name, mode.mishare_wlan_send_target(),
                );
                timer.finish(result.is_err().then_some(Reason::Unavailable));
                match result {
                    Ok(_) => {
                        self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                        return Ok((target_name, "continuity_kcp"));
                    }
                    Err(error) => {
                        let phase = self.file_transfer.get_progress(transfer_id).map(|progress| progress.phase);
                        if wlan_only || tried_direct || hotspot_session.is_some()
                            || send.cancelled() || !native_wlan_fallback_is_safe(phase)
                            || error.downcast_ref::<interconnect_core::sdk::SdkError>().is_some_and(|failure| !permits_medium_fallback(failure.code()))
                        {
                            // 同一次任务不再回到已尝试过的直连，也不在用户选择热点或提交文件后改路。
                            return Err(error);
                        }
                        tracing::warn!(?phase, "WLAN 互传在业务请求前不可用，准备回退其他介质");
                        fallback_reason = Reason::Unavailable;
                        last_err = Some(error);
                    }
                }
            }
        }

        // 副身份和其他电脑主身份不能从认证路由回退到蓝牙或指定 IP 的旧协议。
        if wlan_only {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("缺少同账号 WLAN 认证通道")))
                .context("当前发送身份仅支持同账号互传，请将手机和电脑接入同一局域网后重试");
        }
        let direct_mode = self.wifi_direct_mode();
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
        // MacBook 身份不允许通过蓝牙传输文件正文。
        if native && !has_p2p_path {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可用的局域网连接")))
                .context("请接入同一局域网，或在设备详情中开启并连接手机个人热点后重试");
        }
        if !has_p2p_path && !has_ble_path && express_ip.is_none() {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可用的直连或蓝牙传输路径")))
                .context("请将手机和电脑接入同一局域网后重试");
        }
        // 2. 电脑兼容模式对明确 IP 地址保留 ExpressChannel TCP 直连通道。
        if send.cancelled() {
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
        if matched_device.is_some() {
            let fallback = last_err.as_ref().map(|_| {
                let route = if express_ip.is_some() { FallbackRoute::ExpressToBle } else { FallbackRoute::WlanToBle };
                (route, fallback_reason)
            });
            if let Some(tag) = send.send_via_gatt(&self.p2p_policy, send.peer_did, fallback)? {
                return Ok((target_name, tag));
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
            TransferPhase::Preparing,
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
