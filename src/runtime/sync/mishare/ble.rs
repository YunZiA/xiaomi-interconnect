//! 通过已准入的 GATT 端点协商互传。直连优先和 WLAN 不可用后的蓝牙回退共享同一次会话入口。

use super::{permits_medium_fallback, Business, DeviceMode, OutboundFile, Runtime, StopToken};
use crate::host::logging::{FallbackRoute, Reason, Stage, Timer};
use crate::runtime::sync::ble_credentials::BleBusinessCredentials;
use crate::services::file_transfer::{
    ble_gatt::{DirectTarget, DirectUnavailable, GattTransfer, MiShareGattSession},
    engine::{MishareBusinessPhaseError, TransferPhase},
};
use anyhow::{ensure, Context, Result};
use interconnect_core::sdk::{MediumKind, P2pPolicy, SdkError, SdkErrorCode, ShortDeviceId};

/// 从提交到队列消费期间保持同一目标和 SDK 子代次。切到仅局域网后，即使切回来也不能恢复旧许可。
pub(in crate::runtime) struct DirectSend {
    target: ShortDeviceId,
    cert_did: Option<String>,
    policy: P2pPolicy,
    pub(super) stop: StopToken,
}

impl DirectSend {
    pub(in crate::runtime) fn revoked(&self) -> bool {
        self.stop.is_stopped()
    }
}

impl Drop for DirectSend {
    fn drop(&mut self) {
        self.stop.request_stop();
    }
}

impl Runtime {
    /// 只接受用户点选的发现设备。预检失败时不读取文件正文，也不发起任何网络切换。
    pub(in crate::runtime) fn prepare_mishare_direct(
        &self, target: &str, mode: DeviceMode, revision: u64,
    ) -> Result<DirectSend, &'static str> {
        if mode != self.device_mode() {
            return Err("设备身份已变更，请重新选择直连设备");
        }
        if !self.owns_business(Business::Send) {
            return Err("副身份发送仅支持同账号局域网互传");
        }
        if mode == DeviceMode::OtherPc {
            return Err("其他电脑身份仅支持同账号局域网互传");
        }
        if self.wifi_direct_mode() == crate::host::device_profile::WifiDirectMode::LanOnly {
            return Err("当前仅使用局域网，请在网络与直连设置中选择智能连接");
        }
        let id = ShortDeviceId::from_hex(target).ok_or("请从设备列表选择直连目标")?;
        if self.plugin_host.hotspot.wifi_session(target).is_some() {
            return Err("正在使用手机个人热点，请断开热点后再使用大文件直连");
        }
        if !self.has_ble_central() || self.admitted_ble_route_endpoint(target).is_none() {
            return Err("未发现直连所需的蓝牙信号，请打开两端的蓝牙和 Wi-Fi 并靠近设备");
        }
        let identity = self.resolve_sdk_identity(target);
        if identity.as_ref().is_some_and(|peer| peer.short_id != id) {
            return Err("直连设备身份已变更，请重新选择设备");
        }
        let parent = self.engine.stop_token().ok_or("互传服务尚未就绪")?;
        let policy = self.p2p_policy.for_explicit_direct_send(mode.mishare().target, revision)
            .ok_or("当前无法发起直连，请检查网络设置或等待其他直连任务结束")?;
        let request = DirectSend {
            target: id,
            cert_did: identity.map(|peer| peer.cert_did),
            stop: policy.register_active_p2p_session(&parent),
            policy,
        };
        if request.revoked() || request.policy.allowed_outbound_p2p_roles(mode.mishare().target, false) == (false, false) {
            return Err("当前没有可用的 Wi-Fi 直连方式，请检查无线网卡或使用普通发送");
        }
        Ok(request)
    }
}

