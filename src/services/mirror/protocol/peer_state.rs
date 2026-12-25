//! 对端屏幕配置、会话快照与回调契约。

use super::media_auth::{answer_public_offer, PublicKeyEncoding, SignaledMediaAuth};
use super::*;

/// 手机针对单个 screen_id 上报的显示配置（P0.java / SinkView.java）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorScreenDisplayConfig {
    /// 消息 62 创建的应用屏幕可能没有会话编号，此时线路值为 0，仍以实际 screen_id 区分。
    pub session_id: u64,
    pub screen_id: u32,
    /// 仅在本次认证通道上确认过无编号应用窗口的归属后置位。
    #[serde(skip)]
    pub(super) uses_window_auth: bool,
    /// 标识该非零 `screen_id` 子屏是否已关联当前存活认证信令租约上本端已提交的
    /// `RequestAppScreen` 或应用流转 `app_relay` 请求；未经请求擅自下发的陌生子屏保持 `false`。
    #[serde(skip)]
    pub(crate) authorized_app_relay: bool,
    /// 本机认证信令租约标识，仅用于关联异步显示工作，不属于线路或持久化字段。
    #[serde(skip)]
    pub(crate) signaling_lease: Option<interconnect_core::sdk::ChannelLeaseKey>,
    pub rtsp_port: u16,
    pub width: u32,
    pub height: u32,
    pub real_width: u32,
    pub real_height: u32,
    pub is_landscape: bool,
    pub is_flip_fold: bool,
    pub full_screen: bool,
    pub app_id: String,
    pub app_name: String,
    pub rounded_corner_radius: Option<ScreenCornerRect>,
    /// 私有媒体凭据仅交给同一操作，不能出现在设备会话快照中。
    #[serde(skip)]
    pub miplay_auth_params: Option<MiPlayCallKey>,
}

impl MirrorScreenDisplayConfig {
    /// 反向触控、鼠标坐标转换使用的有效参考像素尺寸。
    pub fn effective_dimensions(&self) -> (u32, u32) {
        let w = if self.width > 0 {
            self.width
        } else if self.real_width > 0 {
            self.real_width
        } else {
            1080
        };
        let h = if self.height > 0 {
            self.height
        } else if self.real_height > 0 {
            self.real_height
        } else {
            2400
        };
        if self.is_landscape && w < h {
            (h, w)
        } else {
            (w, h)
        }
    }

    pub fn aspect_ratio(&self) -> f32 {
        let (w, h) = self.effective_dimensions();
        if h == 0 {
            0.0
        } else {
            w as f32 / h as f32
        }
    }

    /// 将设备上报的四角物理圆角半径（`rounded_corner_radius`）按当前投屏显示区尺寸 `(video_w, video_h)`
    /// 等比缩放为窗口像素下的 `[top_left, top_right, bottom_left, bottom_right]`。
    ///
    /// 若设备未上报圆角或四角均为 `0`，返回 `None`（由渲染层回退至默认比例估算值）。
    pub fn scaled_corner_radii(&self, video_w: f32, video_h: f32) -> Option<[f32; 4]> {
        let rc = self.rounded_corner_radius?;
        if rc.top_left == 0 && rc.top_right == 0 && rc.bottom_left == 0 && rc.bottom_right == 0 {
            return None;
        }
        let (ew, eh) = self.effective_dimensions();
        let ref_short = ew.min(eh).max(1) as f32;
        let vw = video_w.max(1.0);
        let vh = video_h.max(1.0);
        let video_short = vw.min(vh);
        let scale = video_short / ref_short;
        let max_r = video_short * 0.5;

        // 若视频流实际横竖屏方向与配置记录的方向不一致（例如旋转视频帧先于 `SIZE_CHANGED` 到达），
        // 按逆时针 90°（Android `ROTATION_90`）同步旋转四角归属。
        let video_is_landscape = vw > vh;
        let cfg_is_landscape = ew > eh;
        let (tl, tr, bl, br) = if video_is_landscape != cfg_is_landscape {
            (rc.top_right, rc.bottom_right, rc.top_left, rc.bottom_left)
        } else {
            (rc.top_left, rc.top_right, rc.bottom_left, rc.bottom_right)
        };

        Some([
            (tl as f32 * scale).clamp(0.0, max_r),
            (tr as f32 * scale).clamp(0.0, max_r),
            (bl as f32 * scale).clamp(0.0, max_r),
            (br as f32 * scale).clamp(0.0, max_r),
        ])
    }
}

