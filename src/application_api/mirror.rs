//! 设备级命令负责启动和协商，已分配的窗口使用本地会话身份控制和关闭。

use crate::ipc::protocol::{RpcRequest, RpcResponse};
use crate::services::mirror::protocol::ScreenControl;

use super::{
    client::MirrorApi, events::Domain, AppClient, AppError, AppResult, MirrorNavigation,
    MirrorSession, MirrorSnapshot, RecentAppView, SessionId,
};

impl MirrorApi<'_> {
    pub(crate) fn snapshot(&self) -> MirrorSnapshot {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::MirrorSnapshot) {
                Ok(RpcResponse::MirrorSnapshot(snapshot)) => snapshot,
                _ => MirrorSnapshot {
                    mirror_active: false,
                    mirror_device: None,
                    mirror_devices: Vec::new(),
                    mirror_sessions: Vec::new(),
                    mirror_operation_states: Default::default(),
                    mirror_video_frames: 0,
                    mirror_device_frames: Default::default(),
                    mirror_audio_enabled: true,
                    mirror_device_audio: Default::default(),
                    recent_apps: Vec::new(),
                },
            };
        }
        let rt = self
            .0
            .runtime()
            .expect("MirrorApi::snapshot 进程内路径缺少 Runtime");
        let (devices, stats, by_device, apps) = rt.mirror_details();
        let cast = &rt.plugin_host.cast;
        let mut sessions: Vec<_> = cast
            .screen_sessions()
            .into_iter()
            .map(|(id, device_id, screen_id, state, audio_enabled)| MirrorSession {
                id: SessionId(id),
                device_id,
                screen_id,
                state: state.into(),
                audio_enabled,
            })
            .collect();
        sessions.sort_by(|a, b| (&a.device_id, a.screen_id).cmp(&(&b.device_id, b.screen_id)));
        MirrorSnapshot {
            mirror_active: !devices.is_empty(),
            mirror_device: devices.first().cloned(),
            mirror_devices: devices,
            mirror_sessions: sessions,
            mirror_operation_states: cast
                .operation_states()
                .into_iter()
                .map(|(id, state)| (id, state.into()))
                .collect(),
            mirror_video_frames: stats.as_ref().map_or(0, |s| s.video_frames),
            mirror_device_frames: by_device
                .iter()
                .map(|(id, s)| (id.clone(), s.video_frames))
                .collect(),
            mirror_audio_enabled: stats.is_none_or(|s| s.audio_enabled),
            mirror_device_audio: by_device
                .into_iter()
                .map(|(id, s)| (id, s.audio_enabled))
                .collect(),
            recent_apps: apps.iter().map(RecentAppView::from_snapshot_item).collect(),
        }
    }

    /// 受理后等待对端分配显示编号。媒体播放状态以对应会话为准。
    pub(crate) async fn open_screen(&self, device: String, ip: Option<String>) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::MirrorOpenScreen { device, ip })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                rt.open_mirror_screen(&device, ip.as_deref().unwrap_or_default())?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn stop_device(&self, device: String, ip: Option<String>) -> AppResult<()> {
        if device.trim().is_empty() {
            return Err(AppError::InvalidInput);
        }
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::MirrorStopDevice { device, ip })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                rt.stop_mirror_screen(&device, ip.as_deref().unwrap_or_default());
                Ok(())
            })
            .await
    }

    pub(crate) async fn close_session(&self, id: SessionId) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::MirrorCloseSession { id }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                let host = &rt.plugin_host;
                let peer = host
                    .cast
                    .close_session(id.0, &host.mirror_cast)
                    .ok_or(AppError::Cancelled)?;
                host.flush_outbound_for(&peer);
                rt.changes.notify(Domain::Mirror);
                Ok(())
            })
            .await
    }

    async fn control(&self, id: SessionId, command: ScreenControl) -> AppResult<()> {
        self.0
            .run(move |rt| {
                let host = &rt.plugin_host;
                let peer = host.cast.control_session(id.0, &host.mirror_cast, command)
                    .ok_or(AppError::Cancelled)?;
                if !matches!(command, ScreenControl::RequestIdr) {
                    host.flush_outbound_for(&peer);
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn navigate(&self, id: SessionId, command: MirrorNavigation) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::MirrorNavigate { id, command })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.control(id, ScreenControl::Navigate(command.wire_command())).await
    }

    pub(crate) async fn request_idr(&self, id: SessionId) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::MirrorRequestIdr { id }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.control(id, ScreenControl::RequestIdr).await
    }

    /// 主屏切换手机发声端，子屏只改变本窗口的本地播放状态。
    pub(crate) async fn set_audio_routing(
        &self,
        id: SessionId,
        on_pc: bool,
    ) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::MirrorSetAudioRouting { id, on_pc })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.control(id, ScreenControl::Audio(on_pc)).await
    }

    pub(crate) async fn query_recent_apps(&self, device: String) -> AppResult<()> {
        #[cfg(test)]
        if let Some(queries) = &self.0.recent_app_queries {
            queries.lock().unwrap().push(device);
            return Ok(());
        }
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::MirrorQueryRecentApps { device })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                rt.query_recent_apps(&device)?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn open_app(&self, device: String, package: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::MirrorOpenApp { device, package })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                rt.open_recent_app(&device, 1, &package)?;
                Ok(())
            })
            .await
    }
}
