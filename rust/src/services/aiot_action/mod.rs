//! AIoT-spec-v3 action endpoint (`urn:aiot-spec-v3:com.mi.phones:action:...`).
//!
//! Mirrors `com.milink.server.aiaction.MirrorAiActionProvider` +
//! `com.xiaomi.miplay.mylibrary.aiaction.AuduioCastAiActionProvider` +
//! `TeamUpgradeAiActionProvider`:
//! - Action dispatch keyed by full URN (`type` field in the request JSON).
//! - Responses carry `{status, msg}` (+ optional `devices` array), aligned
//!   with the `{TARGET_CODE, TARGET_OUT}` result bundle (`target_code`,
//!   `target_out`).
//! - Mirror actions bridge to `services::mirror::session::CastSession`.
//! - Audio-cast actions drive an [`AudioCastReceiver`]: TCP PCM receiver +
//!   `platform::audio_pipewire::PipeWireAudioSink` playback hook.
//! - `upgrade-pkg` / `check-pkgs` return UNSUPPORTED on Linux.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::services::{service_mask, InterconnectService};
use crate::transport::TransportConnection;

/// Full action URNs (`type` values dispatched by the providers).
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

/// Request/response JSON field names (`AiConstants` + `AiConstants$Target` +
/// `AiConstants$DeviceField`).
pub mod field {
    pub const REQUEST_ID: &str = "action_request_id";
    pub const RESPONSE_ID: &str = "target_response_id";
    pub const CALLBACK_URI: &str = "action_callback_uri";
    pub const TARGET_IN: &str = "in";
    pub const TARGET_OUT: &str = "target_out";
    pub const TARGET_CODE: &str = "target_code";
    pub const DEVICE_KEY: &str = "deviceKey";
    pub const DEVICE_KEY_DASHED: &str = "device-key";
    pub const DEVICE_NAME: &str = "device-name";
    pub const DEVICE_TYPE: &str = "device-type";
    pub const ACCOUNT_TYPE: &str = "account-type";
    pub const STATUS: &str = "status";
    pub const MSG: &str = "msg";
    pub const DEVICES: &str = "devices";
}

/// Result status codes, merging `aiaction.n` (mirror) and
/// `AiConstants.AudioStatus` (audio). Codes unique to each enum are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionStatus {
    pub code: i32,
    pub msg: &'static str,
}

pub mod status {
    use super::ActionStatus;
    pub const SUCCESS: ActionStatus = ActionStatus { code: 0, msg: "success" };
    pub const FAIL_CTA: ActionStatus = ActionStatus { code: 1001, msg: "CTA未同意" };
    pub const FAIL_STOP_MIRRORING: ActionStatus = ActionStatus { code: -1, msg: "当前不在投屏状态" };
    pub const FAIL_MIRROR_CONNECT: ActionStatus = ActionStatus { code: -2, msg: "镜像连接失败" };
    pub const FAIL_WIFI_BLE: ActionStatus = ActionStatus { code: -3, msg: "未开启WiFi或蓝牙" };
    pub const FAIL_MIRRORING: ActionStatus = ActionStatus { code: -9, msg: "当前正在镜像投屏或数据投屏中" };
    pub const FAIL_NO_DEVICES: ActionStatus = ActionStatus { code: -10, msg: "触发扫描后未发现到设备" };
    pub const FAIL_PERMISSION: ActionStatus = ActionStatus { code: -11, msg: "附近的设备权限未授权" };
    pub const FAIL_DEVICE_UNAVAILABLE: ActionStatus = ActionStatus { code: -12, msg: "投屏设备列表已过期" };
    // Audio-cast specific (AiConstants.AudioStatus).
    pub const FAIL_CANCEL_AUDIO: ActionStatus = ActionStatus { code: -4, msg: "用户取消音频投射" };
    pub const FAIL_AUDIO_CONNECT: ActionStatus = ActionStatus { code: -5, msg: "音频投射失败" };
    pub const FAIL_STOP_AUDIO_CAST: ActionStatus = ActionStatus { code: -6, msg: "当前不在投射状态" };
    pub const UNKNOWN: ActionStatus = ActionStatus { code: -99, msg: "未知错误" };
    /// Linux-side additions for capability signalling.
    pub const UNSUPPORTED: ActionStatus = ActionStatus { code: -98, msg: "action unsupported on this platform" };
}

/// Action request carried inside `on_payload_received` (JSON-encoded bundle).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiActionRequest {
    /// Full action URN (`type`).
    #[serde(rename = "type")]
    pub action_type: String,
    #[serde(rename = "action_request_id")]
    pub request_id: String,
    #[serde(rename = "action_callback_uri")]
    pub callback_uri: String,
    /// Optional opaque input params (`in` JSON string, e.g. `{"deviceKey":...}`).
    #[serde(rename = "in", default)]
    pub target_in: Option<serde_json::Value>,
}