fn default_audio_to_sink_true() -> bool {
    true
}

/// 每台对端设备的 mirror:cast 会话快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorCastPeerSession {
    pub peer_id: String,
    pub peer_ip: Option<String>,
    pub device_name: String,
    pub product_name: String,
    pub market_name: String,
    pub os_version_name: String,
    pub app_version: u32,
    /// 只来自当前认证信令握手，资源端口本身不能证明手机允许目录查询。
    #[serde(default)]
    pub file_server: FileServerAdvertisement,
    pub capabilities: HashMap<String, String>,
    pub screens: HashMap<u32, MirrorScreenDisplayConfig>,
    #[serde(skip)]
    pub(super) relays: app_relay::RelayBook,
    pub recent_apps: Vec<RecentAppEntry>,
    /// 屏幕会话自己的信令凭据，不按设备全局复用，也不作为宿主状态快照字段导出。
    #[serde(skip)]
    pub(super) auth_by_session: HashMap<u64, SignaledMediaAuth>,
    /// 鉴权事件尚未分配屏幕会话时，只在当前认证信令租约内保留一次待关联材料。
    #[serde(skip)]
    pub(super) pending_channel_auth: PendingChannelAuth,
    /// 当前租约内已用的公开要约指纹，避免重传被下一次建屏消费。
    #[serde(skip)]
    pub(super) used_offers: Vec<[u8; 32]>,
    #[serde(skip)]
    pub(super) signaling_lease: Option<SignalingLease>,
    /// 仅记录当前逻辑线路已退出且不再被任何屏幕引用的非零会话标识。
    #[serde(skip)]
    pub(super) retired_sessions: VecDeque<u64>,
    /// 最近处理的官方 `StatusEvent` 会话号，避免同一鉴权响应重复触发验证动作。
    #[serde(skip)]
    pub(super) last_trust_status_session: Option<u64>,
    /// 当前锁屏周期是否已发送 `VerifyAction`，收到未锁屏状态或重置信令租约时复位。
    #[serde(skip)]
    pub(super) trust_verify_pending_for_lock: bool,
    /// 当前是否将镜像音频流转到电脑端播放（`true` = 电脑发声，`false` = 手机扬声器发声）。
    #[serde(default = "default_audio_to_sink_true")]
    pub audio_to_sink: bool,
    /// 手机端最近一次通过 `VOLUME_VALUE (59)` 同步的媒体音量。
    #[serde(default)]
    pub volume_value: Option<i32>,
}

impl Default for MirrorCastPeerSession {
    fn default() -> Self {
        Self {
            peer_id: String::new(),
            peer_ip: None,
            device_name: String::new(),
            product_name: String::new(),
            market_name: String::new(),
            os_version_name: String::new(),
            app_version: 0,
            file_server: FileServerAdvertisement::default(),
            capabilities: HashMap::new(),
            screens: HashMap::new(),
            relays: Default::default(),
            recent_apps: Vec::new(),
            auth_by_session: HashMap::new(),
            pending_channel_auth: PendingChannelAuth::default(),
            used_offers: Vec::new(),
            signaling_lease: None,
            retired_sessions: VecDeque::new(),
            last_trust_status_session: None,
            trust_verify_pending_for_lock: false,
            audio_to_sink: true,
            volume_value: None,
        }
    }
}

