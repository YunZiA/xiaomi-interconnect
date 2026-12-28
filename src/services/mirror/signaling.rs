//! MiPlay Lyra 与局域网投屏信令协议（`com.xiaomi.miplay.lyra.transfer` / `com.xiaomi.miplay.lan`）。
//!
//! 对应组件：
//! - `com.xiaomi.miplay.lyra.channel.LyraConnBase`（`com.milink.service:miplayService`，信任等级 48）
//! - `com.xiaomi.miplay.lyra.MiPlayLyraServer` & `MiPlayLyraClient`
//! - `com.xiaomi.miplay.lyra.transfer.LyraTransDataUtil` & `DataConstant`
//! - `com.xiaomi.miplay.lan.CmdSessionUtil`（`_miplay_lan._tcp.local.` 5 字节 TLV 帧）
//! - `com.xiaomi.miplay.utils.CmdUtils`（`[39, 61, 9, cmd_type]` 旧版命令帧）

use crate::host::lock_policy::{CriticalRwLock, LatchMutex};
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::services::{service_mask, InterconnectService};

/// `LyraConnBase.java:19-28` 注册的 Continuity 通道服务名与信任等级。
pub const MIPLAY_SERVICE_PACKAGE: &str = "com.milink.service";
pub const MIPLAY_SERVICE_ID: &str = "miplayService";
pub const MIPLAY_FULL_SERVICE_NAME: &str = "com.milink.service:miplayService";
pub const MIPLAY_TRUST_LEVEL: u32 = 48;

/// 手机端 `WifiDisplaySource` 默认开启的 RTSP 服务端端口（`MiPlayService.java:170`）。
pub const DEFAULT_MIRROR_RTSP_PORT: u16 = 7236;

/// `LyraTransDataUtil` 外层信封 `type` 常量（`LyraTransDataUtil.java:20-25`）。
pub mod data_type {
    pub const CLIENT_DEVICE_INFO: i32 = 1;
    pub const SERVER_REQUEST_DISPLAY: i32 = 2;
    pub const CLIENT_DISPLAY_READY: i32 = 3;
    pub const VERIFY_CODE: i32 = 4;
    pub const HISTORY_CMD: i32 = 5;
    pub const CMD: i32 = 6;
}

/// `DataConstant.VERIFY_STEP_*` 校验步骤常量（`DataConstant.java:29-33`）。
pub mod verify_step {
    pub const START: i32 = 1;
    pub const CONFIRM: i32 = 2;
    pub const CONFIRM_SUCCESS: i32 = 3;
    pub const CONFIRM_FAIL: i32 = 4;
    pub const CANCEL: i32 = 5;
}

/// `Constant.CMD_TYPE_*` 与 `CmdUtils.cmd_type_*` 命令类型常量。
pub mod cmd_type {
    /// 接收端接受显示流后通过 `HistoryCmdData`（`dataType = 39`）回传的绑定成功通知。
    pub const BIND_SUCCESS: i32 = 39;
    pub const LYRA_PHONE_START: i32 = 10000;
    /// 手机屏幕旋转变化时下发；`extra_data` 为宽高比字符串（如 `"0.4500"`）。
    pub const CONFIGURATION_CHANGED: i32 = 10001;
}

/// `_miplay_lan._tcp.local.` 使用的 `CmdSessionUtil` 命令类型（`CmdSessionUtil.java:10-12`）。
pub mod lan_cmd {
    pub const CLIENT_SEND_IP_PORT: u8 = 1;
    pub const SERVER_SEND_REJECT_CONNECTION: u8 = 2;
    pub const SERVER_SEND_ACCEPT_CONNECTION: u8 = 3;
}

/// `type = 1`：通道创建后由手机端发送的 `ClientDeviceInfoData`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientDeviceInfoData {
    pub device_id: i32,
    pub device_name: String,
    pub device_type: i32,
    pub discovery_type: i32,
    pub conn_type: i32,
    pub play_type: i32,
    pub is_resume_mirror: bool,
    pub host_package_name: String,
    pub host_version_name: String,
    pub conn_medium_type: i32,
}

/// `type = 2`：接收端发往手机以请求启动 RTSP 服务端的 `ServerRequestDisplayData`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerRequestDisplayData {
    pub device_id: i32,
    pub extra_data: String,
}

