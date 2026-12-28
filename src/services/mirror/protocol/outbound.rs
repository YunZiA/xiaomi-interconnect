//! 出站命令、定向队列与最近应用查询。

use super::*;

impl MirrorCastChannelService {
    /// 按下和抬起必须发往同一屏幕。声音事件没有屏幕字段，仅允许主屏改变手机的发声端。
    pub(crate) fn control_screen(
        &self,
        key: &MirrorScreenKey,
        port: u16,
        control: ScreenControl,
    ) -> Option<()> {
        let mut sessions = self.sessions.write().ok()?;
        let peer = sessions.get_mut(&key.peer_id)?;
        let cfg = peer.screens.get(&key.screen_id)?;
        if !key.matches(cfg) || cfg.rtsp_port != port
            || peer.signaling_lease_key() != key.signaling_lease || !peer.signaling_lease_is_live()
        {
            return None;
        }
        let frames = match control {
            ScreenControl::Navigate(command_type) => [true, false].map(|down| {
                MirrorCastMessage::Command(ProtoCommand {
                    screen_id: key.screen_id, command_type, down,
                }).encode()
            }).into_iter().collect::<Vec<_>>(),
            ScreenControl::Audio(enabled) if key.screen_id == 0 => vec![
                MirrorCastMessage::SimpleEvent(
                    ProtoSimpleEvent::pad_sound_routing(key.session_id, enabled)
                ).encode()
            ],
            ScreenControl::Audio(_) | ScreenControl::RequestIdr => return Some(()),
        };
        if let Some(sender) = peer.signaling_sender() {
            for frame in frames {
                sender.send_lease_bound(frame).ok()?;
            }
        } else {
            if let ScreenControl::Audio(enabled) = control {
                peer.audio_to_sink = enabled;
            }
            // 无租约的本地分发沿用定向队列，先释放会话锁以保持队列锁顺序。
            drop(sessions);
            self.outbound_by_peer.with(|by_peer| {
                by_peer.entry(key.peer_id.clone()).or_default().extend(frames);
            });
            return Some(());
        }
        if let ScreenControl::Audio(enabled) = control {
            peer.audio_to_sink = enabled;
        }
        Some(())
    }

    /// 窗口输入不能在租约替换时迁移。已撤销的屏幕不回退到设备级队列。
    pub(crate) fn send_screen_input(
        &self,
        key: &MirrorScreenKey,
        message: MirrorCastMessage,
    ) -> Option<interconnect_core::sdk::DeliveryReceipt> {
        let sessions = self.sessions.read().ok()?;
        let session = sessions.get(&key.peer_id)?;
        if !session
            .screens
            .get(&key.screen_id)
            .is_some_and(|cfg| key.matches(cfg))
        {
            return None;
        }
        session
            .signaling_sender()?
            .send_lease_bound(message.encode())
            .inspect_err(|_| tracing::debug!(screen_id = key.screen_id, "投屏输入未进入原信令租约"))
            .ok()
    }

    /// 将 `MirrorCastMessage` 入队到通用出站队列。
    pub fn queue_message(&self, message: &MirrorCastMessage) -> Vec<u8> {
        let encoded = message.encode();
        self.outbound.with(|q| q.push_back(encoded.clone()));
        encoded
    }

    /// 通过 `com.xiaomi.mirror:cast` 发送 `ProtocolV1.TYPE_REMOTE_BROADCAST (38)`，
    /// 以手机端 `SYSTEM_UID (1000)` 唤醒 `com.milink.service/com.xiaomi.dist.file.service.SystemSettingReceiver`
    /// 并启用 `NotifyService`。
    pub fn queue_enable_dist_file_broadcast(&self) {
        #[derive(Clone, PartialEq, Message)]
        struct ProtoAndroidComponentName {
            #[prost(string, tag = "1")]
            package_name: String,
            #[prost(string, tag = "2")]
            class_name: String,
        }
        #[derive(Clone, PartialEq, Message)]
        struct ProtoAndroidIntent {
            #[prost(string, tag = "1")]
            action: String,
            #[prost(string, tag = "5")]
            package_name: String,
            #[prost(message, optional, tag = "6")]
            component: Option<ProtoAndroidComponentName>,
        }
        #[derive(Clone, PartialEq, Message)]
        struct ProtoRemoteBroadcast {
            #[prost(string, tag = "1")]
            sender: String,
            #[prost(message, optional, tag = "2")]
            intent: Option<ProtoAndroidIntent>,
        }
        let pb = ProtoRemoteBroadcast {
            sender: "com.milink.service".to_string(),
            intent: Some(ProtoAndroidIntent {
                action: "com.milink.service.connectivity.SHARE_FILE_STATE_CHANGED_ON".to_string(),
                package_name: "com.milink.service".to_string(),
                component: Some(ProtoAndroidComponentName {
                    package_name: "com.milink.service".to_string(),
                    class_name: "com.xiaomi.dist.file.service.SystemSettingReceiver".to_string(),
                }),
            }),
        };
        let _ = self.queue_message(&MirrorCastMessage::Raw {
            msg_type: 38,
            payload: pb.encode_to_vec(),
        });
    }

