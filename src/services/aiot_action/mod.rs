//! AIoT-spec-v3 动作服务端点（`urn:aiot-spec-v3:com.mi.phones:action:...`）。
//!
//! 对齐 `com.milink.server.aiaction.MirrorAiActionProvider`、
//! `com.xiaomi.miplay.mylibrary.aiaction.AuduioCastAiActionProvider` 与
//! `TeamUpgradeAiActionProvider`：
//! - 按请求 JSON 中的完整 URN（`type` 字段）分派动作。
//! - 响应携带 `{status, msg}`（及可选 `devices` 数组），封装在
//!   `{target_code, target_out}`（对应 `TARGET_CODE` / `TARGET_OUT`）结果结构中。
//! - 镜像动作桥接到 `services::mirror::session::CastSession`。
//! - 音频投射动作驱动 [`AudioCastReceiver`]（TCP PCM 接收端 + `PipeWireAudioSink` 播放钩子）。
//! - Linux 端对 `upgrade-pkg` / `check-pkgs` 返回 `UNSUPPORTED`。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::services::{service_mask, InterconnectService};

/// 动作调度支持的完整 URN 常量（对应请求中的 `type` 字段）。
pub mod urn {
    pub const START_MIRROR_CAST: &str =
        "urn:aiot-spec-v3:com.mi.phones:action:[com.milink.service/mirror-service/start-mirror-cast]:0:1.0";
    pub const STOP_MIRROR_CAST: &str =
        "urn:aiot-spec-v3:com.mi.phones:action:[com.milink.service/mirror-service/stop-mirror-cast]:0:1.0";
    pub const START_SCAN_MIRROR_DEVICE: &str =
        "urn:aiot-spec-v3:com.mi.phones:action:[com.milink.service/mirror-service/start-scan-mirror-device]:0:1.0";
    pub const START_AUDIO_CAST: &str =
        "urn:aiot-spec-v3:com.mi.phones:action:[com.milink.service/audiocast-service/start-audio-cast]:0:1.0";
    pub const STOP_AUDIO_CAST: &str =
        "urn:aiot-spec-v3:com.mi.phones:action:[com.milink.service/audiocast-service/stop-audio-cast]:0:1.0";
    pub const START_SCAN_AUDIO_DEVICE: &str =
        "urn:aiot-spec-v3:com.mi.phones:action:[com.milink.service/audiocast-service/start-scan-audio-device]:0:1.0";
    pub const UPGRADE_PKG: &str =
        "urn:aiot-spec-v3:com.mi.phones:action:[com.milink.service.upgrade/team-upgrade/upgrade-pkg]:0:1.0";
    pub const CHECK_PKGS: &str =
        "urn:aiot-spec-v3:com.mi.phones:action:[com.milink.service.upgrade/team-upgrade/check-pkgs]:0:1.0";
}

/// 请求/响应 JSON 字段名常量（对应 `AiConstants`、`AiConstants$Target` 与 `AiConstants$DeviceField`）。
pub mod field {
    pub const DEVICE_KEY: &str = "deviceKey";
    pub const DEVICE_KEY_DASHED: &str = "device-key";
    pub const STATUS: &str = "status";
    pub const MSG: &str = "msg";
    pub const DEVICES: &str = "devices";
}

/// 动作结果状态码（合并镜像 `aiaction.n` 与音频 `AiConstants.AudioStatus`，保留各自特有错误码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionStatus {
    pub code: i32,
    pub msg: &'static str,
}

pub mod status {
    use super::ActionStatus;
    pub const SUCCESS: ActionStatus = ActionStatus { code: 0, msg: "success" };
    pub const FAIL_STOP_MIRRORING: ActionStatus = ActionStatus { code: -1, msg: "当前不在投屏状态" };
    pub const FAIL_MIRROR_CONNECT: ActionStatus = ActionStatus { code: -2, msg: "镜像连接失败" };
    pub const FAIL_NO_DEVICES: ActionStatus = ActionStatus { code: -10, msg: "触发扫描后未发现到设备" };
    pub const FAIL_DEVICE_UNAVAILABLE: ActionStatus = ActionStatus { code: -12, msg: "投屏设备列表已过期" };
    // 音频投射专用错误码（对应 AiConstants.AudioStatus）。
    pub const FAIL_AUDIO_CONNECT: ActionStatus = ActionStatus { code: -5, msg: "音频投射失败" };
    pub const FAIL_STOP_AUDIO_CAST: ActionStatus = ActionStatus { code: -6, msg: "当前不在投射状态" };
    /// Linux 端能力声明扩展码：当前平台不支持该动作。
    pub const UNSUPPORTED: ActionStatus = ActionStatus { code: -98, msg: "action unsupported on this platform" };
}