/// `type = 3`：手机端 RTSP 服务端开始监听后回传的 `DisplayPreparedData`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayPreparedData {
    pub device_id: i32,
    pub ip_address: String,
    pub display_port: u16,
    /// 可选的 32 字节 AES 密钥，按 ISO-8859-1 字符串编码（`LyraTransDataUtil.java:147`）。
    pub encrypt_key: Option<Vec<u8>>,
}

/// `type = 4`：用于 PIN 码校验与接收端设备元数据交换的 `VerifyCodeData`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyCodeData {
    pub device_id: i32,
    pub verify_step: i32,
    pub verify_code: i32,
    pub platform_id: String,
    pub product_model: String,
    pub host_version_name: String,
    pub host_package_name: String,
    pub device_mac: String,
    pub network_type: String,
}

/// `type = 5`：承载旧版命令码的 `HistoryCmdData`（`39` = 绑定成功）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCmdData {
    pub device_id: i32,
    pub data_type: i32,
    pub data_value: String,
}

/// `type = 6`：承载运行时控制事件的 `CmdData`（如 `10001` 旋转宽高比变更）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmdData {
    pub device_id: i32,
    pub cmd: i32,
    pub extra_data: String,
}

/// 解析后的 `LyraTransBeanBase` 消息变体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LyraTransMessage {
    ClientDeviceInfo(ClientDeviceInfoData),
    ServerRequestDisplay(ServerRequestDisplayData),
    ClientDisplayReady(DisplayPreparedData),
    VerifyCode(VerifyCodeData),
    HistoryCmd(HistoryCmdData),
    Cmd(CmdData),
}

#[derive(Serialize, Deserialize)]
struct OuterEnvelope {
    #[serde(rename = "type")]
    msg_type: i32,
    length: usize,
    body: String,
}

impl LyraTransMessage {
    pub fn device_id(&self) -> i32 {
        match self {
            Self::ClientDeviceInfo(d) => d.device_id,
            Self::ServerRequestDisplay(d) => d.device_id,
            Self::ClientDisplayReady(d) => d.device_id,
            Self::VerifyCode(d) => d.device_id,
            Self::HistoryCmd(d) => d.device_id,
            Self::Cmd(d) => d.device_id,
        }
    }

    /// 编码为 `LyraTransDataUtil.generateTransData` 的双重 JSON 线格式。
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut map: HashMap<&'static str, String> = HashMap::new();
        let msg_type = match self {
            Self::ClientDeviceInfo(d) => {
                map.insert("device_id", d.device_id.to_string());
                map.insert("device_name", d.device_name.clone());
                map.insert("device_type", d.device_type.to_string());
                map.insert("device_discovery_type", d.discovery_type.to_string());
                map.insert("device_conn_type", d.conn_type.to_string());
                map.insert("device_play_type", d.play_type.to_string());
                map.insert("is_resume_mirror", d.is_resume_mirror.to_string());
                map.insert("host_package_name", d.host_package_name.clone());
                map.insert("host_version_name", d.host_version_name.clone());
                map.insert("conn_medium_type", d.conn_medium_type.to_string());
                data_type::CLIENT_DEVICE_INFO
            }
            Self::ServerRequestDisplay(d) => {
                map.insert("device_id", d.device_id.to_string());
                map.insert("extra_data", d.extra_data.clone());
                data_type::SERVER_REQUEST_DISPLAY
            }
            Self::ClientDisplayReady(d) => {
                map.insert("device_id", d.device_id.to_string());
                map.insert("device_ip_address", d.ip_address.clone());
                map.insert("device_display_port", d.display_port.to_string());
                if let Some(key) = &d.encrypt_key {
                    if key.len() >= 32 {
                        let iso_str: String = key.iter().map(|&b| char::from(b)).collect();
                        map.insert("encrypt_key", iso_str);
                    }
                }
                data_type::CLIENT_DISPLAY_READY
            }
            Self::VerifyCode(d) => {
                map.insert("device_id", d.device_id.to_string());
                map.insert("verify_step", d.verify_step.to_string());
                map.insert("verify_code", d.verify_code.to_string());
                if !d.platform_id.is_empty() || !d.product_model.is_empty() {
                    map.insert("platform_id", d.platform_id.clone());
                    map.insert("product_model", d.product_model.clone());
                    map.insert("host_version_name", d.host_version_name.clone());
                    map.insert("host_package_name", d.host_package_name.clone());
                    map.insert("device_mac", d.device_mac.clone());
                    map.insert("device_network_type", d.network_type.clone());
                }
                data_type::VERIFY_CODE
            }
            Self::HistoryCmd(d) => {
                map.insert("device_id", d.device_id.to_string());
                map.insert("history_data_type", d.data_type.to_string());
                map.insert("history_data_value", d.data_value.clone());
                data_type::HISTORY_CMD
            }
            Self::Cmd(d) => {
                map.insert("device_id", d.device_id.to_string());
                map.insert("cmd", d.cmd.to_string());
                map.insert("extra_data", d.extra_data.clone());
                data_type::CMD
            }
        };

