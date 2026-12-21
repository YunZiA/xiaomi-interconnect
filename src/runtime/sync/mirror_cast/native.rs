//! 局域网投屏必须通过 SDK 的认证根线路和已注册的 cast RPC；此处不建立物理 KCP 连接。

use super::{
    MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_TRUST_LEVEL, MIRROR_DATA_STARTUP_TIMEOUT, Runtime,
};
use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
use crate::services::mirror::protocol::{MirrorCastMessage, ProtoScreenAction, ProtoTrust};
use crate::services::mirror::session::CastSessionState;
use interconnect_core::{
    driver_api::StopToken,
    sdk::{
        ConnectionTaskState, DeliveryState, MediumKind,
        protocol::peer::{PeerIdentity, ShortDeviceId},
    },
};
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

impl Runtime {
    pub(super) fn check_native_mirror_run(&self, stop: &StopToken) -> anyhow::Result<()> {
        stop.check()?;
        anyhow::ensure!(
            !self.is_closed() && self.effective_mirror_relay_enabled(),
            "投屏已停止"
        );
        Ok(())
    }

    /// 优先查找当前已认证根线路；仅通过原生 SDK 拨号并等待真实 WLAN MessageCenter 就绪。
    pub(super) fn wait_native_mirror_peer(
        &self,
        device: &DiscoveredXiaomiDevice,
        pin: Option<ShortDeviceId>,
        endpoint: Option<SocketAddr>,
        ble_refreshed: bool,
        stop: &StopToken,
    ) -> anyhow::Result<PeerIdentity> {
        let ready = || {
            let selected = pin.or_else(|| self.resolve_sdk_peer(&device.device_id));
            self.engine
                .snapshot()
                .message_center_peers
                .into_iter()
                .find(|entry| {
                    entry.medium == MediumKind::Wlan && selected == Some(entry.peer.short_id)
                })
                .map(|entry| entry.peer)
        };
        self.check_native_mirror_run(stop)?;
        if let Some(peer) = ready() {
            return Ok(peer);
        }
        let task = if ble_refreshed {
            // BLE 协商所得新端点只能使用已经有可信证书归属的实际对端拨号。
            let id = pin
                .or_else(|| self.resolve_sdk_peer(&device.device_id))
                .ok_or_else(|| anyhow::anyhow!("BLE 刷新的 LAN 端点缺少已认证对端身份"))?;
            self.engine.connect_verified_endpoint(
                id,
                endpoint.ok_or_else(|| anyhow::anyhow!("缺少 BLE 刷新的 LAN 端点"))?,
            )?
        } else {
            match self.engine.connect_discovered_peer_with_pin(&device.device_id, pin) {
                Ok(task) => task,
                Err(error) => {
                    if !crate::runtime::sdk_errors::permits_cached_endpoint(error.code()) {
                        return Err(error.into());
                    }
                    let id = pin.ok_or(error)?;
                    self.engine.connect_verified_endpoint(id, endpoint.ok_or_else(|| anyhow::anyhow!("缺少可信 WLAN 端点"))?)?
                }
            }
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let result = (|| -> anyhow::Result<PeerIdentity> {
            while Instant::now() < deadline {
                self.check_native_mirror_run(stop)?;
                let snapshot = task.wait_ready(Duration::from_millis(100));
                if snapshot.state == ConnectionTaskState::Ready {
                    return snapshot.peer.ok_or_else(|| anyhow::anyhow!("SDK 连接未提供认证身份"));
                }
                if snapshot.state.is_terminal() {
                    anyhow::bail!("SDK WLAN 投屏连接结束: {:?}", snapshot.failure);
                }
            }
            anyhow::bail!("等待 SDK WLAN 投屏认证根线路就绪超时")
        })();
        if result.is_err() { task.cancel(); }
        result
    }

    /// 跟踪本次开通请求直至媒体启动或操作撤销。提交传输层成功不代表手机接受请求。
    /// 一旦发送业务开通请求，失败不得再通过另一介质重复发送。
    pub(super) fn open_native_mirror_cast(
        &self,
        peer: &PeerIdentity,
        stop: &std::sync::Arc<StopToken>,
    ) -> anyhow::Result<()> {
        self.check_native_mirror_run(stop)?;
        self.plugin_host.cast.bind_operation_alias(stop, &peer.short_id.to_string());
        if let Some(endpoint) = peer.endpoint { self.plugin_host.cast.bind_operation_alias(stop, &endpoint.ip().to_string()); }
        let routes = self
            .engine
            .routing_handle()
            .ok_or_else(|| anyhow::anyhow!("SDK 投屏代次已停止"))?;
        stop.check()?;
        let service = MIRROR_CAST_FULL_SERVICE_NAME;
        let payload = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
            crate::host::clock::unix_ms().max(1),
            0,
            0,
            0,
        ))
        .encode();
        // 业务请求与当前认证数据通道解耦：已有租约直接入队，未建立才协商，不拆掉手机主动建立的可用通道。
        let (sender, receipt) = routes.send_or_open_with_receipt(
            peer.short_id,
            service,
            payload,
            Some(MIRROR_CAST_TRUST_LEVEL),
        )?;
        // 待机工作者不主动查询信任状态。用户开主屏时按开屏、信任查询的顺序入同一邮箱。
        if self.plugin_host.cast.standby.owns(peer.short_id, sender.lease_id().key()) {
            let _ = sender.send_lease_bound(
                MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status()).encode(),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(40);
        let result = (|| -> anyhow::Result<()> {
            while Instant::now() < deadline {
                self.check_native_mirror_run(stop)?;
                let delivery = receipt.wait_terminal(Duration::from_millis(100));
                match delivery.state {
                    DeliveryState::Submitted => return Ok(()),
                    DeliveryState::NotSent => {
                        let channel = sender.snapshot();
                        anyhow::bail!("SDK 投屏信令未发送: {:?}，通道状态 {:?}，状态码 {:?}，原因 {:?}",
                            delivery.failure, channel.state, channel.wire_status, channel.detail);
                    }
                    DeliveryState::OutcomeUnknown => anyhow::bail!("SDK 投屏信令交付结果未知: {:?}", delivery.failure),
                    DeliveryState::Queued | DeliveryState::Claimed => {}
                }
            }
            anyhow::bail!("等待 SDK 投屏信令交付超时")
        })();
        // 只撤销本次仍在队列中的指令，不关闭可能被其他操作复用的通道。
        if result.is_err() { receipt.cancel_queued(); }
        result?;
        tracing::info!("电脑主动投屏信令已提交 WLAN，等待本次媒体就绪");

        // 与 P2P 使用同一启动期限。以媒体工作者上报的状态为准；期限仅用于结束无响应操作。
        let deadline = Instant::now() + MIRROR_DATA_STARTUP_TIMEOUT;
        loop {
            if stop.is_stopped() { return Ok(()); }
            self.check_native_mirror_run(stop)?;
            match self.plugin_host.cast.state_for_operation(stop) {
                CastSessionState::Streaming | CastSessionState::Paused | CastSessionState::Terminated => return Ok(()),
                CastSessionState::Idle | CastSessionState::Negotiating => {}
            }
            anyhow::ensure!(Instant::now() < deadline, "投屏信令已提交，但未在启动期限内收到手机画面");
            std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
        }
    }
}