/// 经由通道层传来的动作请求（JSON 编码载荷）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiActionRequest {
    /// 完整动作 URN（`type`）。
    #[serde(rename = "type")]
    pub action_type: String,
    #[serde(rename = "action_request_id")]
    pub request_id: String,
    #[serde(rename = "action_callback_uri")]
    pub callback_uri: String,
    /// 可选输入参数（`in` 字段，如 `{"deviceKey":...}`）。
    #[serde(rename = "in", default)]
    pub target_in: Option<serde_json::Value>,
}

/// `devices` 数组中上报的已发现投屏目标设备。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiActionDevice {
    #[serde(rename = "device-key")]
    pub device_key: String,
    #[serde(rename = "device-name")]
    pub device_name: String,
    #[serde(rename = "device-type")]
    pub device_type: String,
    #[serde(rename = "account-type")]
    pub account_type: i32,
}

/// 动作执行结果：异步回调 `target_code` 固定为 `0`（对齐 `MirrorAiActionProvider` /
/// `AuduioCastAiActionProvider`），`target_out` 为 `{status, msg[, devices]}` JSON 字符串。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiActionResult {
    #[serde(rename = "target_code")]
    pub target_code: i32,
    #[serde(rename = "target_out")]
    pub target_out: String,
    #[serde(rename = "target_response_id")]
    pub response_id: String,
}

impl AiActionResult {
}

/// 投屏会话桥接抽象（对接 `services::mirror::session`）。
/// 由运行时注入，使动作端点与投屏会话生命周期解耦。
pub trait MirrorCastBridge: Send + Sync {
    /// 当前是否处于投屏状态（对应 `MirrorCastManager.t().z()`）。
    fn is_casting(&self) -> bool;
    /// 向指定 `device_key` 发起镜像投屏。
    fn start_cast(&self, device_key: &str) -> Result<()>;
    /// 停止当前活跃的镜像投屏。
    fn stop_cast(&self) -> Result<()>;
    /// 启动投屏目标扫描。
    fn start_scan(&self) -> Result<()>;
    /// 返回最近一次扫描结果，用于回答 `start-scan-*` 回调。
    fn discovered_devices(&self) -> Vec<AiActionDevice>;
}

/// 音频投射接收端：监听 TCP 连接读取带长度前缀的 PCM 帧，并送入 PipeWire 播放钩子。
pub struct AudioCastReceiver {
    listen_port: u16,
    active: Arc<AtomicBool>,
    sink: Mutex<Option<Arc<crate::platform::audio_pipewire::PipeWireAudioSink>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// 每收到一段 PCM 分片时触发的附加回调（用于测试或 UI 电平表）。
    chunk_hook: Mutex<Option<Arc<dyn Fn(&[u8]) + Send + Sync>>>,
}