        let body = serde_json::to_string(&map).context("serialize inner LyraTransData map")?;
        let env = OuterEnvelope {
            msg_type,
            length: body.len(),
            body,
        };
        serde_json::to_vec(&env).context("serialize outer LyraTransData envelope")
    }

    /// 从 `LyraTransDataUtil.parseTransData` 的双重 JSON 线格式解析。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let env: OuterEnvelope =
            serde_json::from_slice(bytes).context("parse outer LyraTransData JSON")?;
        let inner: serde_json::Value =
            serde_json::from_str(&env.body).context("parse inner LyraTransData body JSON")?;

        let get_str = |key: &str| -> String {
            match inner.get(key) {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Number(n)) => n.to_string(),
                Some(serde_json::Value::Bool(b)) => b.to_string(),
                _ => String::new(),
            }
        };
        let get_i32 = |key: &str| -> Result<i32> {
            let s = get_str(key);
            if s.is_empty() {
                Ok(0)
            } else {
                s.parse::<i32>()
                    .with_context(|| format!("invalid integer field '{key}': {s}"))
            }
        };

        match env.msg_type {
            data_type::CLIENT_DEVICE_INFO => Ok(Self::ClientDeviceInfo(ClientDeviceInfoData {
                device_id: get_i32("device_id")?,
                device_name: get_str("device_name"),
                device_type: get_i32("device_type")?,
                discovery_type: get_i32("device_discovery_type")?,
                conn_type: get_i32("device_conn_type")?,
                play_type: get_i32("device_play_type")?,
                is_resume_mirror: get_str("is_resume_mirror")
                    .parse::<bool>()
                    .unwrap_or(false),
                host_package_name: get_str("host_package_name"),
                host_version_name: get_str("host_version_name"),
                conn_medium_type: get_i32("conn_medium_type").unwrap_or(0),
            })),
            data_type::SERVER_REQUEST_DISPLAY => {
                Ok(Self::ServerRequestDisplay(ServerRequestDisplayData {
                    device_id: get_i32("device_id")?,
                    extra_data: get_str("extra_data"),
                }))
            }
            data_type::CLIENT_DISPLAY_READY => {
                let port_str = get_str("device_display_port");
                let display_port = if port_str.is_empty() {
                    DEFAULT_MIRROR_RTSP_PORT
                } else {
                    port_str
                        .parse::<u16>()
                        .unwrap_or(DEFAULT_MIRROR_RTSP_PORT)
                };
                let enc_str = get_str("encrypt_key");
                let encrypt_key = if enc_str.is_empty() {
                    None
                } else {
                    Some(enc_str.chars().map(|c| c as u8).collect())
                };
                Ok(Self::ClientDisplayReady(DisplayPreparedData {
                    device_id: get_i32("device_id")?,
                    ip_address: get_str("device_ip_address"),
                    display_port,
                    encrypt_key,
                }))
            }
            data_type::VERIFY_CODE => Ok(Self::VerifyCode(VerifyCodeData {
                device_id: get_i32("device_id")?,
                verify_step: get_i32("verify_step")?,
                verify_code: get_i32("verify_code")?,
                platform_id: get_str("platform_id"),
                product_model: get_str("product_model"),
                host_version_name: get_str("host_version_name"),
                host_package_name: get_str("host_package_name"),
                device_mac: get_str("device_mac"),
                network_type: get_str("device_network_type"),
            })),
            data_type::HISTORY_CMD => Ok(Self::HistoryCmd(HistoryCmdData {
                device_id: get_i32("device_id")?,
                data_type: get_i32("history_data_type")?,
                data_value: get_str("history_data_value"),
            })),
            data_type::CMD => Ok(Self::Cmd(CmdData {
                device_id: get_i32("device_id")?,
                cmd: get_i32("cmd")?,
                extra_data: get_str("extra_data"),
            })),
            other => bail!("Unsupported LyraTransDataUtil message type: {other}"),
        }
    }
}