    /// 将 `MirrorCastMessage` 入队到指定设备（`peer_id` 或对端 IP）的专属出站队列。
    pub fn queue_message_for(&self, target: &str, message: &MirrorCastMessage) -> Vec<u8> {
        let trimmed = Self::strip_port(target);
        if trimmed.is_empty() {
            return self.queue_message(message);
        }
        let encoded = message.encode();
        let target_key = self
            .canonical_peer_for_target(trimmed)
            .unwrap_or_else(|| trimmed.to_string());
        self.outbound_by_peer.with(|by_peer| {
            by_peer
                .entry(target_key)
                .or_default()
                .push_back(encoded.clone());
        });
        encoded
    }

    /// 入队实时指针拖拽产生的单指 `ACTION_MOVE (2)` 事件；若目标设备出站队列末尾仍滞留有尚未发出的
    /// 同屏同指 `ACTION_MOVE` 帧，则直接覆盖为最新坐标，避免传输抖动时积压过期拖拽轨迹导致跟手延迟。
    pub fn queue_coalesced_finger_move_for(
        &self,
        target: &str,
        screen_id: u32,
        x: i32,
        y: i32,
        pointer_id: i32,
    ) -> Vec<u8> {
        let msg = MirrorCastMessage::Finger(ProtoFinger {
            session_id: 0,
            screen_id,
            action: 2,
            coords: vec![FingerCoord { x, y, pointer_id }],
            x_precision: 1.0,
            y_precision: 1.0,
            pointer_count: 1,
        });
        let encoded = msg.encode();
        let can_replace = |prev: &[u8]| -> bool {
            prev.first() == Some(&msg_type::FINGER)
                && matches!(
                    MirrorCastMessage::decode(prev),
                    Ok(MirrorCastMessage::Finger(ref f))
                        if f.action == 2
                            && f.screen_id == screen_id
                            && f.coords.len() == 1
                            && f.coords[0].pointer_id == pointer_id
                )
        };
        let trimmed = Self::strip_port(target);
        if trimmed.is_empty() {
            self.outbound.with(|q| {
                if let Some(last) = q.back_mut() {
                    if can_replace(last) {
                        *last = encoded.clone();
                        return;
                    }
                }
                q.push_back(encoded.clone());
            });
            return encoded;
        }
        let target_key = self
            .canonical_peer_for_target(trimmed)
            .unwrap_or_else(|| trimmed.to_string());
        self.outbound_by_peer.with(|by_peer| {
            let q = by_peer.entry(target_key).or_default();
            if let Some(last) = q.back_mut() {
                if can_replace(last) {
                    *last = encoded.clone();
                    return;
                }
            }
            q.push_back(encoded.clone());
        });
        encoded
    }

    /// 仅取出指定设备的定向帧；全局消息由宿主按已注册通道广播。
    pub fn drain_targeted_outbound_for(&self, peer_id: &str) -> Vec<Vec<u8>> {
        let keys = self.candidate_keys_for(peer_id);
        let mut out = Vec::new();
        if !keys.is_empty() {
            self.outbound_by_peer.with(|by_peer| {
                let matched_map_keys: Vec<String> = by_peer
                    .keys()
                    .filter(|map_k| {
                        keys.iter().any(|k| {
                            map_k.eq_ignore_ascii_case(k)
                                || crate::continuity::netbus::peer::canonical_peer_key(map_k)
                                    == crate::continuity::netbus::peer::canonical_peer_key(k)
                        })
                    })
                    .cloned()
                    .collect();
                for mk in matched_map_keys {
                    if let Some(mut q) = by_peer.remove(&mk) {
                        out.extend(q.drain(..));
                    }
                }
            });
        }
        out
    }

    pub fn drain_broadcast_outbound(&self) -> Vec<Vec<u8>> {
        self.outbound.with(|q| q.drain(..).collect())
    }

    pub(crate) fn requeue_broadcast_outbound(&self, packets: Vec<Vec<u8>>) {
        self.outbound.with(|queue| {
            for packet in packets.into_iter().rev() {
                queue.push_front(packet);
            }
        });
    }

    pub(crate) fn requeue_targeted_outbound_for(&self, peer_id: &str, packets: Vec<Vec<u8>>) {
        if packets.is_empty() {
            return;
        }
        let peer = self
            .canonical_peer_for_target(peer_id)
            .unwrap_or_else(|| crate::continuity::netbus::peer::canonical_peer_key(peer_id));
        self.outbound_by_peer.with(|queues| {
            let queue = queues.entry(peer).or_default();
            for packet in packets.into_iter().rev() {
                queue.push_front(packet);
            }
        });
    }

