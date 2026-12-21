//! 局域网投屏必须通过 SDK 的认证根线路和已注册的 cast RPC；此处不建立物理 KCP 连接。

use super::{
    MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_TRUST_LEVEL, Runtime, SubrouteOpeningGuard,
};
use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
use crate::services::mirror::protocol::{MirrorCastMessage, ProtoScreenAction};
use interconnect_core::{
    driver_api::StopToken,
    sdk::{
        EngineEvent, MediumKind,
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
        opening: &SubrouteOpeningGuard,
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
        if ble_refreshed {
            // BLE 协商所得新端点只能使用已经有可信证书归属的实际对端拨号。
            let id = pin
                .or_else(|| self.resolve_sdk_peer(&device.device_id))
                .ok_or_else(|| anyhow::anyhow!("BLE 刷新的 LAN 端点缺少已认证对端身份"))?;
            self.engine.connect_verified_endpoint(
                id,
                endpoint.ok_or_else(|| anyhow::anyhow!("缺少 BLE 刷新的 LAN 端点"))?,
            )?;
        } else {
            self.engine
                .connect_discovered_peer_with_pin(&device.device_id, pin)
                .or_else(|err| {
                    let id = pin.ok_or(err)?;
                    self.engine.connect_verified_endpoint(
                        id,
                        endpoint.ok_or_else(|| anyhow::anyhow!("缺少可信 WLAN 端点"))?,
                    )
                })?;
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            self.check_native_mirror_run(stop)?;
            opening.refresh();
            if let Some(peer) = ready() {
                return Ok(peer);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        anyhow::bail!("等待 SDK WLAN 投屏认证根线路就绪超时")
    }

    /// 成功仅表示实际注册 RPC 已进入服务工作者，不把开通请求入队当成投屏连接完成。
    /// 一旦发送业务开通请求，失败不得再通过另一介质重复发送。
    pub(super) fn open_native_mirror_cast(
        &self,
        peer: &PeerIdentity,
        stop: &StopToken,
        opening: &SubrouteOpeningGuard,
    ) -> anyhow::Result<()> {
        self.check_native_mirror_run(stop)?;
        let routes = self
            .engine
            .routing_handle()
            .ok_or_else(|| anyhow::anyhow!("SDK 投屏代次已停止"))?;
        stop.check()?;
        let events = self.engine.subscribe(128);
        let service = MIRROR_CAST_FULL_SERVICE_NAME;
        let payload = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
            crate::host::clock::unix_ms().max(1),
            0,
            0,
            0,
        ))
        .encode();
        let sender = routes.open_rpc_channel(
            peer.short_id,
            service,
            Some(payload),
            Some(MIRROR_CAST_TRUST_LEVEL),
        )?;
        let deadline = Instant::now() + Duration::from_secs(40);
        let result = (|| -> anyhow::Result<()> {
            while Instant::now() < deadline {
                self.check_native_mirror_run(stop)?;
                opening.refresh();
                anyhow::ensure!(sender.is_open(), "SDK 投屏信令协商已关闭");
                if let Ok(EngineEvent::ChannelOpened {
                    peer: opened,
                    service_name,
                    lease_id,
                    ..
                }) = events.recv_timeout(Duration::from_millis(100))
                {
                    if opened.cert_did == peer.cert_did
                        && opened.short_id == peer.short_id
                        && routes.service_key(&service_name) == routes.service_key(service)
                        && sender.is_open()
                        && sender.lease_id() == lease_id
                    {
                        return Ok(());
                    }
                }
            }
            anyhow::bail!("等待 SDK 投屏 RPC 开通超时")
        })();
        if result.is_err() {
            sender.close();
        }
        result
    }
}
