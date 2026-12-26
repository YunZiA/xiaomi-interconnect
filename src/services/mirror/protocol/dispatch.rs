//! 入站控制帧分发及屏幕会话状态转换。

use super::*;

struct DisplayChanged<'a>(&'a MirrorCastChannelService);
impl Drop for DisplayChanged<'_> {
    fn drop(&mut self) {
        self.0.notify_display_change();
    }
}

/// 屏幕配置事件（`ProtoScreenConfigurationChanged.configuration`）的分发分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScreenConfigKind {
    /// 建屏预检查请求（`PREPARE_CHECK = 12`）。
    PrepareCheck,
    /// 创建虚拟屏幕（`ON_CREATE = 0`）。
    Create,
    /// 屏幕尺寸或全屏状态变化（`SIZE_CHANGED = 1`、`FULL_SCREEN_CHANGED = 4`）。
    Resize,
    /// 屏幕隐藏/关闭（`ON_HIDE = 3`）。
    Hide,
    /// 建屏被拒绝或失败（`SUPPORT_SCREEN_MAX_WARNING = 7`、`SUBSCREEN_ALREADY_OPEN = 13`、`OPEN_ERROR_APP_UNINSTALL = 14`）。
    OpenRejected,
    /// 运行期状态或提示通知（`2, 5, 6, 8, 9, 10, 11`），无需修改会话状态。
    BenignRuntimeEvent(&'static str),
    /// 协议 `0..=14` 之外的未知配置码。
    Unknown(i32),
}

/// 将 `ProtoScreenConfigurationChanged.configuration` 映射为明确的协议分类。
pub(crate) fn classify_screen_config(configuration: i32) -> ScreenConfigKind {
    match configuration {
        screen_config::PREPARE_CHECK => ScreenConfigKind::PrepareCheck,
        screen_config::ON_CREATE => ScreenConfigKind::Create,
        screen_config::SIZE_CHANGED | screen_config::FULL_SCREEN_CHANGED => {
            ScreenConfigKind::Resize
        }
        screen_config::ON_HIDE => ScreenConfigKind::Hide,
        screen_config::SUPPORT_SCREEN_MAX_WARNING
        | screen_config::SUBSCREEN_ALREADY_OPEN
        | screen_config::OPEN_ERROR_APP_UNINSTALL => ScreenConfigKind::OpenRejected,
        screen_config::SUPPORT_SWITCH_TASK_TO_NEW_SCREEN => {
            ScreenConfigKind::BenignRuntimeEvent("支持切换任务到新屏幕")
        }
        screen_config::BACK_PRESS_WARNING => ScreenConfigKind::BenignRuntimeEvent("返回键提示"),
        screen_config::ON_FOCUS => ScreenConfigKind::BenignRuntimeEvent("屏幕焦点变化"),
        screen_config::UPDATE_SCREEN_APP => ScreenConfigKind::BenignRuntimeEvent("屏幕应用信息更新"),
        screen_config::UPDATE_SCREENSHOT => ScreenConfigKind::BenignRuntimeEvent("屏幕截图更新"),
        screen_config::UPDATE_SUBSCREEN_APPS => {
            ScreenConfigKind::BenignRuntimeEvent("副屏应用列表更新")
        }
        screen_config::SUBSCREEN_OVERLAY_WARNING => {
            ScreenConfigKind::BenignRuntimeEvent("副屏悬浮遮挡提示")
        }
        other => ScreenConfigKind::Unknown(other),
    }
}

impl MirrorCastChannelService {
    /// 处理 mirror:cast 通道中连续的一帧或多帧 MessageConvert。
    pub fn handle_channel_payload(&self, peer_id: &str, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        self.handle_payload_with_sender(peer_id, payload, None, false)
    }

    /// 只有 SDK 认证的同账号 WLAN 通道可以使用 Mac 专用显示参数。
    pub(crate) fn handle_cast_rpc(
        &self,
        ctx: &interconnect_core::sdk::ChannelContext,
        payload: &[u8],
    ) -> Result<Vec<Vec<u8>>> {
        use interconnect_core::sdk::{AuthenticatedTrust, MediumKind};
        let mac_display = self.macbook_sink.load(Ordering::Acquire)
            && ctx.medium == MediumKind::Wlan
            && ctx.trust == AuthenticatedTrust::SameAccount;
        self.handle_payload_with_sender(
            &ctx.peer.short_id.to_string(), payload, Some(&ctx.sender), mac_display,
        )
    }

    /// 仅认证 RPC 入口提供具体租约；兼容的无租约入口不能关联未标识会话的鉴权材料。
    pub(crate) fn handle_authenticated_channel_payload(
        &self,
        peer_id: &str,
        payload: &[u8],
        sender: &interconnect_core::sdk::ChannelSender,
    ) -> Result<Vec<Vec<u8>>> {
        self.handle_payload_with_sender(peer_id, payload, Some(sender), false)
    }

    fn handle_payload_with_sender(
        &self,
        peer_id: &str,
        payload: &[u8],
        sender: Option<&interconnect_core::sdk::ChannelSender>,
        mac_display: bool,
    ) -> Result<Vec<Vec<u8>>> {
        let messages = MirrorCastMessage::decode_all(payload)?;
        let mut replies = Vec::new();
        for msg in messages {
            let mut msg_replies = self.handle_message_with_sender(peer_id, msg, sender, mac_display)?;
            replies.append(&mut msg_replies);
        }
        Ok(replies)
    }