pub(super) enum ConcurrentResult {
    /// 未启动协商，仍可沿用正常的 WLAN 失败处理。
    Skipped,
    /// 仅允许使用先前已认证的 WLAN，不再重复尝试本次直连。
    Unavailable(Reason),
    Sent(&'static str),
}

fn wlan_retry_reason(error: anyhow::Error, phase: Option<TransferPhase>, cancelled: bool) -> Result<Reason> {
    if cancelled || phase != Some(TransferPhase::Connecting) || error.is::<MishareBusinessPhaseError>() {
        return Err(error);
    }
    let failure = SdkError::from(error);
    let code = failure.code();
    if permits_medium_fallback(code) {
        return Ok(Reason::from_code(code.as_str()).unwrap_or(Reason::Unavailable));
    }
    // 本地建组可能只返回平台错误文本。仅在明确来自准备阶段时允许回退，认证、撤销等分类优先。
    if code == SdkErrorCode::Internal && failure.cause().is::<DirectUnavailable>() {
        return Ok(Reason::Unavailable);
    }
    Err(failure.into_cause())
}

impl OutboundFile<'_> {
    /// 用户要求本批只走直连。已认证的 WLAN 仅用于核对身份，不发起 WLAN 或蓝牙文件请求。
    pub(super) fn send_direct(&self, request: &DirectSend) -> Result<&'static str> {
        let policy = &request.policy;
        ensure!(self.runtime.owns_business(Business::Send) && !self.cancelled()
            && policy.service_upgrade_allowed(self.mode.mishare().target, false),
            "互传直连许可已撤销");
        ensure!(!policy.has_active_p2p_association() && !policy.is_p2p_handshaking(), "其他直连任务正在使用无线网卡");
        let identity = self.runtime.resolve_sdk_identity(self.target_id);
        let pinned = request.cert_did.as_deref().or(self.peer_did);
        ensure!(ShortDeviceId::from_hex(self.target_id) == Some(request.target)
            && self.peer_did.is_none_or(|did| Some(did) == pinned)
            && identity.as_ref().is_none_or(|peer| peer.short_id == request.target
                && pinned.is_none_or(|did| did == peer.cert_did)), "直连目标身份已变更");
        let did = pinned.or_else(|| identity.as_ref().map(|peer| peer.cert_did.as_str()));
        self.send_via_gatt(policy, did, None)?.context("无法协商直连，请检查蓝牙和设备登录状态")
    }

    pub(super) fn concurrent_before_wlan(&self, peer: ShortDeviceId) -> Result<ConcurrentResult> {
        if !self.runtime.has_ble_central() {
            return Ok(ConcurrentResult::Skipped);
        }
        let Some(policy) = self.runtime.p2p_policy.concurrent_before_lan(self.mode.mishare().target) else {
            return Ok(ConcurrentResult::Skipped);
        };
        let identity = self.runtime.resolve_sdk_identity(self.target_id).context("互传认证线路已失效")?;
        ensure!(identity.short_id == peer && self.peer_did.is_none_or(|did| did == identity.cert_did),
            "互传认证对端已变更");
        match self.send_via_gatt(&policy, Some(&identity.cert_did), None) {
            Ok(Some(tag)) => Ok(ConcurrentResult::Sent(tag)),
            Ok(None) => Ok(ConcurrentResult::Skipped),
            Err(error) => {
                let phase = self.runtime.file_transfer.get_progress(&self.meta.transfer_id).map(|p| p.phase);
                let reason = wlan_retry_reason(error, phase, self.cancelled())?;
                ensure!(self.runtime.plugin_host.hotspot.wifi_session(self.target_id).is_none()
                    && self.runtime.engine.snapshot().message_center_peers.iter().any(|entry| {
                        entry.medium == MediumKind::Wlan && entry.peer.short_id == peer
                            && entry.peer.cert_did == identity.cert_did
                    }), "原互传 WLAN 认证线路已变更，已停止回退");
                Ok(ConcurrentResult::Unavailable(reason))
            }
        }
    }

    /// 返回 `None` 表示没有可用于本次协商的蓝牙端点或本机身份，尚未启动会话。
    pub(super) fn send_via_gatt(
        &self, policy: &P2pPolicy, peer_did: Option<&str>, fallback: Option<(FallbackRoute, Reason)>,
    ) -> Result<Option<&'static str>> {
        let runtime = self.runtime;
        ensure!(runtime.owns_business(Business::Send) && self.mode != DeviceMode::OtherPc,
            "当前发送身份不支持蓝牙协商");
        let Some(endpoint) = runtime.admitted_ble_route_endpoint(self.target_id) else { return Ok(None) };
        let Some(adapter) = runtime.ble_central() else { return Ok(None) };
        let cancel = || self.cancelled() || (policy.requires_p2p_data()
            && runtime.plugin_host.hotspot.wifi_session(self.target_id).is_some());
        ensure!(!cancel(), "互传已取消或所属身份已变更");
        let BleBusinessCredentials { d2d_keys, peer_key_index, identity, local_cred, local_device_info } =
            runtime.prepare_ble_credentials(Some(self.target_id), peer_did);
        if policy.requires_p2p_data() && (identity.is_none() || local_cred.is_none()) {
            return Ok(None);
        }
        ensure!(identity.as_ref().map_or(self.mode != DeviceMode::MacBook, |id| id.device_type == self.mode.certificate_type()),
            "互传认证身份不可用，请恢复连接后重试");
        // 无完整认证记录时重新握手，不能只凭短 ID 缓存的密钥认定手机身份。
        let target = if policy.requires_p2p_data() {
            Some(DirectTarget {
                id: ShortDeviceId::from_hex(self.target_id).context("直连目标标识无效")?,
                cert_did: peer_did,
            })
        } else {
            None
        };
        let (d2d_keys, peer_key_index) = if target.is_some() && peer_did.is_none() {
            (None, None)
        } else {
            (d2d_keys, peer_key_index)
        };
        let transfer_id = &self.meta.transfer_id;
        let ft = &runtime.file_transfer;
        ft.begin_outbound_progress(self.meta);
        ft.set_transfer_context(transfer_id, self.target_name,
            if policy.requires_p2p_data() { "Wi-Fi 直连" } else { "蓝牙" }, Some(self.file_path));
        if let Some((route, reason)) = fallback {
            Timer::fallback(route, reason);
        }
        let can_connect = || !cancel() && runtime.is_ble_endpoint_admitted(self.target_id, &endpoint);
        let timer = Timer::start(Stage::Ble);
        let result = crate::host::async_rt::block_on_borrowed(MiShareGattSession::send_mishare_file(
            adapter, ft.clone(), endpoint.clone(), runtime.local_ble_short_id(), self.file_path, self.meta,
            &runtime.device_name(), target, d2d_keys, peer_key_index, local_cred, identity, local_device_info,
            |transferred, done| ft.update_outbound_progress(transfer_id, transferred, done),
            &cancel, &can_connect, policy, self.stop,
        ));
        timer.finish(result.is_err().then_some(Reason::Unavailable));
        let channel = result?;
        ft.set_transfer_context(transfer_id, self.target_name, channel.label(), Some(self.file_path));
        if channel != GattTransfer::Bluetooth {
            tracing::info!("互传通过 Wi-Fi Direct 完成");
        }
        Ok(Some(channel.tag()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::wifi_p2p::{P2pJoinError, P2pJoinResult};

    #[test]
    fn only_unavailable_direct_links_can_return_to_wlan_before_the_request() {
        let connecting = Some(TransferPhase::Connecting);
        let failed = |result| anyhow::Error::new(P2pJoinError::new(result, "测试入组失败"));
        assert_eq!(wlan_retry_reason(failed(P2pJoinResult::ConnectTimeout), connecting, false).unwrap(), Reason::Timeout);
        assert_eq!(wlan_retry_reason(failed(P2pJoinResult::ScanMiss), connecting, false).unwrap(), Reason::NotFound);
        assert_eq!(wlan_retry_reason(anyhow::anyhow!("虚拟接口不可用").context(DirectUnavailable), connecting, false).unwrap(), Reason::Unavailable);
        for error in [
            failed(P2pJoinResult::AuthFailed).context(DirectUnavailable),
            failed(P2pJoinResult::Aborted),
            anyhow::Error::new(interconnect_core::sdk::ble::GattPeerDisconnected),
            anyhow::anyhow!("无法识别的协议响应"),
            failed(P2pJoinResult::ConnectTimeout).context(MishareBusinessPhaseError),
        ] {
            assert!(wlan_retry_reason(error, connecting, false).is_err());
        }
    }

    #[test]
    fn cancelled_revoked_or_already_submitted_files_never_request_acceptance_again() {
        use TransferPhase::*;
        for phase in [None, Some(Preparing), Some(AwaitingAcceptance), Some(Transferring), Some(AwaitingConfirmation),
            Some(Completed), Some(Failed), Some(Cancelled), Some(OutcomeUnknown)] {
            assert!(wlan_retry_reason(DirectUnavailable.into(), phase, false).is_err());
        }
        assert!(wlan_retry_reason(DirectUnavailable.into(), Some(Connecting), true).is_err());
    }
}
