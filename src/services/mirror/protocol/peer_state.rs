//! 对端屏幕配置、会话快照与回调契约。

use super::*;

/// 手机针对单个 screen_id 上报的显示配置（P0.java / SinkView.java）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorScreenDisplayConfig {
    pub session_id: u64,
    pub screen_id: u32,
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
    #[serde(default)]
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
    pub capabilities: HashMap<String, String>,
    pub screens: HashMap<u32, MirrorScreenDisplayConfig>,
    pub recent_apps: Vec<RecentAppEntry>,
    #[serde(default)]
    pub miplay_auth_params: Option<MiPlayCallKey>,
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
            capabilities: HashMap::new(),
            screens: HashMap::new(),
            recent_apps: Vec::new(),
            miplay_auth_params: None,
            audio_to_sink: true,
            volume_value: None,
        }
    }
}

/// 收到 ON_CREATE / MirrorPort 上报的 RTSP 端点时调用。
pub type MirrorScreenReadyCallback =
    Arc<dyn Fn(&str, &MirrorScreenDisplayConfig, Option<&str>) -> Result<()> + Send + Sync>;

/// 屏幕尺寸或方向变化时调用。
pub type MirrorScreenResizeCallback = Arc<dyn Fn(&str, &MirrorScreenDisplayConfig) + Send + Sync>;

/// 收到 ON_HIDE 或关闭事件时调用。
pub type MirrorScreenClosedCallback = Arc<dyn Fn(&str, u32) + Send + Sync>;