/// 编码 5 字节长度前缀的 `_miplay_lan._tcp.local.` 命令包（`CmdSessionUtil.getDlnaCmdByte`）。
pub fn encode_lan_cmd_frame(cmd_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(cmd_type);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// 解码 5 字节长度前缀的 `_miplay_lan._tcp.local.` 命令包（`CmdSessionUtil.isMdnsCmd` + `getCmdInfoLength`）。
pub fn decode_lan_cmd_frame(bytes: &[u8]) -> Result<(u8, &[u8])> {
    if bytes.len() <= 5 {
        bail!("MiPlay LAN cmd frame too short: {} <= 5", bytes.len());
    }
    let cmd_type = bytes[0];
    let len = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
    if len != bytes.len() - 5 {
        bail!(
            "MiPlay LAN cmd length mismatch: header={}, actual={}",
            len,
            bytes.len() - 5
        );
    }
    Ok((cmd_type, &bytes[5..]))
}

/// 旧版 4 字节命令帧编码（`CmdUtils.createCmdByte`：`[39, 61, 9, cmd_type, ...]`）。
pub fn encode_legacy_cmd_bytes(cmd_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&[39, 61, 9, cmd_type]);
    out.extend_from_slice(payload);
    out
}

/// 解码 `CmdUtils.isCmdData` 帧。
pub fn decode_legacy_cmd_bytes(bytes: &[u8]) -> Option<(u8, &[u8])> {
    if bytes.len() >= 4 && bytes[0] == 39 && bytes[1] == 61 && bytes[2] == 9 {
        Some((bytes[3], &bytes[4..]))
    } else {
        None
    }
}

/// 对端 MiPlay 信令会话所处阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalingPhase {
    Idle,
    AwaitingVerifyConfirm,
    AwaitingDisplayReady,
    Streaming,
    Disconnected,
}

/// 活跃或近期对端 MiPlay 信令会话的状态快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSignalingSession {
    pub peer_id: String,
    pub phase: SignalingPhase,
    pub client_info: Option<ClientDeviceInfoData>,
    pub display_ready: Option<DisplayPreparedData>,
    pub screen_aspect_ratio: Option<f32>,
}

/// 手机端报告 RTSP 显示服务端已就绪（`type = 3`）时触发的回调。
pub type DisplayReadyCallback =
    Arc<dyn Fn(&str, &DisplayPreparedData, Option<&ClientDeviceInfoData>) -> Result<()> + Send + Sync>;

/// 手机端报告屏幕旋转或宽高比变更（`cmd = 10001`）时触发的回调。
pub type AspectRatioCallback = Arc<dyn Fn(&str, f32) + Send + Sync>;

/// 服务端 `com.milink.service:miplayService` 信令协调器（`MiPlayLyraServer`）。
pub struct MiPlaySignalingService {
    local_miplay_id: std::sync::atomic::AtomicU16,
    local_mac: String,
    require_pin_verify: bool,
    expected_pin: LatchMutex<Option<i32>>,
    sessions: CriticalRwLock<HashMap<String, PeerSignalingSession>>,
    on_display_ready: LatchMutex<Option<DisplayReadyCallback>>,
    on_aspect_ratio: LatchMutex<Option<AspectRatioCallback>>,
}

impl MiPlaySignalingService {
    pub fn new(local_miplay_id: u16, local_mac: impl Into<String>) -> Self {
        Self {
            local_miplay_id: local_miplay_id.into(),
            local_mac: local_mac.into(),
            require_pin_verify: false,
            expected_pin: LatchMutex::new(None),
            sessions: CriticalRwLock::new(HashMap::new(), "MiPlay 信令会话表"),
            on_display_ready: LatchMutex::new(None),
            on_aspect_ratio: LatchMutex::new(None),
        }
    }

    pub fn local_miplay_id(&self) -> u16 {
        self.local_miplay_id.load(std::sync::atomic::Ordering::Acquire)
    }