    /// 投屏与应用流转关闭时拒绝入站 `com.xiaomi.mirror:cast` 请求：
    /// 收到手机预备连接事件 `EVENT_PREPARE_ADVANCED_CONNECTION (16)` 时立即回复失败（`0`），
    /// 避免手机端长时间阻塞等待超时；其余投屏启动帧静默忽略，不拉起任何投屏窗口。
    pub fn reject_channel_payload(&self, peer_id: &str, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        let messages = MirrorCastMessage::decode_all(payload)?;
        let mut replies = Vec::new();
        for msg in messages {
            if let MirrorCastMessage::SimpleEvent(ev) = msg {
                if ev.event == 16 {
                    let reason = match ev.value {
                        Some(proto_simple_event::Value::VUint32(v)) => v,
                        _ => 0,
                    };
                    info!(
                        peer=trace::anonymous(peer_id),
                        session_id = ev.session_id,
                        reason,
                        "Rejecting inbound mirror/app-relay prepare request while mirror relay switch is off"
                    );
                    replies.push(
                        MirrorCastMessage::SimpleEvent(
                            ProtoSimpleEvent::prepare_advanced_connection_response(
                                ev.session_id,
                                0,
                            ),
                        )
                        .encode(),
                    );
                    if reason == 1 {
                        replies.push(
                            MirrorCastMessage::SimpleEvent(
                                ProtoSimpleEvent::prepare_response_relay_app(ev.session_id, 0),
                            )
                            .encode(),
                        );
                    }
                }
            }
        }
        Ok(replies)
    }

    pub fn handle_message(&self, peer_id: &str, msg: MirrorCastMessage) -> Result<Vec<Vec<u8>>> {
        self.handle_message_with_sender(peer_id, msg, None, false)
    }