/// Discovered cast target advertised in `devices` array.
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

/// Action result: `target_code` (`0` for async callback bundles per
/// `MirrorAiActionProvider.java:196-208` / `AuduioCastAiActionProvider.java:248-262`),
/// `target_out` carrying `{status,msg[,devices]}`.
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
    /// Synchronous `call()` return code (`1` on accept, `-1` on failure per `e(boolean)`).
    pub fn call_return_code(&self) -> i32 {
        serde_json::from_str::<serde_json::Value>(&self.target_out)
            .ok()
            .and_then(|v| v.get(field::STATUS)?.as_i64())
            .map(|code| if code == 0 { 1 } else { -1 })
            .unwrap_or(-1)
    }
}

/// Bridge to the mirror cast session (`services::mirror::session`).
/// Injected by the runtime; decoupled via trait so the action endpoint does
/// not own the session lifecycle.
pub trait MirrorCastBridge: Send + Sync {
    /// Whether a mirror cast is active (`MirrorCastManager.t().z()`).
    fn is_casting(&self) -> bool;
    /// Initiate mirror cast to `device_key`.
    fn start_cast(&self, device_key: &str) -> Result<()>;
    /// Stop the active mirror cast.
    fn stop_cast(&self) -> Result<()>;
    /// Start scanning for mirror targets; returns when scan kicked off.
    fn start_scan(&self) -> Result<()>;
    /// Last scan results used to answer `start-scan-*` callbacks.
    fn discovered_devices(&self) -> Vec<AiActionDevice>;
}

/// Audio-cast sink side: accepts a TCP stream of length-prefixed PCM frames
/// and feeds them into the PipeWire playback hook.
pub struct AudioCastReceiver {
    listen_port: u16,
    active: Arc<AtomicBool>,
    sink: Mutex<Option<Arc<crate::platform::audio_pipewire::PipeWireAudioSink>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Extra playback hook invoked per received PCM chunk (tests/UI meter).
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

    /// Attach the PipeWire sink used for playback.
    pub fn set_sink(&self, sink: Arc<crate::platform::audio_pipewire::PipeWireAudioSink>) {
        *self.sink.lock().unwrap() = Some(sink);
    }

    pub fn set_chunk_hook(&self, hook: Arc<dyn Fn(&[u8]) + Send + Sync>) {
        *self.chunk_hook.lock().unwrap() = Some(hook);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn port(&self) -> u16 {
        self.listen_port
    }

    /// Bind the TCP listener and spawn the receive loop.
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
                            match crate::transport::connection::read_length_prefixed(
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

    /// Stop the receiver task (listener socket released via abort).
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

/// The AIoT action dispatcher service.
///
/// The `type` field of an inbound request selects the action exactly like
/// the provider's `switch (string4)`; unhandled URNs return `null` upstream,
/// here we enqueue no result.
/// Build the provider callback result for one action.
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

    /// Wire the mirror cast bridge (`CastSession` or equivalent).
    pub fn set_mirror_bridge(&self, bridge: Arc<dyn MirrorCastBridge>) {
        *self.mirror.lock().unwrap() = Some(bridge);
    }

    /// Access the audio-cast receiver for socket/hook wiring.
    pub fn audio_receiver(&self) -> Arc<AudioCastReceiver> {
        Arc::clone(&self.audio)
    }

    /// Advertise audio cast targets (populated by device discovery).
    pub fn set_audio_devices(&self, devices: Vec<AiActionDevice>) {
        *self.audio_devices.lock().unwrap() = devices;
    }

    /// Drain result objects the runtime should deliver to the callback uri.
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

    /// Extract target device identifier from `in` params: accepts both
    /// `{"deviceKey": "<id>"}` (`MirrorAiActionProvider`) and
    /// `{"devices": ["<id>"]}` (`AuduioCastAiActionProvider.java:172-193`).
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

    /// Dispatch one request; returns the result that was emitted (also queued).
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
            // The provider answers `FAIL_NO_DEVICES` until discovery reported
            // a MiPlay audio target.
            self.emit(req, status::FAIL_NO_DEVICES, Some(Vec::new()));
            return Ok(());
        }
        let audio = Arc::clone(&self.audio);
        let request = req.clone();
        let tx = self.outbound_tx.clone();
        // Report the real bind result instead of a speculative success. This
        // receiver speaks the host's PCM sink format; the phone-side MiPlay
        // `CMD_TYPE_*`/`DATATYPE_*` protocol is a separate transport and is
        // not implemented here.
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
    /// `AiConstants.AI_ACTION_SUFFIX` — the channel name suffix used by the
    /// aicr package when addressing these providers.
    fn service_name(&self) -> &'static str {
        "aiAction"
    }