    /// 兼容未接入宿主邮箱的通道，只有无多设备歧义时才消费全局消息。
    pub fn drain_outbound_for(&self, peer_id: &str) -> Vec<Vec<u8>> {
        let mut out = self.drain_targeted_outbound_for(peer_id);
        let keys = self.candidate_keys_for(peer_id);
        let single_or_empty = self
            .sessions
            .read()
            .map(|sessions| sessions.len() <= 1)
            .unwrap_or(true)
            || keys.is_empty();
        if single_or_empty {
            out.extend(self.drain_broadcast_outbound());
        }
        out
    }

    /// 取出全部待发送的 `MessageConvert` 帧（供单会话或测试使用）。
    pub fn drain_outbound(&self) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = self.outbound.with(|q| q.drain(..).collect());
        self.outbound_by_peer.with(|by_peer| {
            for (_, mut q) in by_peer.drain() {
                out.extend(q.drain(..));
            }
        });
        out
    }

    /// 构造并入队 `com.xiaomi.mirror:cast` 连接建立时的两条初始化消息（对应 Mac `LiveScreenConnectionSession.connected(to:)`）：
    /// 1. `ProtoScreenAction` (`openMirrorScrren`: `session_id = now_ms`, `action = OPEN_MIRROR_SCREEN(4)`)
    /// 2. `ProtoTrust` (`queryPhoneAuthStatus`: `statusAction { authFeatures: [1] }`)
    pub fn queue_initiate_mirror(&self, session_id: u64) -> Vec<Vec<u8>> {
        let effective_session_id = if session_id <= 1 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1)
        } else {
            session_id
        };
        let open_mirror = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
            effective_session_id,
            0,
            0,
            0,
        ));
        let trust_query = MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status());
        let frames = vec![open_mirror.encode(), trust_query.encode()];
        self.outbound.with(|q| {
            for f in &frames {
                q.push_back(f.clone());
            }
        });
        frames
    }

    /// 入队 `ProtoRecentApps` 查询请求（`type = 72`，`action = 1`），对应 `-[HCRecentApps queryRecentAppsWithDevice:]`。
    pub fn queue_query_recent_apps(&self) -> Vec<u8> {
        self.queue_message(&MirrorCastMessage::RecentApps(ProtoRecentApps::request()))
    }

    /// 向指定设备入队 `ProtoRecentApps` 查询请求。
    pub fn queue_query_recent_apps_for(&self, target: &str) -> Vec<u8> {
        self.queue_message_for(
            target,
            &MirrorCastMessage::RecentApps(ProtoRecentApps::request()),
        )
    }

    /// 编码打开手机最近应用的 `ProtoRequestAppScreen`（`msg_type = 62`）请求帧，供独立发送或入队复用。
    pub fn encode_open_recent_app(&self, package_name: &str, support_screen_from: bool) -> Vec<u8> {
        MirrorCastMessage::RequestAppScreen(ProtoRequestAppScreen::open_recent_app(
            package_name,
            support_screen_from,
        ))
        .encode()
    }

    /// 入队 `ProtoRequestAppScreen` 请求，在桌面独立副屏窗口中拉起指定手机应用。
    pub fn queue_open_recent_app(&self, package_name: &str, support_screen_from: bool) -> Vec<u8> {
        let msg = MirrorCastMessage::RequestAppScreen(ProtoRequestAppScreen::open_recent_app(
            package_name,
            support_screen_from,
        ));
        self.queue_message(&msg)
    }

    /// 向指定设备入队 `ProtoRequestAppScreen` 请求。
    pub fn queue_open_recent_app_for(
        &self,
        target: &str,
        package_name: &str,
        support_screen_from: bool,
    ) -> Vec<u8> {
        let msg = MirrorCastMessage::RequestAppScreen(ProtoRequestAppScreen::open_recent_app(
            package_name,
            support_screen_from,
        ));
        self.queue_message_for(target, &msg)
    }
    /// 返回指定对端 `peer_id` 最近一次缓存的手机最近应用列表；忽略大小写匹配，若 `peer_id` 为空则返回首个非空会话结果。
    pub fn recent_apps(&self, peer_id: &str) -> Vec<RecentAppEntry> {
        let Ok(sessions) = self.sessions.read() else {
            return Vec::new();
        };
        if let Some(s) = sessions.get(peer_id) {
            return s.recent_apps.clone();
        }
        if !peer_id.is_empty() {
            if let Some((_, s)) = sessions
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(peer_id))
            {
                return s.recent_apps.clone();
            }
        }
        sessions
            .values()
            .find(|s| !s.recent_apps.is_empty())
            .map(|s| s.recent_apps.clone())
            .unwrap_or_default()
    }

    /// 返回所有会话缓存的 `(peer_id, RecentAppEntry)` 列表，供 UI 快照聚合展示。
    pub fn all_recent_apps(&self) -> Vec<(String, RecentAppEntry)> {
        let Ok(sessions) = self.sessions.read() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (peer_id, session) in sessions.iter() {
            for app in &session.recent_apps {
                out.push((peer_id.clone(), app.clone()));
            }
        }
        out
    }
}