impl AudioCastReceiver {
    pub fn new(listen_port: u16) -> Self {
        Self {
            listen_port,
            active: Arc::new(AtomicBool::new(false)),
            sink: Mutex::new(None),
            task: Mutex::new(None),
            chunk_hook: Mutex::new(None),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

#[cfg(target_os = "linux")]
    pub fn port(&self) -> u16 {
        self.listen_port
    }

    /// 绑定 TCP 监听端口并启动接收循环，返回实际监听端口。
    pub async fn start(&self) -> Result<u16> {
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", self.listen_port))
            .await
            .context("audio cast receiver bind failed")?;
        let port = listener.local_addr()?.port();
        self.active.store(true, Ordering::Release);
        let active = Arc::clone(&self.active);
        let sink = self.sink.lock().unwrap().clone();
        let hook = self.chunk_hook.lock().unwrap().clone();
        let handle = tokio::spawn(async move {
            loop {
                if !active.load(Ordering::Acquire) {
                    break;
                }
                match listener.accept().await {
                    Ok((mut stream, _addr)) => {
                        while active.load(Ordering::Acquire) {
                            match crate::host::framed_io::read_length_prefixed(
                                &mut stream,
                                1 << 20,
                            )
                            .await
                            {
                                Ok(frame) => {
                                    if let Some(s) = &sink {
                                        let _ = s.push_audio_samples(&frame);
                                    }
                                    if let Some(h) = &hook {
                                        h(&frame);
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    Err(err) => {
                        warn!(?err, "audio cast accept failed");
                        break;
                    }
                }
            }
        });
        *self.task.lock().unwrap() = Some(handle);
        info!(port, "audio cast receiver listening");
        Ok(port)
    }

    /// 停止接收任务（通过 abort 释放监听套接字）。
    pub fn stop(&self) {
        self.active.store(false, Ordering::Release);
        if let Some(t) = self.task.lock().unwrap().take() {
            t.abort();
        }
        info!("audio cast receiver stopped");
    }
}

impl Drop for AudioCastReceiver {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

/// 构造单个动作的回调结果载荷。
fn build_result(
    request: &AiActionRequest,
    st: ActionStatus,
    devices: Option<Vec<AiActionDevice>>,
) -> AiActionResult {
    let mut out = serde_json::Map::new();
    out.insert(field::STATUS.into(), serde_json::json!(st.code));
    out.insert(field::MSG.into(), serde_json::json!(st.msg));
    if matches!(
        request.action_type.as_str(),
        urn::START_SCAN_MIRROR_DEVICE | urn::START_SCAN_AUDIO_DEVICE
    ) || devices.is_some()
    {
        out.insert(
            field::DEVICES.into(),
            serde_json::to_value(devices.unwrap_or_default()).unwrap_or_default(),
        );
    }
    AiActionResult {
        target_code: 0,
        target_out: serde_json::Value::Object(out).to_string(),
        response_id: request.request_id.clone(),
    }
}

/// AIoT 动作分派服务。
///
/// 入站请求的 `type` 字段用于选择具体动作；未处理的 URN 上游返回 `null`，此处不入队结果。
pub struct AiotActionService {
    mirror: Mutex<Option<Arc<dyn MirrorCastBridge>>>,
    audio: Arc<AudioCastReceiver>,
    scanning_audio: AtomicBool,
    audio_devices: Mutex<Vec<AiActionDevice>>,
    outbound_tx: mpsc::UnboundedSender<AiActionResult>,
    outbound_rx: Mutex<mpsc::UnboundedReceiver<AiActionResult>>,
}

impl Default for AiotActionService {
    fn default() -> Self {
        Self::new()
    }
}

impl AiotActionService {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            mirror: Mutex::new(None),
            audio: Arc::new(AudioCastReceiver::new(0)),
            scanning_audio: AtomicBool::new(false),
            audio_devices: Mutex::new(Vec::new()),
            outbound_tx: tx,
            outbound_rx: Mutex::new(rx),
        }
    }

    /// 注入镜像投屏桥接实例（[`CastSessionBridge`]）。
    pub fn set_mirror_bridge(&self, bridge: Arc<dyn MirrorCastBridge>) {
        *self.mirror.lock().unwrap() = Some(bridge);
    }

    /// 取出待回传至 `callback_uri` 的所有动作结果。
    pub fn drain_results(&self) -> Vec<AiActionResult> {
        let mut out = Vec::new();
        let mut rx = self.outbound_rx.lock().unwrap();
        while let Ok(r) = rx.try_recv() {
            out.push(r);
        }
        out
    }

    fn emit(&self, request: &AiActionRequest, st: ActionStatus, devices: Option<Vec<AiActionDevice>>) {
        let result = build_result(request, st, devices);
        if let Err(err) = self.outbound_tx.send(result) {
            warn!(?err, "aiot action result queue closed");
        }
    }

    /// 从 `in` 参数中提取目标设备标识：同时兼容 `{"deviceKey": "<id>"}`
    /// （`MirrorAiActionProvider`）和 `{"devices": ["<id>"]}`（`AuduioCastAiActionProvider`）。
    fn device_key(req: &AiActionRequest) -> Option<String> {
        fn extract_from_obj(v: &serde_json::Value) -> Option<String> {
            if let Some(k) = v
                .get(field::DEVICE_KEY)
                .or_else(|| v.get(field::DEVICE_KEY_DASHED))
                .and_then(|k| k.as_str())
            {
                return Some(k.to_string());
            }
            if let Some(arr) = v.get(field::DEVICES).and_then(|d| d.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        if !s.is_empty() {
                            return Some(s.to_string());
                        }
                    } else if let Some(s) = item
                        .get("id")
                        .or_else(|| item.get(field::DEVICE_KEY))
                        .or_else(|| item.get(field::DEVICE_KEY_DASHED))
                        .and_then(|k| k.as_str())
                    {
                        if !s.is_empty() {
                            return Some(s.to_string());
                        }
                    }
                }
            }
            None
        }

        req.target_in.as_ref().and_then(|v| {
            if let Some(s) = v.as_str() {
                serde_json::from_str::<serde_json::Value>(s)
                    .ok()
                    .and_then(|o| extract_from_obj(&o))
            } else {
                extract_from_obj(v)
            }
        })
    }

    /// 分派单条 AIoT 动作请求，并将结果写入出站结果队列。
    pub fn dispatch(&self, req: &AiActionRequest) -> Result<()> {
        if req.callback_uri.is_empty() || req.action_type.is_empty() || req.request_id.is_empty() {
            anyhow::bail!("callback_uri / type / request_id required");
        }
        match req.action_type.as_str() {
            urn::START_MIRROR_CAST => self.handle_start_mirror(req),
            urn::STOP_MIRROR_CAST => self.handle_stop_mirror(req),
            urn::START_SCAN_MIRROR_DEVICE => self.handle_scan_mirror(req),
            urn::START_AUDIO_CAST => self.handle_start_audio(req),
            urn::STOP_AUDIO_CAST => self.handle_stop_audio(req),
            urn::START_SCAN_AUDIO_DEVICE => self.handle_scan_audio(req),
            urn::UPGRADE_PKG | urn::CHECK_PKGS => {
                self.emit(req, status::UNSUPPORTED, None);
                Ok(())
            }
            other => {
                debug!(other, "aiot action: unhandled URN (provider returns null)");
                Ok(())
            }
        }
    }

    fn mirror_bridge(&self) -> Option<Arc<dyn MirrorCastBridge>> {
        self.mirror.lock().unwrap().clone()
    }

    fn handle_start_mirror(&self, req: &AiActionRequest) -> Result<()> {
        let Some(bridge) = self.mirror_bridge() else {
            self.emit(req, status::FAIL_MIRROR_CONNECT, None);
            return Ok(());
        };
        let Some(key) = Self::device_key(req) else {
            self.emit(req, status::FAIL_DEVICE_UNAVAILABLE, None);
            return Ok(());
        };
        let devices = bridge.discovered_devices();
        if !devices.iter().any(|d| d.device_key == key) && !devices.is_empty() {
            self.emit(req, status::FAIL_DEVICE_UNAVAILABLE, None);
            return Ok(());
        }
        match bridge.start_cast(&key) {
            Ok(()) => self.emit(req, status::SUCCESS, None),
            Err(err) => {
                warn!(?err, "mirror cast start failed");
                self.emit(req, status::FAIL_MIRROR_CONNECT, None);
            }
        }
        Ok(())
    }

    fn handle_stop_mirror(&self, req: &AiActionRequest) -> Result<()> {
        let Some(bridge) = self.mirror_bridge() else {
            self.emit(req, status::FAIL_STOP_MIRRORING, None);
            return Ok(());
        };
        if !bridge.is_casting() {
            self.emit(req, status::FAIL_STOP_MIRRORING, None);
            return Ok(());
        }
        match bridge.stop_cast() {
            Ok(()) => self.emit(req, status::SUCCESS, None),
            Err(_) => self.emit(req, status::FAIL_MIRROR_CONNECT, None),
        }
        Ok(())
    }

    fn handle_scan_mirror(&self, req: &AiActionRequest) -> Result<()> {
        let Some(bridge) = self.mirror_bridge() else {
            self.emit(req, status::FAIL_NO_DEVICES, Some(Vec::new()));
            return Ok(());
        };
        match bridge.start_scan() {
            Ok(()) => {
                let devices = bridge.discovered_devices();
                if devices.is_empty() {
                    self.emit(req, status::FAIL_NO_DEVICES, Some(Vec::new()));
                } else {
                    self.emit(req, status::SUCCESS, Some(devices));
                }
            }
            Err(_) => self.emit(req, status::FAIL_NO_DEVICES, Some(Vec::new())),
        }
        Ok(())
    }

    fn handle_start_audio(&self, req: &AiActionRequest) -> Result<()> {
        if self.audio.is_active() {
            self.emit(req, status::SUCCESS, None);
            return Ok(());
        }
        if self.audio_devices.lock().unwrap().is_empty() {
            // 上游 Provider 在尚未发现 MiPlay 音频目标前返回 FAIL_NO_DEVICES。
            self.emit(req, status::FAIL_NO_DEVICES, Some(Vec::new()));
            return Ok(());
        }
        let audio = Arc::clone(&self.audio);
        let request = req.clone();
        let tx = self.outbound_tx.clone();
        // 上报真实的端口绑定结果而非假成功；该接收端仅对接宿主 PCM 槽位，
        // 手机端 MiPlay 的 `CMD_TYPE_*`/`DATATYPE_*` 协议属于独立传输，尚未在此实现。
        tokio::spawn(async move {
            let (status, devices) = match audio.start().await {
                Ok(_port) => (status::SUCCESS, None),
                Err(err) => {
                    warn!(?err, "audio cast receiver failed to start");
                    (status::FAIL_AUDIO_CONNECT, None)
                }
            };
            if let Err(err) = tx.send(build_result(&request, status, devices)) {
                warn!(?err, "aiot action result queue closed");
            }
        });
        Ok(())
    }

    fn handle_stop_audio(&self, req: &AiActionRequest) -> Result<()> {
        if !self.audio.is_active() {
            self.emit(req, status::FAIL_STOP_AUDIO_CAST, None);
            return Ok(());
        }
        self.audio.stop();
        self.emit(req, status::SUCCESS, None);
        Ok(())
    }

    fn handle_scan_audio(&self, req: &AiActionRequest) -> Result<()> {
        self.scanning_audio.store(true, Ordering::Release);
        let devices = self.audio_devices.lock().unwrap().clone();
        if devices.is_empty() {
            self.emit(req, status::FAIL_NO_DEVICES, Some(Vec::new()));
        } else {
            self.emit(req, status::SUCCESS, Some(devices));
        }
        Ok(())
    }
}

impl InterconnectService for AiotActionService {
    /// 对应 `AiConstants.AI_ACTION_SUFFIX`（aicr 包寻址该服务时使用的通道后缀）。
    fn service_name(&self) -> &'static str {
        "aiAction"
    }

    fn service_mask(&self) -> u32 {
        service_mask::AIOT_ACTION
    }





}

/// 将 `services::mirror::session::CastSession` 适配为 [`MirrorCastBridge`]
/// （扫描结果需由外部发现层填充 `devices`）。
pub struct CastSessionBridge {
    pub session: Arc<crate::services::mirror::session::CastSession>,
    pub devices: std::sync::RwLock<Vec<AiActionDevice>>,
}

impl CastSessionBridge {
    pub fn new(session: Arc<crate::services::mirror::session::CastSession>) -> Self {
        Self {
            session,
            devices: std::sync::RwLock::new(Vec::new()),
        }
    }
}

impl MirrorCastBridge for CastSessionBridge {
    fn is_casting(&self) -> bool {
        self.session.is_active()
    }

    fn start_cast(&self, device_key: &str) -> Result<()> {
        self.session
            .start_cast(device_key)
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    fn stop_cast(&self) -> Result<()> {
        self.session.stop();
        Ok(())
    }

    fn start_scan(&self) -> Result<()> {
        // 设备发现由发现层负责，本地不触发主动扫描。
        Ok(())
    }

    fn discovered_devices(&self) -> Vec<AiActionDevice> {
        self.devices.read().unwrap().clone()
    }
}