    /// 切换本机身份时作废旧的投屏会话，后续信令回显新广播对应的设备号。
    pub(crate) fn replace_local_id(&self, id: u16) {
        self.clear_sessions();
        self.local_miplay_id.store(id, std::sync::atomic::Ordering::Release);
    }

    pub fn set_display_ready_callback(&self, cb: DisplayReadyCallback) {
        self.on_display_ready.with(|slot| *slot = Some(cb));
    }

    pub fn set_aspect_ratio_callback(&self, cb: AspectRatioCallback) {
        self.on_aspect_ratio.with(|slot| *slot = Some(cb));
    }

    pub fn sessions_snapshot(&self) -> Vec<PeerSignalingSession> {
        self.sessions
            .read()
            .map(|sessions| sessions.values().cloned().collect())
            .unwrap_or_default()
    }

    /// 清理全部 `miplayService` 信令会话状态（关闭投屏流转开关或总开关时调用）。
    pub fn clear_sessions(&self) {
        self.sessions.teardown(|sessions| sessions.clear());
    }

    fn build_verify_code_msg(&self, target_device_id: i32, step: i32) -> LyraTransMessage {
        LyraTransMessage::VerifyCode(VerifyCodeData {
            device_id: target_device_id,
            verify_step: step,
            verify_code: 0,
            platform_id: std::env::consts::OS.to_string(),
            product_model: crate::paths::default_device_name().to_string(),
            host_version_name: env!("CARGO_PKG_VERSION").to_string(),
            host_package_name: MIPLAY_SERVICE_PACKAGE.to_string(),
            device_mac: self.local_mac.clone(),
            network_type: "5GHz".to_string(),
        })
    }

    fn build_request_display_msg(&self, target_device_id: i32) -> LyraTransMessage {
        LyraTransMessage::ServerRequestDisplay(ServerRequestDisplayData {
            device_id: target_device_id,
            extra_data: String::new(),
        })
    }

    fn build_bind_success_msg(&self, target_device_id: i32) -> LyraTransMessage {
        LyraTransMessage::HistoryCmd(HistoryCmdData {
            device_id: target_device_id,
            data_type: cmd_type::BIND_SUCCESS,
            data_value: String::new(),
        })
    }