    fn handle_message_with_sender(
        &self,
        peer_id: &str,
        msg: MirrorCastMessage,
        sender: Option<&interconnect_core::sdk::ChannelSender>,
        mac_display: bool,
    ) -> Result<Vec<Vec<u8>>> {
        // 消息解析更新屏幕状态后再通知等待者，避免检查与睡眠之间漏掉鉴权配置。
        let _display_change = DisplayChanged(self);
        let signaling_lease = sender.map(|sender| sender.lease_id().key());
        {
            let mut sessions = self.sessions.write().unwrap();
            if let Some(sender) = sender {
                if !sender.is_open() {
                    return Ok(Vec::new());
                }
                let entry =
                    sessions
                        .entry(peer_id.to_string())
                        .or_insert_with(|| MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip: self.peer_ip(peer_id),
                            audio_to_sink: self.default_audio_to_sink.load(Ordering::Relaxed),
                            ..Default::default()
                        });
                if !entry.bind_signaling_lease(sender) {
                    return Ok(Vec::new());
                }
                if let MirrorCastMessage::Handshake(hs) = &msg {
                    entry.file_server = FileServerAdvertisement::from_handshake(hs.file_server_port);
                    info!(
                        ?signaling_lease,
                        file_server = entry.file_server.status(),
                        "收到妙享资源端口声明"
                    );
                }
            } else if sessions
                .get(peer_id)
                .is_some_and(|entry| entry.signaling_lease.is_some())
            {
                return Ok(Vec::new());
            }
        }
        let mut replies = Vec::new();
        match msg {
            MirrorCastMessage::Heartbeat => {
                replies.push(MirrorCastMessage::Heartbeat.encode());
            }
            MirrorCastMessage::Handshake(hs) => {
                info!(
                    peer = trace::anonymous(peer_id),
                    app_version = hs.app_version,
                    "com.xiaomi.mirror:cast Handshake received"
                );
                let peer_ip = self.peer_ip(peer_id);
                {
                    let mut sessions = self.sessions.write().unwrap();
                    let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                        MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip,
                            ..Default::default()
                        }
                    });
                    entry.device_name = hs.device_name;
                    entry.product_name = hs.product_name;
                    entry.market_name = hs.market_name;
                    entry.os_version_name = hs.os_version_name;
                    entry.app_version = hs.app_version;
                    entry.capabilities = hs.capabilities;
                }
                // 依次回复信任查询（LiveScreenTrustManager.queryPhoneAuthStatus）、
                // PC 握手（CommonMessageHandler.java:691–694）与 SyncScreenInfo。
                replies.extend(self.build_sink_bootstrap_frames());
            }
            MirrorCastMessage::DeviceInfo(info) => {
                info!(
                    peer = trace::anonymous(peer_id),
                    "com.xiaomi.mirror:cast DeviceInfo received"
                );
                let mut sessions = self.sessions.write().unwrap();
                let entry =
                    sessions
                        .entry(peer_id.to_string())
                        .or_insert_with(|| MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip: self.peer_ip(peer_id),
                            ..Default::default()
                        });
                if !info.phone_name.is_empty() {
                    entry.device_name = info.phone_name.clone();
                }
                if !info.phone_model.is_empty() {
                    entry.product_name = info.phone_model.clone();
                }
                // 确认 DeviceInfo，成功结果码为 0。
                let mut ack = info;
                ack.ack_ret = 0;
                replies.push(MirrorCastMessage::DeviceInfo(ack).encode());
            }
            MirrorCastMessage::ScreenConfigurationChanged(cfg) => {
                let port = if cfg.port > 0 {
                    cfg.port as u16
                } else {
                    DEFAULT_MIRROR_RTSP_PORT.saturating_add(cfg.screen_id as u16)
                };
                match classify_screen_config(cfg.configuration) {
                    ScreenConfigKind::PrepareCheck => {
                        let mut prep = ProtoScreenAction::prepare_result(
                            cfg.session_id,
                            cfg.screen_id,
                            &cfg.app_id,
                            0,
                        );
                        prep.open_mirror_screen_from = cfg.on_create_from;
                        replies.push(MirrorCastMessage::ScreenAction(prep).encode());
                    }
                    ScreenConfigKind::Create => {
                        let peer_ip = self.peer_ip(peer_id);
                        let is_landscape = cfg.is_landscape
                            || (cfg.width > 0 && cfg.height > 0 && cfg.width > cfg.height);
                        let mut display_cfg = MirrorScreenDisplayConfig {
                            session_id: cfg.session_id,
                            screen_id: cfg.screen_id,
                            uses_window_auth: false,
                            authorized_app_relay: false,
                            signaling_lease,
                            rtsp_port: port,
                            width: cfg.width,
                            height: cfg.height,
                            real_width: cfg.real_width,
                            real_height: cfg.real_height,
                            is_landscape,
                            is_flip_fold: cfg.is_flip_fold,
                            full_screen: cfg.full_screen,
                            app_id: cfg.app_id.clone(),
                            app_name: cfg.app_name.clone(),
                            rounded_corner_radius: cfg.rounded_corner_radius,
                            miplay_auth_params: None,
                        };
                        let route_to_sink = {
                            let default_audio = self.default_audio_to_sink.load(Ordering::Relaxed);
                            let mut sessions = self.sessions.write().unwrap();
                            let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                                MirrorCastPeerSession {
                                    peer_id: peer_id.to_string(),
                                    peer_ip: peer_ip.clone(),
                                    audio_to_sink: default_audio,
                                    ..Default::default()
                                }
                            });
                            display_cfg.uses_window_auth = entry.uses_window_auth(
                                cfg.screen_id,
                                cfg.session_id,
                                cfg.on_create_from,
                                &cfg.app_id,
                            );
                            if !entry.accept_display(cfg.screen_id, cfg.session_id, signaling_lease, display_cfg.uses_window_auth)
                            {
                                return Ok(replies);
                            }
                            // 查找鉴权参数和提交显示配置必须在同一次写锁内完成，不能覆盖并发到达的密钥事件。
                            let is_new_display = !entry
                                .screens
                                .get(&cfg.screen_id)
                                .is_some_and(|s| s.session_id == cfg.session_id);
                            let prior_authorized_relay = !is_new_display
                                && entry
                                    .screens
                                    .get(&cfg.screen_id)
                                    .is_some_and(|s| s.session_id == cfg.session_id && s.authorized_app_relay);
                            let relay = if display_cfg.uses_window_auth {
                                if is_new_display {
                                    let _ = entry
                                        .relays
                                        .consume_pending_app_window(cfg.on_create_from, &cfg.app_id);
                                    let _ = entry.relays.created(
                                        cfg.screen_id,
                                        cfg.session_id,
                                        cfg.on_create_from,
                                    );
                                }
                                // 首次窗口命中通道级 window_auth 时，仅将 Pending 标记为 Consumed，
                                // 不取消其排队公钥应答（该应答由 window_auth 持有）。
                                if matches!(entry.pending_channel_auth, PendingChannelAuth::Pending(_)) {
                                    entry.pending_channel_auth = PendingChannelAuth::Consumed;
                                }
                                false
                            } else {
                                is_new_display
                                    && (entry.relays.created(
                                        cfg.screen_id,
                                        cfg.session_id,
                                        cfg.on_create_from,
                                    ) || entry
                                        .relays
                                        .consume_pending_app_window(cfg.on_create_from, &cfg.app_id))
                            };
                            display_cfg.authorized_app_relay =
                                cfg.screen_id != 0 && (relay || prior_authorized_relay);
                            display_cfg.miplay_auth_params = if display_cfg.uses_window_auth {
                                entry.auth_for_display(&display_cfg)
                            } else {
                                entry.auth_for_new_display(cfg.session_id, relay)
                            };
                            if let Some(previous) =
                                entry.screens.insert(cfg.screen_id, display_cfg.clone())
                            {
                                if previous.session_id != cfg.session_id {
                                    entry.forget_unused_session_auth(previous.session_id);
                                }
                            }
                            entry.audio_to_sink
                        };
                        info!(
                            peer=trace::anonymous(peer_id),
                            session_id = display_cfg.session_id,
                            screen_id = display_cfg.screen_id,
                            rtsp_port = display_cfg.rtsp_port,
                            width = display_cfg.width,
                            height = display_cfg.height,
                            real_width = display_cfg.real_width,
                            real_height = display_cfg.real_height,
                            is_landscape = display_cfg.is_landscape,
                            rounded_corner_radius = ?display_cfg.rounded_corner_radius,
                            has_auth = display_cfg.miplay_auth_params.is_some(),
                            window_auth = display_cfg.uses_window_auth,
                            "com.xiaomi.mirror:cast ON_CREATE display ready"
                        );
                        if cfg.screen_id == 0 {
                            // 镜像主屏就绪后立即下发 `EVENT_PAD_SOUND_ON (32)` 同步发声端设置，
                            // 使手机端开启媒体音频采集混音并静音外放（或按用户选择保留手机发声）。
                            replies.push(
                                MirrorCastMessage::SimpleEvent(
                                    ProtoSimpleEvent::pad_sound_routing(
                                        cfg.session_id,
                                        route_to_sink,
                                    ),
                                )
                                .encode(),
                            );
                        }
                        if let Some(cb) = self.on_screen_ready.lock().unwrap().clone() {
                            cb(peer_id, &display_cfg, peer_ip.as_deref())?;
                        }
                    }
                    ScreenConfigKind::Resize => {
                        let updated = {
                            let mut sessions = self.sessions.write().unwrap();
                            let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                                MirrorCastPeerSession {
                                    peer_id: peer_id.to_string(),
                                    peer_ip: self.peer_ip(peer_id),
                                    ..Default::default()
                                }
                            });
                            if entry.signaling_lease_key() != signaling_lease
                                || sender.is_some_and(|sender| !sender.is_open())
                            {
                                info!(screen_id = cfg.screen_id, "忽略失效租约的尺寸更新");
                                return Ok(replies);
                            }
                            let Some(disp) = entry
                                .screens
                                .get_mut(&cfg.screen_id)
                                .filter(|screen| screen.session_id == cfg.session_id)
                            else {
                                info!(
                                    screen_id = cfg.screen_id,
                                    session_id = cfg.session_id,
                                    "忽略没有匹配显示会话的尺寸更新"
                                );
                                return Ok(replies);
                            };
                            if cfg.width > 0 {
                                disp.width = cfg.width;
                            }
                            if cfg.height > 0 {
                                disp.height = cfg.height;
                            }
                            if cfg.real_width > 0 {
                                disp.real_width = cfg.real_width;
                            }
                            if cfg.real_height > 0 {
                                disp.real_height = cfg.real_height;
                            }
                            if let Some(rc) = cfg.rounded_corner_radius {
                                if rc.top_left > 0
                                    || rc.top_right > 0
                                    || rc.bottom_left > 0
                                    || rc.bottom_right > 0
                                {
                                    disp.rounded_corner_radius = Some(rc);
                                }
                            }
                            disp.is_landscape = cfg.is_landscape
                                || (disp.width > 0 && disp.height > 0 && disp.width > disp.height);
                            disp.is_flip_fold = cfg.is_flip_fold;
                            disp.full_screen = cfg.full_screen;
                            disp.clone()
                        };
                        info!(
                            peer = trace::anonymous(peer_id),
                            screen_id = updated.screen_id,
                            width = updated.width,
                            height = updated.height,
                            is_landscape = updated.is_landscape,
                            "com.xiaomi.mirror:cast SIZE_CHANGED display updated"
                        );
                        if let Some(cb) = self.on_screen_resize.lock().unwrap().clone() {
                            cb(peer_id, &updated);
                        }
                    }
                    ScreenConfigKind::Hide => {
                        info!(
                            peer = trace::anonymous(peer_id),
                            screen_id = cfg.screen_id,
                            "com.xiaomi.mirror:cast ON_HIDE received"
                        );
                        let removed = {
                            let mut sessions = self.sessions.write().unwrap();
                            sessions.get_mut(peer_id).is_some_and(|sess| {
                                if sess.signaling_lease_key() == signaling_lease
                                    && !sender.is_some_and(|sender| !sender.is_open())
                                    && sess
                                        .screens
                                        .get(&cfg.screen_id)
                                        .is_some_and(|screen| screen.session_id == cfg.session_id)
                                {
                                    sess.screens.remove(&cfg.screen_id);
                                    sess.forget_unused_session_auth(cfg.session_id);
                                    true
                                } else {
                                    false
                                }
                            })
                        };
                        if removed {
                            if let Some(cb) = self.on_screen_closed.lock().unwrap().clone() {
                                cb(&MirrorScreenKey {
                                    peer_id: peer_id.into(),
                                    signaling_lease,
                                    screen_id: cfg.screen_id,
                                    session_id: cfg.session_id,
                                });
                            }
                        } else {
                            info!(
                                screen_id = cfg.screen_id,
                                session_id = cfg.session_id,
                                "忽略已关闭或不匹配的屏幕会话"
                            );
                        }
                    }
                    ScreenConfigKind::OpenRejected => {
                        let removed_screen = {
                            let mut sessions = self.sessions.write().unwrap();
                            sessions.get_mut(peer_id).is_some_and(|entry| {
                                if entry.signaling_lease_key() != signaling_lease
                                    || sender.is_some_and(|sender| !sender.is_open())
                                {
                                    return false;
                                }
                                if entry.relays.cancel(cfg.session_id) {
                                    entry.discard_unassigned_auth();
                                }
                                let _ = entry.relays.cancel_app_window(&cfg.app_id);
                                // 应用未安装导致的建屏错误若已残留对应屏幕条目则一并清理；
                                // `SUBSCREEN_ALREADY_OPEN` 等提示不误关已有健康屏幕。
                                let removed = if cfg.configuration
                                    == screen_config::OPEN_ERROR_APP_UNINSTALL
                                    && entry
                                        .screens
                                        .get(&cfg.screen_id)
                                        .is_some_and(|screen| screen.session_id == cfg.session_id)
                                {
                                    entry.screens.remove(&cfg.screen_id);
                                    true
                                } else {
                                    false
                                };
                                entry.forget_unused_session_auth(cfg.session_id);
                                removed
                            })
                        };
                        if removed_screen {
                            if let Some(cb) = self.on_screen_closed.lock().unwrap().clone() {
                                cb(&MirrorScreenKey {
                                    peer_id: peer_id.into(),
                                    signaling_lease,
                                    screen_id: cfg.screen_id,
                                    session_id: cfg.session_id,
                                });
                            }
                        }
                        info!(
                            session_id = cfg.session_id,
                            app_id = %cfg.app_id,
                            configuration = cfg.configuration,
                            "手机未新建应用屏幕"
                        );
                    }
                    ScreenConfigKind::BenignRuntimeEvent(event) => {
                        debug!(
                            peer = trace::anonymous(peer_id),
                            screen_id = cfg.screen_id,
                            session_id = cfg.session_id,
                            configuration = cfg.configuration,
                            event,
                            "收到投屏运行期状态通知"
                        );
                    }
                    ScreenConfigKind::Unknown(other) => {
                        info!(
                            peer = trace::anonymous(peer_id),
                            configuration = other,
                            screen_id = cfg.screen_id,
                            "收到未知屏幕配置码"
                        );
                    }
                }
            }
            MirrorCastMessage::UpdateMirrorPort(mp) => {
                let port = if mp.port > 0 {
                    mp.port as u16
                } else {
                    DEFAULT_MIRROR_RTSP_PORT
                };
                info!(
                    peer = trace::anonymous(peer_id),
                    screen_id = mp.screen_id,
                    port,
                    "com.xiaomi.mirror:cast UpdateMirrorPort received"
                );
                let peer_ip = self.peer_ip(peer_id);
                let display_cfg = {
                    let mut sessions = self.sessions.write().unwrap();
                    let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                        MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip: peer_ip.clone(),
                            ..Default::default()
                        }
                    });
                    let existing_app_id = entry
                        .screens
                        .get(&mp.screen_id)
                        .map(|s| s.app_id.clone())
                        .unwrap_or_default();
                    let uses_window_auth = entry.uses_window_auth(
                        mp.screen_id,
                        mp.session_id,
                        create_screen_reason::NONE,
                        &existing_app_id,
                    );
                    if !entry.accept_display(mp.screen_id, mp.session_id, signaling_lease, uses_window_auth) {
                        return Ok(replies);
                    }
                    let relay = entry.relays.created(
                        mp.screen_id,
                        mp.session_id,
                        create_screen_reason::NONE,
                    );
                    let cached_auth = if uses_window_auth {
                        entry.screens.get(&mp.screen_id).and_then(|s| entry.auth_for_display(s))
                    } else {
                        entry.auth_for_new_display(mp.session_id, relay)
                    };
                    if let Some(previous) = entry
                        .screens
                        .get(&mp.screen_id)
                        .filter(|screen| screen.session_id != mp.session_id)
                        .map(|screen| screen.session_id)
                    {
                        entry.screens.remove(&mp.screen_id);
                        entry.forget_unused_session_auth(previous);
                    }
                    let disp = entry.screens.entry(mp.screen_id).or_insert_with(|| {
                        MirrorScreenDisplayConfig {
                            session_id: mp.session_id,
                            screen_id: mp.screen_id,
                            uses_window_auth,
                            authorized_app_relay: false,
                            signaling_lease,
                            rtsp_port: port,
                            width: 1080,
                            height: 2400,
                            real_width: 1080,
                            real_height: 2400,
                            is_landscape: false,
                            is_flip_fold: false,
                            full_screen: false,
                            app_id: String::new(),
                            app_name: String::new(),
                            rounded_corner_radius: None,
                            miplay_auth_params: cached_auth,
                        }
                    });
                    disp.rtsp_port = port;
                    disp.clone()
                };
                if let Some(cb) = self.on_screen_ready.lock().unwrap().clone() {
                    cb(peer_id, &display_cfg, peer_ip.as_deref())?;
                }
            }
            MirrorCastMessage::Trust(trust) => {
                if let Some(verify_event) = trust.verify_event.as_ref() {
                    debug!(
                        peer = trace::anonymous(peer_id),
                        session_id = trust.session_id,
                        feature = verify_event.feature,
                        code = verify_event.code,
                        "收到投屏 Trust 验证结果事件"
                    );
                    return Ok(replies);
                }
                let Some(status_event) = trust.status_event.as_ref() else {
                    debug!(
                        peer = trace::anonymous(peer_id),
                        message_type = trust.message_type,
                        session_id = trust.session_id,
                        "忽略没有状态事件的投屏 Trust 消息"
                    );
                    return Ok(replies);
                };
                let Some(auth) = status_event.auth.as_ref() else {
                    debug!(
                        peer = trace::anonymous(peer_id),
                        session_id = trust.session_id,
                        "忽略缺少 auth 状态的投屏 Trust 消息"
                    );
                    return Ok(replies);
                };
                if trust.message_type != 1 || trust.session_id == 0 || !auth.features.contains(&1) {
                    debug!(
                        peer = trace::anonymous(peer_id),
                        message_type = trust.message_type,
                        session_id = trust.session_id,
                        auth_features = ?auth.features,
                        "忽略不符合官方状态事件契约的投屏 Trust 消息"
                    );
                    return Ok(replies);
                }

                // 仅在手机处于锁屏状态时发送一次 VerifyAction；已解锁状态或同一锁屏周期内重推均不触发弹窗。
                let should_verify = {
                    let mut sessions = self.sessions.write().unwrap();
                    let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                        MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip: self.peer_ip(peer_id),
                            ..Default::default()
                        }
                    });
                    if entry.signaling_lease_key() != signaling_lease
                        || sender.is_some_and(|sender| !sender.is_open())
                    {
                        false
                    } else if status_event.local_keyguard_status == 0 {
                        entry.trust_verify_pending_for_lock = false;
                        entry.last_trust_status_session = Some(trust.session_id);
                        debug!(
                            peer = trace::anonymous(peer_id),
                            session_id = trust.session_id,
                            "手机未处于锁屏状态，跳过发送投屏 VerifyAction"
                        );
                        return Ok(replies);
                    } else if !entry.trust_verify_pending_for_lock
                        && entry.last_trust_status_session != Some(trust.session_id)
                    {
                        entry.trust_verify_pending_for_lock = true;
                        entry.last_trust_status_session = Some(trust.session_id);
                        true
                    } else {
                        entry.last_trust_status_session = Some(trust.session_id);
                        false
                    }
                };
                if should_verify {
                    let verify = ProtoTrust::verify_auth_status(auth.local_risk);
                    info!(
                        peer = trace::anonymous(peer_id),
                        status_session_id = trust.session_id,
                        verify_session_id = verify.session_id,
                        risk = auth.local_risk,
                        "按官方 Trust 状态响应发送 VerifyAction"
                    );
                    replies.push(MirrorCastMessage::Trust(verify).encode());
                }
            }
            MirrorCastMessage::RecentApps(recent) => {
                let _ = self.apply_recent_apps_response(peer_id, &recent);
            }
            MirrorCastMessage::SimpleEvent(ev) => {
                if ev.event == 16 {
                    // 手机端主动发起投屏/应用流转/一碰传时先发送 `EVENT_PREPARE_ADVANCED_CONNECTION (16)`
                    // 并阻塞等待 `EVENT_PREPARE_ADVANCED_CONNECTION_RESPONSE (17, intValue = 1)`
                    //（`com.xiaomi.mirror.relay.C0667s0`、`y0.java:434-460`、`K.java:100-124`）。
                    let reason = match ev.value {
                        Some(proto_simple_event::Value::VUint32(v)) => v,
                        _ => 0,
                    };
                    info!(
                        peer = trace::anonymous(peer_id),
                        session_id = ev.session_id,
                        reason,
                        "收到投屏预备请求"
                    );
                    if reason == 1 {
                        return Ok(self.prepare_relay(peer_id, signaling_lease, ev.session_id));
                    }
                    replies.push(
                        MirrorCastMessage::SimpleEvent(
                            ProtoSimpleEvent::prepare_advanced_connection_response(
                                ev.session_id,
                                1,
                            ),
                        )
                        .encode(),
                    );
                    if reason == 2 {
                        // `REASON_PREPARE_ADVANCED_FOR_SCREEN_MIRROR = 2`（手机开启镜像）：
                        // 同步桌面端身份与分辨率并下发 `OPEN_MIRROR_SCREEN (4)`，触发手机拉起 RTSP `:7236` 与 `ON_CREATE`。
                        let effective_sid = if ev.session_id == 0 {
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(1)
                        } else {
                            ev.session_id
                        };
                        let open_mirror = MirrorCastMessage::ScreenAction(
                            ProtoScreenAction::open_mirror_screen(effective_sid, 0, 0, 0),
                        );
                        replies.extend(self.build_sink_bootstrap_frames());
                        replies.push(open_mirror.encode());
                    }
                } else if ev.event == 36 {
                    // `EVENT_WINDOW_CONTROL_BUTTONS_SHOW_MIRROR = 36`（手机窗口控制栏拉起镜像，`R2/d.java:217`）。
                    let effective_sid = if ev.session_id == 0 {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(1)
                    } else {
                        ev.session_id
                    };
                    info!(
                        peer=trace::anonymous(peer_id),
                        session_id = effective_sid,
                        "com.xiaomi.mirror:cast received EVENT_WINDOW_CONTROL_BUTTONS_SHOW_MIRROR; opening mirror"
                    );
                    replies.push(
                        MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
                            effective_sid,
                            0,
                            0,
                            0,
                        ))
                        .encode(),
                    );
                } else if let Some(signal) = ev.media_auth_signal(mac_display) {
                    info!(
                        peer = trace::anonymous(peer_id),
                        event = ev.event,
                        session_id = ev.session_id,
                        "com.xiaomi.mirror:cast received MiPlay mirrorCallKey"
                    );
                    let mut sessions = self.sessions.write().unwrap();
                    let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                        MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip: self.peer_ip(peer_id),
                            ..Default::default()
                        }
                    });
                    if entry.signaling_lease_key() != signaling_lease
                        || sender.is_some_and(|sender| !sender.is_open())
                    {
                        return Ok(replies);
                    }
                    match signal {
                        media_auth::MediaAuthSignal::Direct(key) => {
                            if ev.session_id == 0 && ev.event == 23 && signaling_lease.is_some() {
                                entry.record_channel_auth(key);
                            } else {
                                entry.record_session_auth(ev.session_id, key);
                            }
                        }
                        media_auth::MediaAuthSignal::PublicKey(key, encoding) => {
                            // 当前已知的公钥协商来自未分配屏幕标识的 mirrorCallKey，且须走认证租约。
                            if let Some(sender) =
                                sender.filter(|_| ev.event == 23 && ev.session_id == 0)
                            {
                                if entry.answer_channel_offer(key, encoding, sender)? {
                                    info!("投屏 P-256 公钥应答已入原信令租约，等待提交");
                                }
                            }
                        }
                    }
                } else if let Some(diagnostic) = ev.media_auth_diagnostics() {
                    debug!(
                        peer = trace::anonymous(peer_id),
                        event = ev.event,
                        session_id = ev.session_id,
                        value_kind = diagnostic.value_kind,
                        payload_len = diagnostic.payload_len,
                        field_names = %diagnostic.field_names,
                        key_bytes_len = ?diagnostic.key_bytes_len,
                        key_bytes_signed = ?diagnostic.key_bytes_signed,
                        parse_result = diagnostic.parse_result,
                        "投屏鉴权信令未解析"
                    );
                } else if ev.event == 32 {
                    if let Some(proto_simple_event::Value::VBool(phone_sound_on)) = ev.value {
                        let route_to_sink = !phone_sound_on;
                        let mut sessions = self.sessions.write().unwrap();
                        let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                            MirrorCastPeerSession {
                                peer_id: peer_id.to_string(),
                                peer_ip: self.peer_ip(peer_id),
                                ..Default::default()
                            }
                        });
                        entry.audio_to_sink = route_to_sink;
                        debug!(
                            peer_id,
                            route_to_sink,
                            "com.xiaomi.mirror:cast EVENT_PAD_SOUND_ON state updated"
                        );
                    }
                } else {
                    debug!(
                        peer_id,
                        event = ev.event,
                        "com.xiaomi.mirror:cast ProtoSimpleEvent received"
                    );
                }
            }
            MirrorCastMessage::VolumeValue(vol) => {
                let mut sessions = self.sessions.write().unwrap();
                let entry =
                    sessions
                        .entry(peer_id.to_string())
                        .or_insert_with(|| MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip: self.peer_ip(peer_id),
                            ..Default::default()
                        });
                entry.volume_value = Some(vol.value);
                debug!(
                    peer_id,
                    volume = vol.value,
                    "com.xiaomi.mirror:cast VolumeValue updated"
                );
            }
            MirrorCastMessage::AudioChannel(ch) => {
                debug!(
                    peer_id,
                    event_type = ch.event_type,
                    channel_type = ch.channel_type,
                    port = ch.port,
                    "com.xiaomi.mirror:cast AudioChannelEvent observed"
                );
            }
            MirrorCastMessage::Raw {
                msg_type: msg_type::CAPABILITIES,
                payload,
            } => {
                let caps = app_relay::Capabilities::decode(payload.as_slice())?;
                if !caps.is_handshake {
                    let mut sessions = self.sessions.write().unwrap();
                    let entry =
                        sessions
                            .entry(peer_id.into())
                            .or_insert_with(|| MirrorCastPeerSession {
                                peer_id: peer_id.into(),
                                peer_ip: self.peer_ip(peer_id),
                                ..Default::default()
                            });
                    if entry.signaling_lease_key() == signaling_lease
                        && entry.signaling_lease_is_live()
                    {
                        entry.relays.explicit_windows = caps
                            .capabilities
                            .values()
                            .any(|v| v.split(';').any(|flag| flag == "app_drag_drop"));
                        if entry.relays.explicit_windows
                            && entry.relays.window_auth.is_none()
                            && entry.used_offers.len() == 1
                            && entry.screens.is_empty()
                            && !entry.relays.has_pending_prepare()
                        {
                            if let PendingChannelAuth::Pending(auth) = &entry.pending_channel_auth {
                                entry.relays.window_auth = Some(auth.clone());
                            }
                        }
                        info!(
                            ?signaling_lease,
                            explicit_windows = entry.relays.explicit_windows,
                            "更新应用窗口能力"
                        );
                    }
                }
            }
            MirrorCastMessage::RequestAppScreen(request) => {
                info!(
                    screen_id = request.screen_id,
                    request_type = request.request_type,
                    source = request.screen_from,
                    "收到面向显示源的应用窗口请求，接收端不回送"
                );
            }
            MirrorCastMessage::ScreenAction(action) => {
                info!(
                    screen_id = action.screen_id,
                    session_id = action.session_id,
                    action = action.action,
                    "收到对端屏幕动作"
                );
            }
            other => {
                debug!(
                    peer_id,
                    msg_type = other.msg_type(),
                    "com.xiaomi.mirror:cast inbound message observed"
                );
            }
        }
        Ok(replies)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_screen_config(configuration: i32) -> ProtoScreenConfigurationChanged {
        ProtoScreenConfigurationChanged {
            session_id: 1001,
            screen_id: 0,
            configuration,
            port: 7236,
            width: 1080,
            height: 2400,
            real_width: 1080,
            real_height: 2400,
            app_id: "com.example.demo".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn screen_config_0_to_14_are_all_classified_as_known() {
        for code in 0..=14 {
            let kind = classify_screen_config(code);
            assert!(
                !matches!(kind, ScreenConfigKind::Unknown(_)),
                "screen_config {code} 应归类为已知协议事件"
            );
        }
        assert_eq!(
            classify_screen_config(screen_config::ON_CREATE),
            ScreenConfigKind::Create
        );
        assert_eq!(
            classify_screen_config(screen_config::SIZE_CHANGED),
            ScreenConfigKind::Resize
        );
        assert_eq!(
            classify_screen_config(screen_config::FULL_SCREEN_CHANGED),
            ScreenConfigKind::Resize
        );
        assert_eq!(
            classify_screen_config(screen_config::ON_HIDE),
            ScreenConfigKind::Hide
        );
        assert_eq!(
            classify_screen_config(screen_config::PREPARE_CHECK),
            ScreenConfigKind::PrepareCheck
        );
        for code in [
            screen_config::SUPPORT_SCREEN_MAX_WARNING,
            screen_config::SUBSCREEN_ALREADY_OPEN,
            screen_config::OPEN_ERROR_APP_UNINSTALL,
        ] {
            assert_eq!(classify_screen_config(code), ScreenConfigKind::OpenRejected);
        }
        for code in [
            screen_config::SUPPORT_SWITCH_TASK_TO_NEW_SCREEN,
            screen_config::BACK_PRESS_WARNING,
            screen_config::ON_FOCUS,
            screen_config::UPDATE_SCREEN_APP,
            screen_config::UPDATE_SCREENSHOT,
            screen_config::UPDATE_SUBSCREEN_APPS,
            screen_config::SUBSCREEN_OVERLAY_WARNING,
        ] {
            assert!(matches!(
                classify_screen_config(code),
                ScreenConfigKind::BenignRuntimeEvent(_)
            ));
        }
    }

    #[test]
    fn screen_config_outside_0_to_14_classified_as_unknown() {
        for code in [-1, 15, 16, 99, i32::MAX] {
            assert_eq!(
                classify_screen_config(code),
                ScreenConfigKind::Unknown(code)
            );
        }
    }

    #[test]
    fn dispatch_benign_runtime_and_unknown_configs_preserve_active_screen() {
        let service = MirrorCastChannelService::new("DEV_TEST_01", "Test Sink");
        let peer = "PEER_TEST_01";

        let create_replies = service
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(sample_screen_config(
                    screen_config::ON_CREATE,
                ))),
            )
            .unwrap();
        assert_eq!(create_replies.len(), 1);
        assert!(service.screen_config(peer, 0).is_some());

        for code in [
            screen_config::SUPPORT_SWITCH_TASK_TO_NEW_SCREEN,
            screen_config::BACK_PRESS_WARNING,
            screen_config::ON_FOCUS,
            screen_config::UPDATE_SCREEN_APP,
            screen_config::UPDATE_SCREENSHOT,
            screen_config::UPDATE_SUBSCREEN_APPS,
            screen_config::SUBSCREEN_OVERLAY_WARNING,
            15,
            99,
        ] {
            let replies = service
                .handle_message(
                    peer,
                    MirrorCastMessage::ScreenConfigurationChanged(Box::new(sample_screen_config(
                        code,
                    ))),
                )
                .unwrap();
            assert!(replies.is_empty());
        }

        let active = service.screen_config(peer, 0).unwrap();
        assert_eq!(active.session_id, 1001);
        assert_eq!(active.width, 1080);
        assert_eq!(active.height, 2400);
    }

    #[test]
    fn dispatch_hide_and_uninstall_error_clean_up_matching_screen() {
        let service = MirrorCastChannelService::new("DEV_TEST_02", "Test Sink");
        let peer = "PEER_TEST_02";
        let closed_screens = Arc::new(Mutex::new(Vec::<(u32, u64)>::new()));
        let closed_capture = Arc::clone(&closed_screens);
        service.set_screen_closed_callback(Arc::new(move |key| {
            closed_capture
                .lock()
                .unwrap()
                .push((key.screen_id, key.session_id));
        }));

        // 先创建主屏，验证 ON_HIDE 正常清理并触发关闭回调。
        service
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(sample_screen_config(
                    screen_config::ON_CREATE,
                ))),
            )
            .unwrap();
        assert!(service.screen_config(peer, 0).is_some());

        // SUBSCREEN_ALREADY_OPEN 不应误关闭已有健康屏幕。
        service
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(sample_screen_config(
                    screen_config::SUBSCREEN_ALREADY_OPEN,
                ))),
            )
            .unwrap();
        assert!(service.screen_config(peer, 0).is_some());

        service
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(sample_screen_config(
                    screen_config::ON_HIDE,
                ))),
            )
            .unwrap();
        assert!(service.screen_config(peer, 0).is_none());

        // 验证 OPEN_ERROR_APP_UNINSTALL 能清理残留的匹配子屏条目。
        let mut sub_create = sample_screen_config(screen_config::ON_CREATE);
        sub_create.screen_id = 1;
        sub_create.session_id = 2002;
        service
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(sub_create)),
            )
            .unwrap();
        assert!(service.screen_config(peer, 1).is_some());

        let mut sub_err = sample_screen_config(screen_config::OPEN_ERROR_APP_UNINSTALL);
        sub_err.screen_id = 1;
        sub_err.session_id = 2002;
        service
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(sub_err)),
            )
            .unwrap();
        assert!(service.screen_config(peer, 1).is_none());

        let closed = closed_screens.lock().unwrap().clone();
        assert_eq!(closed, vec![(0, 1001), (1, 2002)]);
    }
}