#[derive(Clone, Default)]
pub(super) enum PendingChannelAuth {
    #[default]
    Empty,
    Pending(SignaledMediaAuth),
    /// 同一待关联阶段出现不同材料时，无法确定归属，必须等待明确的会话鉴权。
    Ambiguous,
    /// 本轮材料已消费。只有未见过的公钥且新目标唯一时，才可进入下一轮。
    Consumed,
}

impl std::fmt::Debug for PendingChannelAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "Empty",
            Self::Pending(_) => "Pending(..)",
            Self::Ambiguous => "Ambiguous",
            Self::Consumed => "Consumed",
        })
    }
}

#[derive(Clone)]
pub(super) struct SignalingLease(interconnect_core::sdk::ChannelSender);

impl std::fmt::Debug for SignalingLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0.lease_id(), f)
    }
}

impl MirrorCastPeerSession {
    pub(super) fn signaling_sender(&self) -> Option<&interconnect_core::sdk::ChannelSender> {
        self.signaling_lease.as_ref().map(|lease| &lease.0)
    }

    pub(super) fn discard_unassigned_auth(&mut self) {
        if let PendingChannelAuth::Pending(auth) = &self.pending_channel_auth {
            auth.cancel_queued_reply();
        }
        self.pending_channel_auth = PendingChannelAuth::Consumed;
    }

    pub(super) fn signaling_lease_key(&self) -> Option<interconnect_core::sdk::ChannelLeaseKey> {
        self.signaling_lease
            .as_ref()
            .map(|lease| lease.0.lease_id().key())
    }

    pub(super) fn signaling_lease_is_live(&self) -> bool {
        self.signaling_lease
            .as_ref()
            .is_none_or(|lease| lease.0.is_open())
    }

    pub(super) fn bind_signaling_lease(
        &mut self,
        sender: &interconnect_core::sdk::ChannelSender,
    ) -> bool {
        if !sender.is_open() {
            return false;
        }
        if self.signaling_lease_key() == Some(sender.lease_id().key()) {
            return true;
        }
        // 两种介质可能短暂同时存活；新消息不能抢占尚未关闭的认证信令所有者。
        if self
            .signaling_lease
            .as_ref()
            .is_some_and(|lease| lease.0.is_open())
        {
            return false;
        }
        self.reset_signaling_lease(Some(sender.clone()));
        true
    }

    pub(super) fn reset_signaling_lease(
        &mut self,
        sender: Option<interconnect_core::sdk::ChannelSender>,
    ) {
        self.cancel_queued_auth_replies();
        self.signaling_lease = sender.map(SignalingLease);
        self.file_server = FileServerAdvertisement::default();
        self.pending_channel_auth = PendingChannelAuth::Empty;
        self.auth_by_session.clear();
        self.used_offers.clear();
        self.retired_sessions.clear();
        self.last_trust_status_session = None;
        self.trust_verify_pending_for_lock = false;
        self.screens.clear();
        self.relays = Default::default();
    }

    pub(super) fn cancel_queued_auth_replies(&self) {
        if let PendingChannelAuth::Pending(auth) = &self.pending_channel_auth {
            auth.cancel_queued_reply();
        }
        for auth in self.auth_by_session.values() {
            auth.cancel_queued_reply();
        }
    }