    /// 处理来自 `peer_id` 的 `com.milink.service:miplayService` 入站载荷，
    /// 并返回需在同一通道回发的响应报文列表。
    pub fn handle_channel_payload(&self, peer_id: &str, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        let msg = LyraTransMessage::decode(payload)?;
        let mut replies = Vec::new();

        // `MiPlayLyraClient.java:186` 会校验 `connectionDevice.getId() == transData.getDeviceId()`。
        // 手机通过 LyraAdvCommand 发现本机时使用的是 `local_miplay_id`；若直连自带其 ID，则回显对方 ID。
        let id = self.local_miplay_id();
        let reply_device_id = if id > 0 {
            i32::from(id)
        } else {
            msg.device_id()
        };

        match msg {
            LyraTransMessage::ClientDeviceInfo(info) => {
                info!(
                    peer_id,
                    device_name = %info.device_name,
                    device_id = info.device_id,
                    play_type = info.play_type,
                    medium = info.conn_medium_type,
                    "MiPlay client connected; negotiating display session"
                );
                let phase = if self.require_pin_verify {
                    replies.push(
                        self.build_verify_code_msg(reply_device_id, verify_step::START)
                            .encode()?,
                    );
                    SignalingPhase::AwaitingVerifyConfirm
                } else {
                    // 按 `MiPlayLyraServer.verifyCodeConfirmResult` + `startLyraMirrorDisplay` 自动确认校验（verify_step = 3）并立即请求推流（type = 2）。
                    replies.push(
                        self.build_verify_code_msg(reply_device_id, verify_step::CONFIRM_SUCCESS)
                            .encode()?,
                    );
                    replies.push(self.build_request_display_msg(reply_device_id).encode()?);
                    SignalingPhase::AwaitingDisplayReady
                };
                self.sessions.write()?.insert(
                    peer_id.to_string(),
                    PeerSignalingSession {
                        peer_id: peer_id.to_string(),
                        phase,
                        client_info: Some(info),
                        display_ready: None,
                        screen_aspect_ratio: None,
                    },
                );
            }
            LyraTransMessage::VerifyCode(verify) => {
                debug!(
                    peer_id,
                    step = verify.verify_step,
                    code = verify.verify_code,
                    "MiPlay verify code message received"
                );
                if verify.verify_step == verify_step::CONFIRM {
                    let pin_ok = self
                        .expected_pin
                        .with(|pin| pin.map_or(true, |expected| expected == verify.verify_code));
                    if pin_ok {
                        replies.push(
                            self.build_verify_code_msg(
                                reply_device_id,
                                verify_step::CONFIRM_SUCCESS,
                            )
                            .encode()?,
                        );
                        replies.push(self.build_request_display_msg(reply_device_id).encode()?);
                        if let Some(session) = self.sessions.write()?.get_mut(peer_id) {
                            session.phase = SignalingPhase::AwaitingDisplayReady;
                        }
                    } else {
                        replies.push(
                            self.build_verify_code_msg(reply_device_id, verify_step::CONFIRM_FAIL)
                                .encode()?,
                        );
                        if let Some(session) = self.sessions.write()?.get_mut(peer_id) {
                            session.phase = SignalingPhase::Disconnected;
                        }
                    }
                }
            }
            LyraTransMessage::ClientDisplayReady(ready) => {
                info!(
                    peer_id,
                    ip = %ready.ip_address,
                    port = ready.display_port,
                    has_encrypt_key = ready.encrypt_key.is_some(),
                    "MiPlay phone RTSP display server ready"
                );
                let client_info = {
                    let mut guard = self.sessions.write()?;
                    let entry = guard.entry(peer_id.to_string()).or_insert(PeerSignalingSession {
                        peer_id: peer_id.to_string(),
                        phase: SignalingPhase::AwaitingDisplayReady,
                        client_info: None,
                        display_ready: None,
                        screen_aspect_ratio: None,
                    });
                    entry.phase = SignalingPhase::Streaming;
                    entry.display_ready = Some(ready.clone());
                    entry.client_info.clone()
                };

                if let Some(cb) = self.on_display_ready.with(|slot| slot.clone()) {
                    if let Err(err) = cb(peer_id, &ready, client_info.as_ref()) {
                        warn!(peer_id, ?err, "DisplayReadyCallback failed to start RTSP sink");
                    }
                }

                // 应答显示绑定成功（`HistoryCmdData`，`dataType = 39`，见 `MiPlayLyraClient.java:210-212`）。
                replies.push(self.build_bind_success_msg(reply_device_id).encode()?);
            }
            LyraTransMessage::Cmd(cmd) => {
                debug!(
                    peer_id,
                    cmd = cmd.cmd,
                    extra = %cmd.extra_data,
                    "MiPlay runtime command received"
                );
                if cmd.cmd == cmd_type::CONFIGURATION_CHANGED {
                    if let Ok(ratio) = cmd.extra_data.trim().parse::<f32>() {
                        if ratio > 0.0 {
                            if let Some(session) = self.sessions.write()?.get_mut(peer_id) {
                                session.screen_aspect_ratio = Some(ratio);
                            }
                            if let Some(cb) = self.on_aspect_ratio.with(|slot| slot.clone()) {
                                cb(peer_id, ratio);
                            }
                        }
                    }
                }
            }
            LyraTransMessage::HistoryCmd(hist) => {
                debug!(
                    peer_id,
                    data_type = hist.data_type,
                    value = %hist.data_value,
                    "MiPlay history command received"
                );
            }
            LyraTransMessage::ServerRequestDisplay(_) => {
                debug!(peer_id, "Ignoring ServerRequestDisplay on sink side");
            }
        }

        Ok(replies)
    }
}

