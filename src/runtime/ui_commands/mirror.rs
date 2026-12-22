//! 投屏窗口生命周期、控制消息与声音路由的进程内命令。
use super::{CommandError, CommandResult, Runtime};
use std::sync::Arc;

impl Runtime {
    pub(crate) fn require_mirror_relay(&self) -> CommandResult<()> {
        self.require_cross_device_flow()?;
        if self.mirror_relay_enabled() {
            Ok(())
        } else {
            Err(CommandError::new(
                "mirror_relay_disabled",
                "投屏与应用流转开关已关闭，请先在「设置 → 设备互联」中开启",
            ))
        }
    }

    /// 返回是否受理投屏任务、是否已有正在打开的会话，不代表手机确认或媒体播放。
    pub(crate) fn open_mirror_screen(
        self: &Arc<Self>,
        target_device_id: &str,
        peer_ip: &str,
    ) -> CommandResult<(bool, bool)> {
        self.require_mirror_relay()?;
        let peer_ip = peer_ip.trim().to_owned();
        if !target_device_id.is_empty() && !peer_ip.is_empty() {
            self.plugin_host
                .mirror_cast
                .set_peer_ip(target_device_id, peer_ip.clone());
        }
        let reset_key = if !target_device_id.is_empty() {
            target_device_id
        } else {
            peer_ip.as_str()
        };
        if !reset_key.is_empty()
            && self.plugin_host.cast.is_device_active(reset_key)
        {
            return Ok((true, true));
        }
        if !reset_key.is_empty() {
            let _ = self.plugin_host.mirror_cast.drain_outbound_for(reset_key);
            self.plugin_host.mirror_cast.clear_session_for(reset_key);
        } else {
            let _ = self.plugin_host.mirror_cast.drain_outbound();
        }
        let kcp_routed = self.send_xiaomi_mirror_cast(target_device_id);
        self.changes.notify(super::Domain::Mirror);
        // RTSP 必须由实际信令提供本次端点与鉴权决定，不以固定延迟触发无凭据探测。
        if kcp_routed { Ok((true, false)) } else {
            Err(CommandError::new("mirror_start_failed", "无法受理投屏连接任务"))
        }
    }

    pub(crate) fn inject_mirror_command(
        &self,
        target_device: &str,
        command_type: i32,
        down: bool,
        screen_id: u32,
    ) -> usize {
        let msg = crate::services::mirror::protocol::MirrorCastMessage::Command(
            crate::services::mirror::protocol::ProtoCommand {
                screen_id,
                down,
                command_type,
            },
        );
        self.plugin_host
            .mirror_cast
            .queue_message_for(target_device, &msg);
        let delivered = if target_device.is_empty() {
            self.plugin_host.flush_outbound().0
        } else {
            self.plugin_host.flush_outbound_for(target_device)
        };
        delivered
    }

    /// 空目标表示停止全部会话；返回是否仍有会话与剩余设备列表。
    pub(crate) fn stop_mirror_screen(
        &self,
        target_device: &str,
        peer_ip: &str,
    ) -> (bool, Vec<String>) {
        let target_device = target_device.trim();
        let peer_ip = peer_ip.trim();
        let resolved_target = self
            .plugin_host
            .mirror_cast
            .canonical_peer_for_target(target_device);
        let target_device = resolved_target.as_deref().unwrap_or(target_device);
        self.plugin_host.mirror_cast.retire_displays(target_device);
        if !target_device.is_empty() {
            let _ = self.plugin_host.flush_outbound_for(target_device);
            let owns_operation = self.plugin_host.cast.is_device_active(target_device);
            self.plugin_host.cast.stop_device(target_device);
            if !owns_operation && !peer_ip.is_empty() && peer_ip != target_device {
                self.plugin_host.cast.stop_device(peer_ip);
            }
            self.plugin_host
                .mirror_cast
                .clear_session_for(target_device);
        } else {
            let _ = self.plugin_host.flush_outbound();
            self.plugin_host.cast.stop();
            self.plugin_host.mirror_cast.clear_sessions();
        }
        self.changes.notify(super::Domain::Mirror);
        (
            self.plugin_host.cast.is_active(),
            self.plugin_host.cast.active_devices(),
        )
    }

    pub(crate) fn request_mirror_idr(&self, target_device: &str) -> CommandResult<()> {
        if let Some(sink) = self.plugin_host.cast.miplay_sink() {
            sink.request_idr_for(target_device);
            Ok(())
        } else {
            Err(CommandError::new(
                "cast_unavailable",
                "No MiPlay cast sink is configured",
            ))
        }
    }

    /// 未指定目标状态或显式 toggle 时翻转当前声音路由。
    pub(crate) fn set_mirror_audio_routing(
        &self,
        target_device: &str,
        peer_ip: &str,
        requested: Option<bool>,
        toggle: bool,
    ) -> (bool, usize) {
        let target_device = target_device.trim();
        let peer_ip = peer_ip.trim();
        let current = self
            .plugin_host
            .cast
            .miplay_sink()
            .map(|sink| sink.is_audio_enabled_for(target_device))
            .unwrap_or_else(|| {
                self.plugin_host
                    .mirror_cast
                    .is_audio_to_sink_for(target_device)
            });
        let next = if toggle {
            !current
        } else {
            requested.unwrap_or(!current)
        };
        self.plugin_host
            .mirror_cast
            .set_audio_to_sink_for(target_device, next);
        if let Some(sink) = self.plugin_host.cast.miplay_sink() {
            sink.set_audio_enabled_for(target_device, next);
            if !peer_ip.is_empty() && peer_ip != target_device {
                sink.set_audio_enabled_for(peer_ip, next);
            }
        }
        let delivered = if target_device.is_empty() {
            self.plugin_host.flush_outbound().0
        } else {
            self.plugin_host.flush_outbound_for(target_device)
        };
        self.changes.notify(super::Domain::Mirror);
        (next, delivered)
    }

    pub(crate) fn query_recent_apps(
        &self,
        peer_id: &str,
    ) -> CommandResult<(
        usize,
        Vec<crate::services::mirror::protocol::RecentAppEntry>,
    )> {
        self.require_mirror_relay()?;
        self.plugin_host
            .mirror_cast
            .queue_query_recent_apps_for(peer_id);
        let delivered = if peer_id.is_empty() {
            self.plugin_host.flush_outbound().0
        } else {
            self.plugin_host.flush_outbound_for(peer_id)
        };
        let cached = self.plugin_host.mirror_cast.recent_apps(peer_id);
        Ok((delivered, cached))
    }

    pub(crate) fn open_recent_app(
        &self,
        target_device: &str,
        session_id: u64,
        package_name: &str,
    ) -> CommandResult<usize> {
        self.require_mirror_relay()?;
        self.plugin_host.mirror_cast.queue_open_recent_app_for(
            target_device,
            session_id,
            package_name,
        );
        let delivered = if target_device.is_empty() {
            self.plugin_host.flush_outbound().0
        } else {
            self.plugin_host.flush_outbound_for(target_device)
        };
        Ok(delivered)
    }
}