    fn service_mask(&self) -> u32 {
        service_mask::AIOT_ACTION
    }

    async fn on_start(&self) -> Result<()> {
        info!("AIoT action service started");
        Ok(())
    }

    async fn on_connection_ready(
        &self,
        peer_id: &str,
        _transport: &dyn TransportConnection,
    ) -> Result<()> {
        debug!(peer_id, "Transport ready for AIoT action channel");
        Ok(())
    }

    async fn on_payload_received(&self, peer_id: &str, payload: &[u8]) -> Result<()> {
        let req: AiActionRequest =
            serde_json::from_slice(payload).context("invalid aiAction request JSON")?;
        debug!(peer_id, action = %req.action_type, "aiot action received");
        self.dispatch(&req)
    }

    async fn on_connection_closed(&self, peer_id: &str) {
        debug!(peer_id, "aiot action peer disconnected");
    }

    async fn on_stop(&self) -> Result<()> {
        info!("AIoT action service stopped");
        self.audio.stop();
        Ok(())
    }
}

/// Adapter letting `services::mirror::session::CastSession` act as the
/// mirror bridge (scan results must be supplied by discovery layer).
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
        // Discovery is a discovery-layer concern; scan kicks nothing locally.
        Ok(())
    }

    fn discovered_devices(&self) -> Vec<AiActionDevice> {
        self.devices.read().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    struct FakeBridge {
        casting: AtomicBool,
        starts: AtomicUsize,
        stops: AtomicUsize,
        devices: Vec<AiActionDevice>,
    }

    impl MirrorCastBridge for FakeBridge {
        fn is_casting(&self) -> bool {
            self.casting.load(Ordering::Acquire)
        }
        fn start_cast(&self, _k: &str) -> Result<()> {
            self.starts.fetch_add(1, Ordering::Relaxed);
            self.casting.store(true, Ordering::Release);
            Ok(())
        }
        fn stop_cast(&self) -> Result<()> {
            self.stops.fetch_add(1, Ordering::Relaxed);
            self.casting.store(false, Ordering::Release);
            Ok(())
        }
        fn start_scan(&self) -> Result<()> {
            Ok(())
        }
        fn discovered_devices(&self) -> Vec<AiActionDevice> {
            self.devices.clone()
        }
    }

    fn req(urn: &str, target_in: Option<serde_json::Value>) -> AiActionRequest {
        AiActionRequest {
            action_type: urn.into(),
            request_id: "req-1".into(),
            callback_uri: "content://ai/callback".into(),
            target_in,
        }
    }

    fn device(key: &str) -> AiActionDevice {
        AiActionDevice {
            device_key: key.into(),
            device_name: "Mi TV".into(),
            device_type: "tv".into(),
            account_type: 0,
        }
    }

    #[test]
    fn start_mirror_cast_success_and_result_shape() {
        let svc = AiotActionService::new();
        svc.set_mirror_bridge(Arc::new(FakeBridge {
            casting: AtomicBool::new(false),
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            devices: vec![device("tv-1")],
        }));
        let r = req(
            urn::START_MIRROR_CAST,
            Some(serde_json::json!({"deviceKey": "tv-1"})),
        );
        svc.dispatch(&r).unwrap();
        let results = svc.drain_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].target_code, 0);
        assert_eq!(results[0].call_return_code(), 1);
        assert_eq!(results[0].response_id, "req-1");
        let out: serde_json::Value =
            serde_json::from_str(&results[0].target_out).unwrap();
        assert_eq!(out["status"], 0);
        assert_eq!(out["msg"], "success");
    }

    #[test]
    fn start_mirror_cast_missing_device_key_fails() {
        let svc = AiotActionService::new();
        svc.set_mirror_bridge(Arc::new(FakeBridge {
            casting: AtomicBool::new(false),
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            devices: vec![device("tv-1")],
        }));
        svc.dispatch(&req(urn::START_MIRROR_CAST, None)).unwrap();
        let out: serde_json::Value =
            serde_json::from_str(&svc.drain_results()[0].target_out).unwrap();
        assert_eq!(out["status"], -12); // FAIL_DEVICE_UNAVAILABLE
    }

    #[test]
    fn stop_mirror_requires_active_cast() {
        let svc = AiotActionService::new();
        svc.set_mirror_bridge(Arc::new(FakeBridge {
            casting: AtomicBool::new(false),
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            devices: vec![],
        }));
        svc.dispatch(&req(urn::STOP_MIRROR_CAST, None)).unwrap();
        let out: serde_json::Value =
            serde_json::from_str(&svc.drain_results()[0].target_out).unwrap();
        assert_eq!(out["status"], -1); // FAIL_STOP_MIRRORING
    }

    #[test]
    fn scan_mirror_reports_devices_or_failure() {
        let svc = AiotActionService::new();
        svc.set_mirror_bridge(Arc::new(FakeBridge {
            casting: AtomicBool::new(false),
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            devices: vec![device("tv-1")],
        }));
        svc.dispatch(&req(urn::START_SCAN_MIRROR_DEVICE, None)).unwrap();
        let out: serde_json::Value =
            serde_json::from_str(&svc.drain_results()[0].target_out).unwrap();
        assert_eq!(out["status"], 0);
        assert_eq!(out["devices"][0]["device-key"], "tv-1");
        assert_eq!(out["devices"][0]["device-type"], "tv");
        assert_eq!(out["devices"][0]["account-type"], 0);
    }

    #[test]
    fn upgrade_actions_report_unsupported() {
        let svc = AiotActionService::new();
        svc.dispatch(&req(urn::UPGRADE_PKG, None)).unwrap();
        svc.dispatch(&req(urn::CHECK_PKGS, None)).unwrap();
        let results = svc.drain_results();
        assert_eq!(results.len(), 2);
        for r in results {
            assert_eq!(r.target_code, 0);
            assert_eq!(r.call_return_code(), -1);
            let out: serde_json::Value = serde_json::from_str(&r.target_out).unwrap();
            assert_eq!(out["status"], -98);
        }
    }

    #[test]
    fn unknown_urn_emits_nothing() {
        let svc = AiotActionService::new();
        svc.dispatch(&req("urn:aiot-spec-v3:com.mi.phones:action:[x/y/z]:0:1.0", None))
            .unwrap();
        assert!(svc.drain_results().is_empty());
    }

    #[test]
    fn device_key_from_json_string_and_devices_array_in_param() {
        // Provider parses `in` as JSON string then getString("deviceKey") or getJSONArray("devices").
        let r = req(
            urn::START_MIRROR_CAST,
            Some(serde_json::Value::String("{\"deviceKey\":\"tv-9\"}".into())),
        );
        assert_eq!(AiotActionService::device_key(&r).as_deref(), Some("tv-9"));

        let r_audio = req(
            urn::START_AUDIO_CAST,
            Some(serde_json::json!({"devices": ["speaker-1"]})),
        );
        assert_eq!(
            AiotActionService::device_key(&r_audio).as_deref(),
            Some("speaker-1")
        );
    }

    #[test]
    fn stop_audio_without_cast_fails() {
        let svc = AiotActionService::new();
        svc.dispatch(&req(urn::STOP_AUDIO_CAST, None)).unwrap();
        let out: serde_json::Value =
            serde_json::from_str(&svc.drain_results()[0].target_out).unwrap();
        assert_eq!(out["status"], -6); // FAIL_STOP_AUDIO_CAST
    }

    #[tokio::test]
    async fn audio_receiver_pushes_pcm_to_hook() {
        let recv = AudioCastReceiver::new(0);
        let got = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let got2 = Arc::clone(&got);
        recv.set_chunk_hook(Arc::new(move |chunk: &[u8]| {
            got2.lock().unwrap().push(chunk.to_vec());
        }));
        let port = recv.start().await.unwrap();
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        crate::transport::connection::send_length_prefixed(&mut stream, &[1, 2, 3, 4])
            .await
            .unwrap();
        // Wait briefly for the receive task.
        for _ in 0..50 {
            if !got.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(got.lock().unwrap()[0], vec![1, 2, 3, 4]);
        recv.stop();
    }

    #[test]
    fn request_json_field_names() {
        let json = serde_json::json!({
            "type": urn::START_MIRROR_CAST,
            "action_request_id": "r1",
            "action_callback_uri": "content://x",
            "in": {"deviceKey": "k"}
        });
        let r: AiActionRequest = serde_json::from_value(json).unwrap();
        assert_eq!(r.request_id, "r1");
        assert_eq!(r.callback_uri, "content://x");
        assert_eq!(AiotActionService::device_key(&r).as_deref(), Some("k"));
    }

    #[test]
    fn result_serializes_provider_bundle_fields() {
        // BTreeMap sanity: serial form must expose provider keys.
        let result = AiActionResult {
            target_code: 1,
            target_out: "{}".into(),
            response_id: "rid".into(),
        };
        let v: BTreeMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::to_value(&result).unwrap()).unwrap();
        assert!(v.contains_key("target_code"));
        assert!(v.contains_key("target_out"));
        assert!(v.contains_key("target_response_id"));
    }
}