impl InterconnectService for MiPlaySignalingService {
    fn service_name(&self) -> &'static str {
        MIPLAY_SERVICE_ID
    }

    fn service_mask(&self) -> u32 {
        service_mask::MIRROR
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lyra_trans_data_roundtrip_all_types() {
        let info = LyraTransMessage::ClientDeviceInfo(ClientDeviceInfoData {
            device_id: 12345,
            device_name: "Xiaomi 15 Pro".to_string(),
            device_type: 20,
            discovery_type: 260,
            conn_type: 1,
            play_type: 1,
            is_resume_mirror: false,
            host_package_name: "com.milink.service".to_string(),
            host_version_name: "15.0.0".to_string(),
            conn_medium_type: 128,
        });
        let encoded = info.encode().unwrap();
        let decoded = LyraTransMessage::decode(&encoded).unwrap();
        assert_eq!(decoded, info);

        let key_bytes: Vec<u8> = (0u8..32u8).map(|i| 0xA0 + i).collect();
        let ready = LyraTransMessage::ClientDisplayReady(DisplayPreparedData {
            device_id: 12345,
            ip_address: "192.168.31.88".to_string(),
            display_port: 7236,
            encrypt_key: Some(key_bytes.clone()),
        });
        let ready_enc = ready.encode().unwrap();
        let ready_dec = LyraTransMessage::decode(&ready_enc).unwrap();
        assert_eq!(ready_dec, ready);
    }

    #[test]
    fn signaling_state_machine_auto_confirms_and_triggers_rtsp() {
        let svc = MiPlaySignalingService::new(0x4A2B, "AA:BB:CC:11:22:33");
        let triggered = Arc::new(std::sync::Mutex::new(None));
        let triggered_clone = Arc::clone(&triggered);
        svc.set_display_ready_callback(Arc::new(move |peer, ready, _info| {
            *triggered_clone.lock().unwrap() =
                Some((peer.to_string(), ready.ip_address.clone(), ready.display_port));
            Ok(())
        }));

        // 步骤 1：手机发送 ClientDeviceInfo（type = 1）
        let client_info = LyraTransMessage::ClientDeviceInfo(ClientDeviceInfoData {
            device_id: 0x4A2B,
            device_name: "Xiaomi 17".to_string(),
            device_type: 20,
            discovery_type: 260,
            conn_type: 1,
            play_type: 1,
            is_resume_mirror: false,
            host_package_name: "com.milink.service".to_string(),
            host_version_name: "5.0.0".to_string(),
            conn_medium_type: 128,
        });
        let replies = svc
            .handle_channel_payload("PEER1", &client_info.encode().unwrap())
            .unwrap();
        assert_eq!(replies.len(), 2);
        let msg0 = LyraTransMessage::decode(&replies[0]).unwrap();
        let msg1 = LyraTransMessage::decode(&replies[1]).unwrap();
        assert!(matches!(
            msg0,
            LyraTransMessage::VerifyCode(VerifyCodeData {
                verify_step: verify_step::CONFIRM_SUCCESS,
                ..
            })
        ));
        assert!(matches!(msg1, LyraTransMessage::ServerRequestDisplay(_)));

        // 步骤 2：手机发送 DisplayPreparedData（type = 3）
        let display_ready = LyraTransMessage::ClientDisplayReady(DisplayPreparedData {
            device_id: 0x4A2B,
            ip_address: "192.168.1.50".to_string(),
            display_port: 7236,
            encrypt_key: None,
        });
        let replies2 = svc
            .handle_channel_payload("PEER1", &display_ready.encode().unwrap())
            .unwrap();
        assert_eq!(replies2.len(), 1);
        let ack = LyraTransMessage::decode(&replies2[0]).unwrap();
        assert_eq!(
            ack,
            LyraTransMessage::HistoryCmd(HistoryCmdData {
                device_id: 0x4A2B,
                data_type: cmd_type::BIND_SUCCESS,
                data_value: String::new(),
            })
        );
        assert_eq!(
            *triggered.lock().unwrap(),
            Some(("PEER1".to_string(), "192.168.1.50".to_string(), 7236))
        );
    }

    #[test]
    fn lan_cmd_and_legacy_cmd_framing_roundtrip() {
        let body = br#"{"ip":"192.168.1.10","port":7236}"#;
        let framed = encode_lan_cmd_frame(lan_cmd::CLIENT_SEND_IP_PORT, body);
        let (cmd, payload) = decode_lan_cmd_frame(&framed).unwrap();
        assert_eq!(cmd, lan_cmd::CLIENT_SEND_IP_PORT);
        assert_eq!(payload, body);

        let legacy = encode_legacy_cmd_bytes(cmd_type::BIND_SUCCESS as u8, b"ok");
        let (lcmd, lbody) = decode_legacy_cmd_bytes(&legacy).unwrap();
        assert_eq!(lcmd, 39);
        assert_eq!(lbody, b"ok");
    }
}