    /// MirrorOS3 的 Display.A0 可按显示发送事件 23。WLAN 也可能在首个预备事件前完成交换。
    pub(super) fn answer_channel_offer(
        &mut self,
        offer: p256::PublicKey,
        encoding: PublicKeyEncoding,
        sender: &interconnect_core::sdk::ChannelSender,
    ) -> Result<bool> {
        if self.signaling_lease_key() != Some(sender.lease_id().key()) || !sender.is_open() {
            return Ok(false);
        }
        use sha2::{Digest, Sha256};
        let fingerprint: [u8; 32] = Sha256::digest(offer.to_sec1_bytes()).into();
        if self.used_offers.contains(&fingerprint) || self.used_offers.len() >= 256 {
            return Ok(false);
        }
        let preparing = self.relays.unique()
            && self
                .screens
                .values()
                .all(|s| s.uses_window_auth || self.auth_by_session.contains_key(&s.session_id));
        let late = self.unkeyed_display_session().is_some() && !self.relays.has_pending_prepare();
        if matches!(self.pending_channel_auth, PendingChannelAuth::Consumed) && (preparing || late)
        {
            self.pending_channel_auth = PendingChannelAuth::Empty;
        }
        match &self.pending_channel_auth {
            PendingChannelAuth::Empty => {}
            PendingChannelAuth::Pending(auth) => {
                if !auth
                    .exchange
                    .as_ref()
                    .is_some_and(|(prior, _)| prior == &offer)
                {
                    auth.cancel_queued_reply();
                    self.pending_channel_auth = PendingChannelAuth::Ambiguous;
                    self.relays.window_auth = None;
                }
                return Ok(false);
            }
            PendingChannelAuth::Ambiguous | PendingChannelAuth::Consumed => return Ok(false),
        }
        if !preparing && !late && (!self.screens.is_empty() || self.relays.has_pending_prepare()) {
            return Ok(false);
        }

        let (public_reply, key) = answer_public_offer(&offer, encoding)?;
        let reply = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 0,
            event: 23,
            value: Some(proto_simple_event::Value::VStr(public_reply)),
        })
        .encode();
        let receipt = sender
            .send_lease_bound(reply)
            .map_err(|_| anyhow::anyhow!("投屏公钥应答无法进入原信令租约"))?;
        self.used_offers.push(fingerprint);
        let auth = SignaledMediaAuth {
            key,
            exchange: Some((offer, receipt)),
        };
        if self.relays.explicit_windows && self.used_offers.len() == 1
            && self.screens.is_empty() && !self.relays.has_pending_prepare()
        {
            self.relays.window_auth = Some(auth.clone());
        }
        if preparing {
            self.pending_channel_auth = PendingChannelAuth::Pending(auth);
        } else {
            self.stage_channel_auth(auth);
        }
        Ok(true)
    }

    fn unkeyed_display_session(&self) -> Option<u64> {
        let mut sessions = self
            .screens
            .values()
            .filter(|screen| !screen.uses_window_auth)
            .map(|screen| screen.session_id)
            .filter(|id| !self.auth_by_session.contains_key(id));
        let session = sessions.next()?;
        sessions.next().is_none().then_some(session)
    }

    /// 仅由认证线路收到尚无屏幕会话标识的鉴权事件时调用；不能作为设备级默认密钥。
    pub(super) fn record_channel_auth(&mut self, key: MiPlayCallKey) {
        self.stage_channel_auth(SignaledMediaAuth {
            key,
            exchange: None,
        });
    }

    fn stage_channel_auth(&mut self, auth: SignaledMediaAuth) {
        if self.signaling_lease.is_none() {
            return;
        }
        if matches!(
            self.pending_channel_auth,
            PendingChannelAuth::Ambiguous | PendingChannelAuth::Consumed
        ) {
            return;
        }
        if self.screens.is_empty() {
            self.pending_channel_auth = match std::mem::take(&mut self.pending_channel_auth) {
                PendingChannelAuth::Empty => PendingChannelAuth::Pending(auth),
                PendingChannelAuth::Pending(previous)
                    if previous.exchange.is_none()
                        && auth.exchange.is_none()
                        && previous.key == auth.key =>
                {
                    PendingChannelAuth::Pending(previous)
                }
                PendingChannelAuth::Pending(previous) => {
                    previous.cancel_queued_reply();
                    auth.cancel_queued_reply();
                    PendingChannelAuth::Ambiguous
                }
                _ => PendingChannelAuth::Ambiguous,
            };
            return;
        }
        // 若显示先到，只允许同一租约内唯一的屏幕会话接收该材料。
        let Some(session) = self.unkeyed_display_session() else {
            return;
        };
        self.pending_channel_auth = PendingChannelAuth::Consumed;
        self.store_session_auth(session, auth);
    }

    /// 真实显示就绪事件提交时消费无标识的凭据，不能用它继续填充后一轮会话。
    pub(super) fn auth_for_new_display(
        &mut self,
        session_id: u64,
        relay: bool,
    ) -> Option<MiPlayCallKey> {
        if self.auth_by_session.contains_key(&session_id) {
            if relay {
                self.discard_unassigned_auth();
            }
            return self.auth_for_session(session_id);
        }
        if self.signaling_lease.is_none()
            || (!relay
                && (self.relays.has_pending_prepare()
                    || self
                        .screens
                        .values()
                        .any(|screen| screen.session_id != session_id)))
        {
            return None;
        }
        if let PendingChannelAuth::Pending(auth) = &self.pending_channel_auth {
            let auth = auth.clone();
            self.pending_channel_auth = PendingChannelAuth::Consumed;
            self.store_session_auth(session_id, auth);
            return self.auth_for_session(session_id);
        }
        None
    }

    pub(super) fn auth_for_session(&self, session_id: u64) -> Option<MiPlayCallKey> {
        self.auth_by_session
            .get(&session_id)?
            .ready_key(self.signaling_lease_key())
    }

    pub(super) fn record_session_auth(&mut self, session_id: u64, key: MiPlayCallKey) {
        // 已开始的公钥协商不能被晚到的直传材料覆盖。
        if self
            .auth_by_session
            .get(&session_id)
            .is_some_and(|auth| auth.exchange.is_some())
        {
            return;
        }
        self.store_session_auth(
            session_id,
            SignaledMediaAuth {
                key,
                exchange: None,
            },
        );
    }

    fn store_session_auth(&mut self, session_id: u64, auth: SignaledMediaAuth) {
        if self.retired_sessions.contains(&session_id) {
            auth.cancel_queued_reply();
            return;
        }
        // 鉴权信令可先于显示配置到达，但未对应显示的等待项必须有界。
        if !self.auth_by_session.contains_key(&session_id) && self.auth_by_session.len() >= 32 {
            self.auth_by_session.retain(|id, old| {
                let keep = self.screens.values().any(|screen| screen.session_id == *id);
                if !keep {
                    old.cancel_queued_reply();
                }
                keep
            });
        }
        if !self.auth_by_session.contains_key(&session_id) && self.auth_by_session.len() >= 32 {
            auth.cancel_queued_reply();
            return;
        }
        let ready = auth.ready_key(self.signaling_lease_key());
        for screen in self
            .screens
            .values_mut()
            .filter(|screen| !screen.uses_window_auth && screen.session_id == session_id)
        {
            screen.miplay_auth_params = ready.clone();
        }
        self.auth_by_session.insert(session_id, auth);
    }

    pub(super) fn forget_unused_session_auth(&mut self, session_id: u64) {
        if !self
            .screens
            .values()
            .any(|screen| screen.session_id == session_id)
        {
            if let Some(auth) = self.auth_by_session.remove(&session_id) {
                auth.cancel_queued_reply();
            }
            if !self.relays.waiting()
                && matches!(self.pending_channel_auth, PendingChannelAuth::Pending(_))
            {
                self.discard_unassigned_auth();
            }
            if session_id != 0 && !self.retired_sessions.contains(&session_id) {
                self.retired_sessions.push_back(session_id);
                if self.retired_sessions.len() > 64 {
                    self.retired_sessions.pop_front();
                }
            }
        }
    }
}

/// 收到 ON_CREATE / MirrorPort 上报的 RTSP 端点时调用。
pub type MirrorScreenReadyCallback =
    Arc<dyn Fn(&str, &MirrorScreenDisplayConfig, Option<&str>) -> Result<()> + Send + Sync>;

/// 屏幕尺寸或方向变化时调用。
pub type MirrorScreenResizeCallback = Arc<dyn Fn(&str, &MirrorScreenDisplayConfig) + Send + Sync>;

/// 收到 ON_HIDE 或关闭事件时调用。
pub type MirrorScreenClosedCallback = Arc<dyn Fn(&MirrorScreenKey) + Send + Sync>;
