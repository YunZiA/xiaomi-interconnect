//! 投屏窗口生命周期、控制消息与声音路由的进程内命令。
use super::{CommandError, CommandResult, Runtime};
use crate::host::device_profile::Business;
use interconnect_core::sdk::InterconnectEngine;
use std::sync::Arc;

impl Runtime {
    fn mirror_business_engine(&self) -> CommandResult<Arc<InterconnectEngine>> {
        self.business_engine(Business::Mirror)
            .ok_or_else(|| CommandError::new("device_offline", "投屏身份尚未就绪"))
    }

    fn supports_mirror_phone_unlock(&self) -> bool {
        self.business_mode(Business::Mirror)
            .is_some_and(crate::host::device_profile::DeviceMode::supports_phone_unlock)
    }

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
        let engine = self.mirror_business_engine()?;
        let check_target = if !target_device_id.trim().is_empty() {
            target_device_id
        } else {
            peer_ip
        };
        self.require_target_capability(
            check_target,
            |caps| caps.screen_mirror,
            "该设备不支持镜像投屏",
        )?;
        let peer_ip = peer_ip.trim().to_owned();
        if Arc::ptr_eq(&engine, &self.engine) && !target_device_id.is_empty() && !peer_ip.is_empty() {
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
            self.plugin_host
                .mirror_cast
                .clear_stale_session_for(reset_key);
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
        if self.business_engine(Business::Mirror).is_none() {
            return 0;
        }
        let peer = self.resolve_business_peer(Business::Mirror, target_device).map(|id| id.to_string());
        let target_device = peer.as_deref().unwrap_or(target_device);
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
        self.mirror_business_engine()?;
        let peer = self.resolve_business_peer(Business::Mirror, target_device).map(|id| id.to_string());
        let target_device = peer.as_deref().unwrap_or(target_device);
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
        let Some(engine) = self.business_engine(Business::Mirror) else {
            return (false, 0);
        };
        let peer = self.resolve_business_identity(Business::Mirror, target_device.trim());
        let alias = peer.as_ref().map(|peer| peer.short_id.to_string());
        let target_device = alias.as_deref().unwrap_or(target_device.trim());
        let endpoint = peer.and_then(|peer| peer.endpoint).map(|addr| addr.ip().to_string());
        let peer_ip = if Arc::ptr_eq(&engine, &self.engine) {
            peer_ip
        } else {
            endpoint.as_deref().unwrap_or_default()
        };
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

    /// 通过独立 WLAN 逻辑通道 `com.xiaomi.mirror:RecentApps` 拉取手机最近任务列表。
    pub(crate) fn query_recent_apps(
        self: &Arc<Self>,
        peer_id: &str,
    ) -> CommandResult<(
        usize,
        Vec<crate::services::mirror::protocol::RecentAppEntry>,
    )> {
        use crate::services::mirror::protocol::{
            MirrorCastMessage, ProtoRecentApps, MIRROR_RECENT_APPS_TRUST_LEVEL,
        };
        use interconnect_core::sdk::{DeliveryState, MediumKind};
        use std::time::{Duration, Instant};

        self.require_mirror_relay()?;
        self.require_target_capability(
            peer_id,
            |caps| caps.screen_mirror,
            "该设备不支持应用流转与投屏",
        )?;

        let engine = self.mirror_business_engine()?;
        let snapshot = engine.snapshot();
        let peer = if peer_id.trim().is_empty() {
            let wlan_peers: Vec<_> = snapshot
                .message_center_peers
                .iter()
                .filter(|entry| entry.medium == MediumKind::Wlan)
                .map(|entry| entry.peer.short_id)
                .collect();
            if wlan_peers.len() == 1 {
                wlan_peers[0]
            } else {
                return Err(CommandError::new(
                    "device_offline",
                    "设备未建立局域网连接，无法同步最近应用",
                ));
            }
        } else {
            self.resolve_business_peer(Business::Mirror, peer_id).ok_or_else(|| {
                CommandError::new("device_offline", "设备未建立局域网连接，无法同步最近应用")
            })?
        };
        let has_wlan = snapshot
            .message_center_peers
            .iter()
            .any(|entry| entry.peer.short_id == peer && entry.medium == MediumKind::Wlan);
        let Some(routes) = engine.routing_handle() else {
            return Err(CommandError::new(
                "device_offline",
                "设备未建立局域网连接，无法同步最近应用",
            ));
        };
        if !has_wlan {
            return Err(CommandError::new(
                "device_offline",
                "设备未建立局域网连接，无法同步最近应用",
            ));
        }

        let peer_key = peer.to_string();
        if !peer_id.trim().is_empty() {
            self.plugin_host
                .mirror_cast
                .bind_recent_apps_alias(&peer_key, peer_id);
        }
        let observed = self.plugin_host.mirror_cast.recent_apps_revision();
        let service_name = if Arc::ptr_eq(&engine, &self.engine) {
            self.plugin_host.mirror_cast.resolve_recent_apps_service(&peer_key, peer_id)
        } else {
            // 主端的最近应用服务名可能来自另一份发现别名，只读本次认证线路的能力声明。
            use crate::services::mirror::protocol::{
                MIRROR_RECENT_APPS_FULL_SERVICE_NAME, MIRROR_RECENT_APPS_SERVICE_ID,
            };
            snapshot.peer_metadata.iter()
                .find(|entry| entry.medium == MediumKind::Wlan && entry.peer.short_id == peer)
                .into_iter()
                .flat_map(|entry| &entry.metadata.business_services)
                .find(|svc| svc.service_name.rsplit(':').next() == Some(MIRROR_RECENT_APPS_SERVICE_ID))
                .and_then(|svc| {
                    if svc.service_name.contains(':') {
                        Some(svc.service_name.clone())
                    } else if !svc.package_name.trim().is_empty() {
                        Some(format!("{}:{}", svc.package_name.trim(), svc.service_name))
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| MIRROR_RECENT_APPS_FULL_SERVICE_NAME.to_owned())
        };
        let payload = MirrorCastMessage::RecentApps(ProtoRecentApps::request()).encode();
        let stop = engine.stop_token();
        let is_cancelled = || self.is_closed() || stop.as_ref().is_some_and(|s| s.is_stopped());

        let deadline = Instant::now() + Duration::from_secs(12);
        let trust_candidates = [MIRROR_RECENT_APPS_TRUST_LEVEL, 0x30, 0x28];

        for (idx, &trust) in trust_candidates.iter().enumerate() {
            if is_cancelled() {
                return Err(CommandError::new("runtime_closed", "互联服务已停止"));
            }
            let (sender, receipt) = routes
                .send_or_open_with_receipt(peer, &service_name, payload.clone(), Some(trust))
                .map_err(|err| {
                    tracing::warn!(%service_name, trust, %err, "最近应用查询请求入队失败");
                    CommandError::new(
                        "recent_apps_route_failed",
                        format!("发送最近应用查询失败：{err}"),
                    )
                })?;

            let delivery = loop {
                if is_cancelled() {
                    receipt.cancel_queued();
                    return Err(CommandError::new("runtime_closed", "互联服务已停止"));
                }
                let snap = receipt.wait_terminal(Duration::from_millis(50));
                if snap.state.is_terminal() {
                    break snap;
                }
                if Instant::now() >= deadline {
                    receipt.cancel_queued();
                    return Err(CommandError::new("timeout", "发送最近应用查询超时"));
                }
            };

            match delivery.state {
                DeliveryState::Submitted => {
                    let wait_budget = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_secs(6));
                    let updated = self.plugin_host.mirror_cast.wait_recent_apps_updated(
                        observed,
                        wait_budget,
                        is_cancelled,
                    );
                    if updated {
                        self.changes.notify(super::Domain::Mirror);
                        let list = self.plugin_host.mirror_cast.recent_apps(peer_id);
                        return Ok((1, list));
                    }
                    tracing::warn!(%service_name, trust, "已发送最近应用查询但等待手机响应超时");
                    return Err(CommandError::new(
                        "timeout",
                        "等待手机返回最近应用列表超时",
                    ));
                }
                DeliveryState::NotSent => {
                    let ch_snap = sender.snapshot();
                    let detail = ch_snap
                        .detail
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("对端拒绝逻辑通道");
                    if ch_snap.wire_status == Some(52019) && idx + 1 < trust_candidates.len() {
                        tracing::info!(
                            %service_name,
                            trust,
                            next_trust = trust_candidates[idx + 1],
                            "最近应用通道信任等级不匹配 (52019)，尝试切换信任等级重试"
                        );
                        continue;
                    }
                    tracing::warn!(
                        %service_name,
                        trust,
                        wire_status = ?ch_snap.wire_status,
                        detail,
                        "最近应用 WLAN 通道建连失败"
                    );
                    return Err(CommandError::new(
                        "recent_apps_route_failed",
                        format!(
                            "获取最近应用失败：通道被拒绝 (status={:?}, {detail})",
                            ch_snap.wire_status
                        ),
                    ));
                }
                DeliveryState::OutcomeUnknown => {
                    return Err(CommandError::new("timeout", "发送最近应用查询超时"));
                }
                DeliveryState::Queued | DeliveryState::Claimed => {
                    receipt.cancel_queued();
                    return Err(CommandError::new("timeout", "发送最近应用查询超时"));
                }
            }
        }

        Err(CommandError::new(
            "recent_apps_route_failed",
            "获取最近应用失败：未找到兼容的通道信任等级",
        ))
    }

    /// 通过投屏信令显式请求手机执行跨端解锁。普通投屏不会调用此命令，
    /// 认证结果由 `MirrorCastChannelService` 接收 `AuthEvent` 后回传给等待方。
    pub(crate) fn unlock_phone(self: &Arc<Self>, target_device: &str) -> CommandResult<()> {
        use crate::services::mirror::protocol::{
            MirrorCastMessage, ProtoTrust, UnlockWaitOutcome, MIRROR_CAST_FULL_SERVICE_NAME,
            MIRROR_CAST_TRUST_LEVEL, UNLOCK_CODE_NOT_READY, UNLOCK_CODE_ROUTE_FAILED,
            UNLOCK_CODE_UNSUPPORTED,
        };
        use interconnect_core::sdk::{DeliveryState, MediumKind};
        use std::time::{Duration, Instant};

        self.require_mirror_relay()?;
        if !self.supports_mirror_phone_unlock() {
            return Err(CommandError::new(
                "unlock_unsupported",
                "当前身份不支持跨端解锁手机",
            ));
        }
        let visible = self.current_visible_discovered_devices();
        let target = target_device.trim();
        let selected = if target.is_empty() || target == "default" {
            visible
                .iter()
                .find(|device| device.device_kind().is_xiaomi_mobile())
        } else {
            match crate::runtime::sync::resolve_visible_device(&visible, target) {
                Ok(Some(device)) => Some(device),
                Ok(None) => self
                    .plugin_host
                    .mirror_cast
                    .peer_ip(target)
                    .and_then(|ip| crate::runtime::sync::resolve_visible_device(&visible, &ip).ok().flatten()),
                Err(error) => {
                    return Err(CommandError::new("ambiguous_device", error.to_string()))
                }
            }
        };
        if let Some(device) = selected {
            if !device.device_kind().is_xiaomi_mobile() {
                return Err(CommandError::new(
                    "device_not_supported",
                    "只有小米手机和平板支持电脑端解锁",
                ));
            }
        }
        if (target.is_empty() || target == "default") && selected.is_none() {
            return Err(CommandError::new(
                "device_not_supported",
                "没有可用于电脑端解锁的小米手机或平板",
            ));
        }
        if !target.is_empty() && target != "default" && selected.is_none() {
            return Err(CommandError::new(
                "device_not_found",
                "目标设备不在当前已认证设备列表中",
            ));
        }

        let engine = self.mirror_business_engine()?;
        let snapshot = engine.snapshot();
        let peer = if let Some(device) = selected {
            self.resolve_business_peer(Business::Mirror, &device.device_id)
                .or_else(|| {
                    // 发现快照中的设备 ID 可能来自合并后的 BLE/mDNS 记录，副身份路由只登记短 ID。
                    // 使用同一条实时地址再次解析，避免 UI 传入型号或名称时被误判为离线。
                    device
                        .ip_addresses
                        .iter()
                        .find_map(|ip| self.resolve_business_peer(Business::Mirror, ip))
                })
        } else if target.is_empty() || target == "default" {
            snapshot
                .message_center_peers
                .iter()
                .find(|entry| entry.medium == MediumKind::Wlan)
                .map(|entry| entry.peer.short_id)
        } else {
            self.resolve_business_peer(Business::Mirror, target)
        }
        .ok_or_else(|| CommandError::new("device_offline", "设备未建立局域网连接，无法解锁手机"))?;
        let ready_entry = snapshot
            .message_center_peers
            .iter()
            .find(|entry| entry.peer.short_id == peer && entry.medium == MediumKind::Wlan)
            .cloned()
            .ok_or_else(|| CommandError::new("device_offline", "设备未建立局域网连接，无法解锁手机"))?;
        let Some(routes) = engine.routing_handle() else {
            return Err(CommandError::new("device_offline", "设备未建立局域网连接，无法解锁手机"));
        };
        let peer_key = peer.to_string();
        if let Some(ip) = ready_entry
            .peer
            .endpoint
            .map(|endpoint| endpoint.ip().to_string())
        {
            self.plugin_host.mirror_cast.set_peer_ip(&peer_key, ip);
        }
        let unlock_status = ProtoTrust::query_phone_unlock_status();
        let has_live_lease = self
            .plugin_host
            .mirror_cast
            .has_live_signaling_lease_for(&peer_key);
        if !self
            .plugin_host
            .mirror_cast
            .begin_unlock_request_with_status_sent(
                &peer_key,
                unlock_status.session_id,
                has_live_lease,
            )
        {
            return Err(CommandError::new("unlock_in_progress", "该设备已有解锁请求正在处理"));
        }

        let payload = MirrorCastMessage::Trust(unlock_status).encode();
        let stop = engine.stop_token();
        // 首次绑定需用户在手机输入锁屏密码 + Mac Touch ID 确认，预留 90 秒交互窗口。
        let deadline = Instant::now() + Duration::from_secs(90);

        let wait_receipt = |receipt: &interconnect_core::sdk::DeliveryReceipt,
                            deadline: Instant|
         -> CommandResult<DeliveryState> {
            loop {
                if self.is_closed() || stop.as_ref().is_some_and(|token| token.is_stopped()) {
                    receipt.cancel_queued();
                    return Err(CommandError::new("runtime_closed", "互联服务已停止"));
                }
                let snapshot = receipt.wait_terminal(Duration::from_millis(50));
                if snapshot.state.is_terminal() {
                    return Ok(snapshot.state);
                }
                if Instant::now() >= deadline {
                    receipt.cancel_queued();
                    return Err(CommandError::new("timeout", "发送解锁请求超时"));
                }
            }
        };

        let mut reused_signaling_lease = false;
        let status_receipt = match self
            .plugin_host
            .mirror_cast
            .send_on_active_signaling(&peer_key, payload.clone())
        {
            Some(Ok(receipt)) => {
                reused_signaling_lease = true;
                receipt
            }
            active_fallback => {
                if let Some(Err(error)) = active_fallback {
                    tracing::debug!(%error, "活动解锁信令租约投递失败，改用冷启动新路由");
                }
                // 冷启动必须先发送 ProtoHandshake 登记本机名称，再在同一租约内发 StatusAction。
                self.plugin_host
                    .mirror_cast
                    .reset_unlock_status_sent(&peer_key);
                let handshake_frame = self
                    .plugin_host
                    .mirror_cast
                    .build_sink_handshake_frame();
                let (sender, hs_receipt) = match routes.send_or_open_with_receipt(
                    peer,
                    MIRROR_CAST_FULL_SERVICE_NAME,
                    handshake_frame,
                    Some(MIRROR_CAST_TRUST_LEVEL),
                ) {
                    Ok(pair) => pair,
                    Err(error) => {
                        self.plugin_host.mirror_cast.clear_unlock_request(&peer_key);
                        tracing::warn!(%error, "电脑端解锁冷启动握手入队失败");
                        return Err(CommandError::new(
                            "unlock_route_failed",
                            format!("发送解锁请求失败：{error}"),
                        ));
                    }
                };
                match wait_receipt(&hs_receipt, deadline) {
                    Ok(DeliveryState::Submitted) => {}
                    Ok(_) => {
                        self.plugin_host.mirror_cast.clear_unlock_request(&peer_key);
                        return Err(CommandError::new(
                            "unlock_route_failed",
                            "解锁信令通道未建立",
                        ));
                    }
                    Err(err) => {
                        self.plugin_host.mirror_cast.clear_unlock_request(&peer_key);
                        return Err(err);
                    }
                }
                // 在提交 StatusAction 之前即置位 status_sent，防止局域网毫秒级回包被丢弃。
                self.plugin_host
                    .mirror_cast
                    .mark_unlock_status_sent(&peer_key);
                match sender.send_lease_bound(payload) {
                    Ok(receipt) => receipt,
                    Err(error) => {
                        self.plugin_host.mirror_cast.clear_unlock_request(&peer_key);
                        tracing::warn!(%error, "电脑端解锁状态查询入队失败");
                        return Err(CommandError::new(
                            "unlock_route_failed",
                            format!("发送解锁请求失败：{error}"),
                        ));
                    }
                }
            }
        };
        tracing::debug!(reused_signaling_lease, "电脑端解锁状态查询已进入投屏信令租约");
        match wait_receipt(&status_receipt, deadline) {
            Ok(DeliveryState::Submitted) => {}
            Ok(_) => {
                self.plugin_host.mirror_cast.clear_unlock_request(&peer_key);
                return Err(CommandError::new(
                    "unlock_route_failed",
                    "解锁信令通道未建立",
                ));
            }
            Err(err) => {
                self.plugin_host.mirror_cast.clear_unlock_request(&peer_key);
                return Err(err);
            }
        }

        let code = match self.plugin_host.mirror_cast.wait_unlock_request(
            &peer_key,
            deadline.saturating_duration_since(Instant::now()),
            || self.is_closed() || stop.as_ref().is_some_and(|token| token.is_stopped()),
        ) {
            UnlockWaitOutcome::Completed(code) => code,
            outcome => {
                self.plugin_host.trust_service.cancel_peer_auth(&peer_key);
                if let Some(cancel_trust) = self
                    .plugin_host
                    .mirror_cast
                    .take_pending_unlock_cancel(&peer_key)
                {
                    let cancel_frame = MirrorCastMessage::Trust(cancel_trust).encode();
                    let _ = self
                        .plugin_host
                        .mirror_cast
                        .send_on_active_signaling(&peer_key, cancel_frame);
                }
                return Err(match outcome {
                    UnlockWaitOutcome::Stopped => {
                        CommandError::new("runtime_closed", "互联服务已停止或身份已切换")
                    }
                    UnlockWaitOutcome::TimedOut => {
                        CommandError::new("timeout", "手机解锁认证超时")
                    }
                    UnlockWaitOutcome::Completed(_) => unreachable!(),
                });
            }
        };
        self.plugin_host.mirror_cast.clear_unlock_request(&peer_key);
        match code {
            0 => {
                self.changes.notify(super::Domain::Mirror);
                Ok(())
            }
            3 => Err(CommandError::new("unlock_cancelled", "手机取消了解锁认证")),
            20 => Err(CommandError::new("unlock_timeout", "手机解锁认证超时")),
            UNLOCK_CODE_UNSUPPORTED => Err(CommandError::new(
                "unlock_unsupported",
                "当前设备或身份不支持跨端解锁",
            )),
            UNLOCK_CODE_NOT_READY => Err(CommandError::new(
                "unlock_not_ready",
                "手机当前不满足跨端解锁条件",
            )),
            UNLOCK_CODE_ROUTE_FAILED => Err(CommandError::new(
                "unlock_route_failed",
                "解锁信令通道已断开",
            )),
            _ => Err(CommandError::new("unlock_failed", "手机解锁认证失败")),
        }
    }

    /// 在独立后台线程中异步发起跨端解锁，供锁屏投屏自动解锁与投屏窗口快捷解锁按钮共用。
    /// 不阻塞投屏信令收包线程或 WGPU 窗口主循环；若目标设备已有解锁在进行则直接去重忽略。
    pub(crate) fn spawn_mirror_unlock_async(
        self: &Arc<Self>,
        target: String,
        source: &'static str,
    ) {
        if self.is_closed() || !self.supports_mirror_phone_unlock() || !self.mirror_relay_enabled() {
            return;
        }
        let target = target.trim().to_owned();
        if target.is_empty() {
            return;
        }
        let Some(token) = self.plugin_host.mirror_cast.try_begin_mirror_unlock(&target) else {
            return;
        };

        struct MirrorUnlockOriginGuard {
            runtime: Arc<Runtime>,
            token: u64,
        }
        impl Drop for MirrorUnlockOriginGuard {
            fn drop(&mut self) {
                self.runtime
                    .plugin_host
                    .mirror_cast
                    .end_mirror_unlock(self.token);
            }
        }

        let origin_guard = MirrorUnlockOriginGuard {
            runtime: Arc::clone(self),
            token,
        };
        let runtime = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("mirror-quick-unlock".to_string())
            .spawn(move || {
                let _origin_guard = origin_guard;
                // 锁屏发起投屏时先等待投屏窗口就绪（上限 1.5s），避免系统 Touch ID 弹窗抢跑在
                // 投屏窗口创建之前导致 macOS 将主窗口记为前序前台应用。
                if source == "auto_lockscreen_mirror" {
                    if let Some(sink) = runtime.plugin_host.cast.miplay_sink() {
                        let mut candidates = vec![target.clone()];
                        if let Some(ip) = runtime.plugin_host.mirror_cast.peer_ip(&target) {
                            candidates.push(ip);
                        }
                        let _ = sink.wait_for_window_open(
                            &candidates,
                            std::time::Duration::from_millis(1500),
                            || runtime.is_closed(),
                        );
                    }
                    if runtime.is_closed()
                        || !runtime
                            .plugin_host
                            .mirror_cast
                            .is_phone_keyguard_locked_for(&target)
                    {
                        return;
                    }
                }

                let outcome = runtime.unlock_phone(&target);
                let should_restore_focus = match &outcome {
                    Ok(()) => {
                        tracing::info!(source, "投屏快捷跨端解锁完成");
                        true
                    }
                    Err(err) => {
                        tracing::debug!(source, code = err.code, message = %err.message, "投屏快捷跨端解锁未完成");
                        matches!(err.code, "unlock_cancelled" | "unlock_failed")
                    }
                };
                if should_restore_focus
                    && !runtime
                        .plugin_host
                        .mirror_cast
                        .was_mirror_unlock_focus_requested(token)
                {
                    runtime
                        .plugin_host
                        .mirror_cast
                        .request_window_focus_for(&target);
                }
            });
    }

    /// 通过 `com.xiaomi.mirror:cast` 发送 `ProtoRequestAppScreen`（`msg_type = 62`）在独立窗口打开手机最近应用。
    pub(crate) fn open_recent_app(
        self: &Arc<Self>,
        target_device: &str,
        _session_id: u64,
        package_name: &str,
    ) -> CommandResult<usize> {
        use crate::services::mirror::protocol::{
            MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_TRUST_LEVEL,
        };
        use interconnect_core::sdk::{DeliveryState, MediumKind};
        use std::time::{Duration, Instant};

        self.require_mirror_relay()?;
        self.require_target_capability(
            target_device,
            |caps| caps.screen_mirror,
            "该设备不支持应用流转与投屏",
        )?;
        let pkg = package_name.trim();
        if pkg.is_empty() {
            return Err(CommandError::new("invalid_package", "应用包名不能为空"));
        }

        let engine = self.mirror_business_engine()?;
        let snapshot = engine.snapshot();
        let peer = if target_device.trim().is_empty() {
            let wlan_peers: Vec<_> = snapshot
                .message_center_peers
                .iter()
                .filter(|entry| entry.medium == MediumKind::Wlan)
                .map(|entry| entry.peer.short_id)
                .collect();
            (wlan_peers.len() == 1).then(|| wlan_peers[0])
        } else {
            self.resolve_business_peer(Business::Mirror, target_device)
        };
        let ready_entry = peer.and_then(|id| {
            snapshot
                .message_center_peers
                .iter()
                .find(|entry| entry.peer.short_id == id && entry.medium == MediumKind::Wlan)
                .cloned()
        });

        if let (Some(ready), Some(routes), Some(stop)) = (
            ready_entry,
            engine.routing_handle(),
            engine.stop_token(),
        ) {
            let peer_id = ready.peer.short_id;
            let peer_key = peer_id.to_string();
            let peer_ip = ready.peer.endpoint.map(|ep| ep.ip().to_string());
            if let Some(ip) = peer_ip.as_deref() {
                self.plugin_host
                    .mirror_cast
                    .set_peer_ip(&peer_key, ip.to_owned());
            }
            let support_screen_from = snapshot.peer_metadata.iter().any(|entry| {
                entry.medium == MediumKind::Wlan
                    && entry.peer.short_id == peer_id
                    && entry.metadata.mirror_support_screen_from
            });
            let had_stopped_op = self
                .plugin_host
                .cast
                .operation_for(&peer_key)
                .or_else(|| {
                    (!target_device.trim().is_empty())
                        .then(|| self.plugin_host.cast.operation_for(target_device))
                        .flatten()
                })
                .is_some_and(|op| op.is_stopped());
            if had_stopped_op {
                if let Some(sender) = routes.sender_for(&peer_key, MIRROR_CAST_FULL_SERVICE_NAME) {
                    sender.close();
                }
                self.plugin_host
                    .mirror_cast
                    .clear_stale_session_for(&peer_key);
            }

            let mut targets: Vec<&str> = vec![peer_key.as_str()];
            if !target_device.trim().is_empty() {
                targets.push(target_device.trim());
            }
            if let Some(ip) = peer_ip.as_deref() {
                targets.push(ip);
            }
            let (operation, created_new) = self.plugin_host.cast.ensure_operation(&targets, &stop);
            if created_new {
                self.plugin_host.mirror_cast.arm_auto_unlock(&peer_key);
            }
            let frame = self
                .plugin_host
                .mirror_cast
                .encode_open_recent_app(pkg, support_screen_from);
            let (sender, receipt) = match routes.send_or_open_with_receipt(
                peer_id,
                MIRROR_CAST_FULL_SERVICE_NAME,
                frame,
                Some(MIRROR_CAST_TRUST_LEVEL),
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    if created_new {
                        self.plugin_host.cast.finish_operation(&operation);
                    }
                    tracing::warn!(package = pkg, %err, "打开手机应用请求入队失败");
                    return Err(CommandError::new(
                        "mirror_app_open_failed",
                        format!("打开手机应用失败：{err}"),
                    ));
                }
            };

            let deadline = Instant::now() + Duration::from_secs(12);
            let delivery = loop {
                if self.is_closed() || stop.is_stopped() || operation.is_stopped() {
                    receipt.cancel_queued();
                    if created_new {
                        self.plugin_host.cast.finish_operation(&operation);
                    }
                    return Err(CommandError::new("runtime_closed", "投屏服务已停止"));
                }
                let snap = receipt.wait_terminal(Duration::from_millis(50));
                if snap.state.is_terminal() {
                    break snap;
                }
                if Instant::now() >= deadline {
                    receipt.cancel_queued();
                    if created_new {
                        self.plugin_host.cast.finish_operation(&operation);
                    }
                    return Err(CommandError::new("timeout", "发送打开手机应用请求超时"));
                }
            };

            return match delivery.state {
                DeliveryState::Submitted => {
                    tracing::info!(
                        package = pkg,
                        support_screen_from,
                        "已通过 com.xiaomi.mirror:cast 提交打开手机应用请求"
                    );
                    self.changes.notify(super::Domain::Mirror);
                    Ok(1)
                }
                DeliveryState::NotSent => {
                    let ch = sender.snapshot();
                    let detail = ch
                        .detail
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("投屏通道未建立");
                    if created_new {
                        self.plugin_host.cast.finish_operation(&operation);
                    }
                    tracing::warn!(
                        package = pkg,
                        wire_status = ?ch.wire_status,
                        detail,
                        "打开手机应用失败：投屏通道被拒绝"
                    );
                    Err(CommandError::new(
                        "mirror_app_open_failed",
                        format!(
                            "打开手机应用失败：投屏通道被拒绝 (status={:?}, {detail})",
                            ch.wire_status
                        ),
                    ))
                }
                DeliveryState::OutcomeUnknown | DeliveryState::Queued | DeliveryState::Claimed => {
                    receipt.cancel_queued();
                    if created_new {
                        self.plugin_host.cast.finish_operation(&operation);
                    }
                    Err(CommandError::new("timeout", "发送打开手机应用请求超时"))
                }
            };
        }

        // 无实时 WLAN MessageCenter 时，仅在已存在直连/P2P 投屏会话时回退至定向队列。
        if Arc::ptr_eq(&engine, &self.engine)
            && self.plugin_host.mirror_cast.has_session_for(target_device)
        {
            self.plugin_host
                .mirror_cast
                .queue_open_recent_app_for(target_device, pkg, false);
            let delivered = if target_device.is_empty() {
                self.plugin_host.flush_outbound().0
            } else {
                self.plugin_host.flush_outbound_for(target_device)
            };
            if delivered > 0 {
                self.changes.notify(super::Domain::Mirror);
                return Ok(delivered);
            }
        }
        Err(CommandError::new(
            "device_offline",
            "设备未建立局域网连接，无法打开手机应用",
        ))
    }
}
