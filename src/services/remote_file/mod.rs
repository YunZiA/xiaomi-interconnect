//! 跨端远程文件管理多引擎服务（`com.milink.service:DistributedFile` + `MiDFS/SMB` + `com.xiaomi.mirror` Channel 65538 & `/api/1.0/*` + 兜底引擎）。
//!
//! 各协议的实现范围与目录数据来源如下。
//! 1. **引擎一A (`milink_rpc`)**：`com.milink.service:DistributedFile` JSON-RPC 2.0 控制面 +
//!    `com.milink.service:DistributedFileServer` 数据面通道（`getPathInfo` 容量查询、`generateDb` 全量
//!    MediaStore SQLite 快照、`queryTypeDb` 分类秒开、`search` 跨端全文/文件名搜索、
//!    `android_type_monitor_folder` 实时目录变更监听、`copyFile`/`moveFile`/`removeDirectory`/`isExist`/`getFileMd5`）。
//! 2. **引擎一B (`midfs_smb`)**：通过 `distributedfile.init` 触发手机端 `DFSManager` 拉起系统级
//!    `DistributedFileService` (`xiaomi.midfs.IMiDfs` / `smbd`)，获取动态 `SambaUserInfo(userName, 16位随机密码, port)`，
//!    Windows 统一经原生 SMB2 数据面直连协商端口（应用内操作与 Dokan 2 虚拟盘共享同一后端），其他平台保留原生挂载与 `smbclient` 命令。
//! 3. **妙享远程内容服务 (`mirror_65538`)**：已有查询、文件操作的报文模型和复合帧编解码。
//!    连接类型 `65538` 依赖独立的资源连接，目录浏览尚未接入。投屏握手声明端口不能证明查询成功。
//! 4. **引擎三 (`mirror_api_v1`)**：`com.xiaomi.mirror` `/api/1.0/*` 资源通道（`V3.V`），支持跨屏单文件
//!    `GET` 流式读取与 `POST` 原地回写覆盖保存（`sendResourceDirectBlock`）。
//! 5. **只读缓存兜底**：使用已同步的索引树或本地文件副本；没有确认结果的 RPC 不用于写入。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use crate::continuity::netbus::peer::canonical_peer_key;
use crate::host::clock::unix_ms_i64;
use crate::host::lock_policy::{CriticalMutex, CriticalRwLock, LatchMutex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, info, warn};

use crate::services::{service_mask, InterconnectService};

pub const DISTRIBUTED_FILE_SERVICE_NAME: &str = "DistributedFile";
pub const DISTRIBUTED_FILE_FULL_SERVICE_NAME: &str = "com.milink.service:DistributedFile";
pub const DISTRIBUTED_FILE_DATA_SERVICE_NAME: &str = "com.milink.service:DistributedFileServer";
pub const DISTRIBUTED_FILE_HANDLE_NAME: &str = "distributedfile";
pub const SERVER_STATUS_LISTENER_HANDLE: &str = "serverstatuslistener@1";
pub const FILE_PROGRESS_LISTENER_HANDLE: &str = "fileoperateprogresslistener@1";

/// `com.xiaomi.mirror` 远程 ContentProvider 通道号 (`T3/m.java:345`)。
pub const MIRROR_REMOTE_RESOLVER_CHANNEL_TYPE: u32 = 65538;
/// `com.xiaomi.mirror` 资源/消息通道号 (`G.java:306`)。
pub const MIRROR_RESOURCE_CHANNEL_TYPE: u32 = 65537;
/// `T3/g.java:54` 二进制复合报文 Content-Type。
pub const MIUIPLUS_JSON_OCTET_MIME: &str = "application/x.miuiplus.json+oct";
/// `T3/g.java:52` JSON 头部长度 Header。
pub const MIUIPLUS_JSON_LENGTH_HEADER: &str = "x-miuiplus-json-length";

/// Windows FILETIME 纪元差（1601-01-01 至 1970-01-01 秒数，`MediaTools.java:505`）。
pub const WINDOWS_EPOCH_DIFF_SECS: i64 = 11_644_473_600;
pub const WINDOWS_TICK_PER_SEC: i64 = 10_000_000;

mod types;
pub(crate) mod channel_adapter;
pub(crate) mod stream;
pub(crate) mod orchestrator;
pub use types::*;
mod wire;
pub use wire::*;
pub(crate) mod backend;
mod index;
mod index_store;
mod mutations;
mod navigation;
mod rename;
mod resource_http;
mod rpc;
mod smb;
#[cfg(target_os = "windows")]
pub(crate) mod smb2_windows;
#[cfg(any(target_os = "windows", test))]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub mod windows;

/// 单个账号生命周期内的远程文件会话状态，按规范化 `device_id` 聚合所有设备上下文。
#[derive(Default)]
pub(super) struct AccountRemoteSession {
    pub(super) devices: HashMap<String, DeviceRemoteContext>,
}

impl AccountRemoteSession {
    pub(super) fn device_mut(&mut self, norm_id: &str) -> &mut DeviceRemoteContext {
        self.devices
            .entry(norm_id.to_string())
            .or_insert_with(|| DeviceRemoteContext::new(norm_id.to_string()))
    }
}

/// 单台远端设备在当前账号会话中的内聚状态（设备元信息、搜索结果、出站 RPC、连接冷却与数据通道就绪状态）。
pub(super) struct DeviceRemoteContext {
    pub(super) state: RemoteDeviceFileState,
    /// 最近一次搜索结果。
    pub(super) search_results: Vec<RemoteFileEntry>,
    /// 待通过 `com.milink.service:DistributedFile` 发送的出站 JSON-RPC 队列。
    pub(super) outbound_rpc: VecDeque<Vec<u8>>,
    /// 最近一次自动连接的毫秒时间戳，None 表示本会话尚未自动建连。
    pub(super) last_connect_ms: Option<i64>,
    /// 最近一次建立 `com.milink.service:DistributedFileServer` 数据通道的时间戳。
    pub(super) data_channel_ready: Option<Instant>,
    /// Windows 端按当前 `(peer_ip, samba_info)` 凭据快照缓存的唯一原生 SMB2 后端。
    #[cfg(target_os = "windows")]
    pub(super) smb_backend: Option<Arc<smb2_windows::WindowsSmbBackend>>,
}

impl DeviceRemoteContext {
    pub(super) fn new(device_id: String) -> Self {
        Self {
            state: RemoteDeviceFileState {
                device_id,
                ..Default::default()
            },
            search_results: Vec::new(),
            outbound_rpc: VecDeque::new(),
            last_connect_ms: None,
            data_channel_ready: None,
            #[cfg(target_os = "windows")]
            smb_backend: None,
        }
    }

    fn mark_connecting(&mut self, now_ms: i64) {
        self.data_channel_ready = None;
        let state = &mut self.state;
        if state.samba_info.is_none() && state.auth_status != "authorized" {
            state.auth_status = "connecting".to_string();
        }
        state.channel_block = None;
        state.last_error = None;
        state.last_failed_at_ms = None;
        state.updated_at_ms = now_ms;
    }
}

pub struct RemoteFileService {
    cache_dir: PathBuf,
    connect_handler: LatchMutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    /// 出站 RPC 入队后用于唤醒业务循环的宿主回调。
    pub(super) business_wake: LatchMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(target_os = "windows")]
    mount_disconnect_handler: LatchMutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    cache_lock: CriticalMutex<()>,
    local_device_id: LatchMutex<String>,
    next_rpc_id: AtomicU64,
    /// 当前账号期的远程文件设备会话状态单锁聚合。
    session: Arc<CriticalRwLock<AccountRemoteSession>>,
}

impl RemoteFileService {
    pub fn new(local_device_id: impl Into<String>, data_dir: &std::path::Path) -> Self {
        Self {
            cache_dir: data_dir.join("xiaomi/remote_fs"),
            connect_handler: LatchMutex::new(None),
            business_wake: LatchMutex::new(None),
            #[cfg(target_os = "windows")]
            mount_disconnect_handler: LatchMutex::new(None),
            cache_lock: CriticalMutex::new((), "远程文件索引磁盘锁"),
            local_device_id: LatchMutex::new(local_device_id.into()),
            next_rpc_id: AtomicU64::new(1000),
            session: Arc::new(CriticalRwLock::new(
                AccountRemoteSession::default(),
                "远程文件账号会话状态",
            )),
        }
    }

    /// 由宿主注入已认证设备的连接请求入口。
    pub(crate) fn set_connect_handler(&self, handler: Arc<dyn Fn(&str) + Send + Sync>) {
        self.connect_handler.with(|slot| *slot = Some(handler));
    }

    /// 由 Windows 虚拟盘管理器注入卸载回调；通道失效或凭据轮换时在锁外触发卸载。
    #[cfg(target_os = "windows")]
    pub(crate) fn set_mount_disconnect_handler(&self, handler: Arc<dyn Fn(&str) + Send + Sync>) {
        self.mount_disconnect_handler
            .with(|slot| *slot = Some(handler));
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn notify_mount_disconnect(&self, raw_device_id: &str) {
        let device_id = canonical_peer_key(raw_device_id);
        if device_id.is_empty() {
            return;
        }
        if let Some(handler) = self.mount_disconnect_handler.with(|slot| slot.clone()) {
            handler(&device_id);
        }
    }

    /// 获取或复用指定设备的 Windows 唯一原生 SMB2 后端（按 `(peer_ip, samba_info)` 凭据快照隔离）。
    #[cfg(target_os = "windows")]
    pub(crate) fn windows_smb_backend(
        &self,
        raw_device_id: &str,
    ) -> std::io::Result<Arc<dyn backend::RemoteFsBackend>> {
        let device_id = canonical_peer_key(raw_device_id);
        if device_id.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "远程文件设备标识为空",
            ));
        }
        let mut session = self
            .session
            .write()
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let ctx = session.devices.get_mut(&device_id).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "未找到远程文件设备")
        })?;
        let peer_ip = ctx.state.peer_ip.trim().to_string();
        let Some(samba) = ctx.state.samba_info.clone() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试",
            ));
        };
        if peer_ip.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "当前未建立与手机的局域网连接",
            ));
        }
        if let Some(existing) = ctx.smb_backend.as_ref() {
            if existing.matches(&peer_ip, &samba) {
                return Ok(Arc::clone(existing) as Arc<dyn backend::RemoteFsBackend>);
            }
        }
        let fresh = Arc::new(smb2_windows::WindowsSmbBackend::new(&peer_ip, samba)?);
        ctx.smb_backend = Some(Arc::clone(&fresh));
        Ok(fresh)
    }

    /// 记录虚拟盘挂载路径；该路径仅表示盘符展示位置，不会取代原生 SMB2 凭据数据面。
    #[cfg(target_os = "windows")]
    pub(crate) fn set_local_mount_path(&self, raw_device_id: &str, path: Option<String>) {
        let device_id = canonical_peer_key(raw_device_id);
        if device_id.is_empty() {
            return;
        }
        if let Ok(mut session) = self.session.write() {
            let state = &mut session.device_mut(&device_id).state;
            state.local_mount_path = path;
            state.updated_at_ms = unix_ms_i64();
        }
    }

    fn request_connect(&self, device_id: &str) {
        if let Some(handler) = self.connect_handler.with(|slot| slot.clone()) {
            handler(device_id);
        }
    }

    /// 账号退出时丢弃设备挂载、授权与文件索引，不将其交给下一个账号。
    pub(crate) fn clear_account_state(&self) {
        self.cache_lock.teardown(|_| {
            self.session
                .teardown(|session| *session = AccountRemoteSession::default());
            let cache_dir = &self.cache_dir;
            if let Ok(entries) = std::fs::read_dir(cache_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if (name.starts_with("index_")
                        && (name.ends_with(".db")
                            || name.ends_with(".db-wal")
                            || name.ends_with(".db-shm")
                            || name.ends_with(".json")))
                        || (name.starts_with("storage_") && name.ends_with(".json"))
                        || (name.starts_with("mediastore_")
                            && (name.ends_with(".db")
                                || name.ends_with(".db-wal")
                                || name.ends_with(".db-shm")))
                    {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        });
    }

    pub fn next_request_id(&self) -> i32 {
        (self.next_rpc_id.fetch_add(1, Ordering::Relaxed) & 0x7fff_ffff) as i32
    }

    pub fn local_device_id(&self) -> String {
        self.local_device_id.with(|id| id.clone())
    }

    pub fn set_local_device_id(&self, id: impl Into<String>) {
        let s = id.into();
        if !s.trim().is_empty() {
            self.local_device_id.with(|local| *local = s);
        }
    }

    /// 规范化远端手机路径（统一将 `sdcard/...` 或 `/storage/emulated/0/...` 归一化为 `/sdcard/...`）。
    pub fn normalize_remote_path(raw: &str) -> String {
        let trimmed = raw.trim().replace('\\', "/");
        if trimmed.is_empty() || trimmed == "/" || trimmed == "sdcard" || trimmed == "/sdcard" {
            return "/sdcard".to_string();
        }
        let normalized = if let Some(rest) = trimmed.strip_prefix("/storage/emulated/0") {
            format!("/sdcard{rest}")
        } else if let Some(rest) = trimmed.strip_prefix("/data/media/0") {
            format!("/sdcard{rest}")
        } else if let Some(rest) = trimmed.strip_prefix("sdcard/") {
            format!("/sdcard/{rest}")
        } else if !trimmed.starts_with('/') {
            format!("/sdcard/{trimmed}")
        } else {
            trimmed
        };
        let clean = normalized.trim_end_matches('/');
        if clean.is_empty() {
            "/sdcard".to_string()
        } else {
            clean.to_string()
        }
    }

    /// 文件操作不允许指向共享根目录、父目录或 SMB 命令中的通配符。
    fn checked_remote_file_path(raw: &str) -> Result<String> {
        let norm = Self::normalize_remote_path(raw);
        let rel = norm
            .strip_prefix("/sdcard/")
            .context("不能操作共享根目录或共享范围外的文件")?;
        if rel
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
            || rel
                .chars()
                .any(|c| c.is_control() || matches!(c, '"' | ';' | '*' | '?'))
        {
            bail!("远程文件路径包含不支持的字符或路径段");
        }
        Ok(norm)
    }

    pub fn parent_remote_path(path: &str) -> String {
        let norm = Self::normalize_remote_path(path);
        if norm == "/sdcard" {
            return "/".to_string();
        }
        match norm.rfind('/') {
            Some(0) | None => "/sdcard".to_string(),
            Some(idx) => norm[..idx].to_string(),
        }
    }
    /// 注册或更新在线设备的 IP 与名称，并自动刷新可用引擎列表。
    pub fn register_peer(&self, device_id: &str, device_name: &str, peer_ip: &str) {
        let norm_id = canonical_peer_key(device_id);
        if norm_id.is_empty() {
            return;
        }
        {
            let Ok(mut session) = self.session.write() else {
                return;
            };
            let mut changed = false;
            let state = &mut session
                .devices
                .entry(norm_id.clone())
                .or_insert_with(|| {
                    changed = true;
                    DeviceRemoteContext::new(norm_id.clone())
                })
                .state;
            if !device_name.is_empty() && state.device_name != device_name {
                state.device_name = device_name.to_string();
                changed = true;
            }
            if !peer_ip.is_empty() && state.peer_ip != peer_ip {
                state.local_mount_path = None;
                state.samba_info = None;
                state.mirror_65538_supported = None;
                state.active_engine = None;
                // 仅当对端 IP 实际变更时清除失败冷却，避免同 IP 轮询破坏冷却窗口。
                state.last_failed_at_ms = None;
                state.peer_ip = peer_ip.to_string();
                changed = true;
            }
            let prev_engines = state.available_engines.clone();
            let prev_active = state.active_engine;
            Self::recompute_engines(state);
            if state.available_engines != prev_engines || state.active_engine != prev_active {
                changed = true;
            }
            if changed {
                state.updated_at_ms = unix_ms_i64();
            }
        }
        self.load_disk_metadata_only(&norm_id);
    }

    fn recompute_engines(state: &mut RemoteDeviceFileState) {
        let mut engines = Vec::new();
        if state.samba_info.is_some() {
            engines.push(RemoteFileEngineKind::MiDfsSmb);
        }
        engines.push(RemoteFileEngineKind::MilinkDistributedRpc);
        if state.mirror_65538_supported == Some(true) {
            engines.push(RemoteFileEngineKind::MirrorContentResolver);
        }
        engines.push(RemoteFileEngineKind::MirrorResourceApi);

        state.available_engines = engines;
        if state.active_engine.is_none()
            || state.active_engine == Some(RemoteFileEngineKind::AdbFallback)
            || (state.active_engine == Some(RemoteFileEngineKind::MirrorContentResolver)
                && state.mirror_65538_supported != Some(true))
            || (state.active_engine == Some(RemoteFileEngineKind::MilinkDistributedRpc)
                && state.samba_info.is_some())
        {
            state.active_engine = Some(if state.samba_info.is_some() {
                RemoteFileEngineKind::MiDfsSmb
            } else {
                RemoteFileEngineKind::MilinkDistributedRpc
            });
        }
    }

    /// 标记指定设备正在建立远程文件服务连接，并清除上一轮失败诊断与旧数据通道就绪状态。
    pub fn mark_connecting(&self, raw_device_id: &str) {
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() {
            return;
        }
        let Ok(mut session) = self.session.write() else {
            return;
        };
        session.device_mut(&norm_id).mark_connecting(unix_ms_i64());
    }

    /// 记录指定设备已建立 `DistributedFileServer` 数据通道，并返回本次安装的时间戳用于退出时精确清理。
    pub fn mark_data_channel_ready(&self, raw_device_id: &str) -> Instant {
        let now = Instant::now();
        let norm_id = canonical_peer_key(raw_device_id);
        if !norm_id.is_empty() {
            if let Ok(mut session) = self.session.write() {
                let ctx = session.device_mut(&norm_id);
                ctx.data_channel_ready = Some(now);
                ctx.state.last_failed_at_ms = None;
            }
        }
        now
    }

    /// 当数据通道线程退出时清除对应的就绪标记（仅当当前记录仍是同一代实例 `ready_at` 时移除）。
    pub fn clear_data_channel_ready(&self, raw_device_id: &str, ready_at: Instant) {
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() {
            return;
        }
        #[cfg(target_os = "windows")]
        let mut disconnected = false;
        if let Ok(mut session) = self.session.write() {
            if let Some(ctx) = session.devices.get_mut(&norm_id) {
                if ctx.data_channel_ready == Some(ready_at) {
                    ctx.data_channel_ready = None;
                    #[cfg(target_os = "windows")]
                    {
                        ctx.smb_backend = None;
                        disconnected = true;
                    }
                }
            }
        }
        #[cfg(target_os = "windows")]
        if disconnected {
            self.notify_mount_disconnect(&norm_id);
        }
    }

    /// 检查当前设备是否有活跃的 `DistributedFileServer` 数据通道。
    pub fn is_data_channel_ready(&self, raw_device_id: &str) -> bool {
        let norm_id = canonical_peer_key(raw_device_id);
        !norm_id.is_empty()
            && self
                .session
                .read()
                .ok()
                .and_then(|session| {
                    session
                        .devices
                        .get(&norm_id)
                        .map(|ctx| ctx.data_channel_ready.is_some())
                })
                .unwrap_or(false)
    }

    /// 检查当前控制通道会话启动以来数据通道是否已经就绪。
    pub fn is_data_channel_ready_since(&self, raw_device_id: &str, since: Instant) -> bool {
        let norm_id = canonical_peer_key(raw_device_id);
        self.session
            .read()
            .ok()
            .and_then(|session| session.devices.get(&norm_id)?.data_channel_ready)
            .is_some_and(|ready_at| ready_at >= since)
    }

    /// 记录远程文件通道建立或 RPC 交互失败的具体原因，供状态卡和重试提示展示。
    pub fn record_channel_error(&self, raw_device_id: &str, message: impl Into<String>) {
        self.record_channel_failure(raw_device_id, message, None);
    }

    /// 诊断详情仅在服务内使用。没有阻断原因时，临时错误仍走原有冷却策略。
    pub(crate) fn record_channel_failure(
        &self,
        raw_device_id: &str,
        message: impl Into<String>,
        block: Option<RemoteFileChannelBlock>,
    ) {
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() {
            return;
        }
        let msg = message.into();
        let now_ms = unix_ms_i64();
        let Ok(mut session) = self.session.write() else {
            return;
        };
        let ctx = session.device_mut(&norm_id);
        let data_ready = ctx.data_channel_ready.is_some();
        let state = &mut ctx.state;
        state.channel_block = block;
        state.last_error = Some(msg);
        if state.samba_info.is_none() && !data_ready {
            state.auth_status = "error".to_string();
            state.last_failed_at_ms = Some(now_ms);
        }
        state.updated_at_ms = now_ms;
    }

    /// 获取所有已注册设备的远程文件状态列表。
    pub fn device_states(&self) -> Vec<RemoteDeviceFileState> {
        let Ok(session) = self.session.read() else {
            return Vec::new();
        };
        let mut list: Vec<RemoteDeviceFileState> = session
            .devices
            .values()
            .map(|ctx| ctx.state.clone())
            .collect();
        drop(session);
        list.sort_by(|a, b| {
            (!b.peer_ip.is_empty())
                .cmp(&(!a.peer_ip.is_empty()))
                .then_with(|| (!b.storage_info.is_empty()).cmp(&(!a.storage_info.is_empty())))
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
        });
        list
    }
    /// 检查指定设备是否已获取有效的 SMB 会话凭据且具备局域网地址。
    pub fn has_active_smb(&self, raw_device_id: &str) -> bool {
        let norm_id = canonical_peer_key(raw_device_id);
        !norm_id.is_empty()
            && self
                .session
                .read()
                .ok()
                .and_then(|session| {
                    session
                        .devices
                        .get(&norm_id)
                        .map(|ctx| ctx.state.samba_info.is_some() && !ctx.state.peer_ip.is_empty())
                })
                .unwrap_or(false)
    }

    /// 自动触发连接（带 10 秒防抖冷却，避免 `status` 与 `list` 并发重复触发）。
    pub fn auto_connect_if_needed(&self, raw_device_id: &str) {
        let trimmed = raw_device_id.trim();
        if trimmed.is_empty() || trimmed == "default" {
            return;
        }
        let id = canonical_peer_key(trimmed);
        if id.is_empty() {
            return;
        }
        let now = unix_ms_i64();
        {
            let Ok(mut session) = self.session.write() else {
                return;
            };
            let ctx = session.device_mut(&id);
            // 列表和状态查询可能使用失败前的快照。在同一把锁内复核，避免覆盖刚收到的未注册结果。
            if !ctx.state.should_auto_connect(now) {
                return;
            }
            if let Some(prev) = ctx.last_connect_ms {
                if now.saturating_sub(prev) < 10_000 {
                    return;
                }
            }
            ctx.last_connect_ms = Some(now);
            ctx.mark_connecting(now);
        }
        self.request_connect(&id);
    }

    /// 发起或重试目标手机的 `DistributedFile` 连接并等待 SMB 凭据就绪或失败诊断。
    pub fn connect_and_authorize(&self, raw_device_id: &str) -> Result<String> {
        let trimmed = raw_device_id.trim();
        if trimmed.is_empty() || trimmed == "default" {
            anyhow::bail!("未选择远程文件目标设备");
        }
        let dev_id_owned = canonical_peer_key(trimmed);
        let device_id = dev_id_owned.as_str();
        self.mark_connecting(device_id);
        self.request_connect(device_id);
        let has_handler = self.connect_handler.with(|slot| slot.is_some());
        // 等待实时 SMB 凭据或明确失败诊断，不被旧磁盘 storage_info / 索引缓存短路。
        for _ in 0..32 {
            let done = self
                .session
                .read()?
                .devices
                .get(device_id)
                .is_some_and(|ctx| {
                    ctx.state.samba_info.is_some()
                        || ctx.state.last_error.is_some()
                        || (!has_handler && ctx.state.peer_ip.is_empty())
                });
            if done {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let state = self
            .session
            .read()?
            .devices
            .get(device_id)
            .map(|ctx| ctx.state.clone());
        if let Some(s) = state {
            if s.samba_info.is_some() {
                return Ok("已连接手机文件服务（MiDFS/SMB 已就绪）".to_string());
            }
            if let Some(err) = s.last_error {
                anyhow::bail!("{err}");
            }
            if s.peer_ip.is_empty() {
                let msg = "当前未建立与手机的 WLAN 互联会话，请确认手机与电脑连接同一 Wi-Fi 并开启互联互通";
                self.record_channel_error(device_id, msg);
                anyhow::bail!("{msg}");
            }
            if self.is_data_channel_ready(device_id) {
                return Ok("已同步手机存储与目录索引，手机端 SMB 文件服务仍在初始化…".to_string());
            }
        }
        let msg = "连接手机远程文件服务超时，请确认手机与电脑处于同一局域网并开启互联互通";
        self.record_channel_error(device_id, msg);
        anyhow::bail!("{msg}");
    }
}

impl InterconnectService for RemoteFileService {
    fn service_name(&self) -> &'static str {
        DISTRIBUTED_FILE_SERVICE_NAME
    }

    fn service_mask(&self) -> u32 {
        service_mask::REMOTE_FILE
    }

}

impl crate::services::PeerOutboundService for RemoteFileService {
    fn take_peer_outbound(&self, peer_id: &str) -> Vec<Vec<u8>> {
        self.drain_outbound_rpc(peer_id)
    }

    fn restore_peer_outbound(&self, peer_id: &str, packets: Vec<Vec<u8>>) {
        self.requeue_outbound_rpc(peer_id, packets);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn remote_index_cache_is_scoped_and_persists_empty_index() {
        let data_dir =
            std::env::temp_dir().join(format!("remote-fixture-{}", uuid::Uuid::new_v4()));
        let service = RemoteFileService::new("test-local", &data_dir);
        let other = RemoteFileService::new("test-local", &data_dir.join("other"));
        let device_id = "1234ABCD";
        assert_eq!(service.upsert_entries(device_id, Vec::new(), false).unwrap(), 0);
        let db_file = format!("index_{device_id}.db");
        let legacy_file = format!("index_{device_id}.json");
        std::fs::write(service.cache_dir.join(&legacy_file), b"[]").unwrap();
        assert!(service.cache_dir.join(&db_file).is_file());
        assert_eq!(service.count_disk_entries(device_id), 0);
        assert!(!other.cache_dir.join(&db_file).exists());
        service.clear_account_state();
        assert!(!service.cache_dir.join(&db_file).exists());
        assert!(!service.cache_dir.join(format!("{db_file}-wal")).exists());
        assert!(!service.cache_dir.join(format!("{db_file}-shm")).exists());
        assert!(!service.cache_dir.join(&legacy_file).exists());
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn register_peer_does_not_eagerly_migrate_or_parse_legacy_json_until_queried() {
        let data_dir =
            std::env::temp_dir().join(format!("remote-lazy-migrate-{}", uuid::Uuid::new_v4()));
        let service = RemoteFileService::new("test-local", &data_dir);
        let device_id = "1234ABCD";
        std::fs::create_dir_all(&service.cache_dir).unwrap();
        let legacy_path = service.legacy_index_json_path(device_id);
        let db_path = service.index_db_path(device_id);
        let entries = vec![
            RemoteFileEntry {
                id: "/sdcard/Docs".into(),
                name: "Docs".into(),
                path: "/sdcard/Docs".into(),
                parent_path: "/sdcard".into(),
                is_dir: true,
                size: 0,
                modified_at: 100,
                mime_type: "inode/directory".into(),
                category: RemoteFileCategory::All,
                source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                mirror_resource_url: None,
                local_cache_path: None,
            },
            RemoteFileEntry {
                id: "1".into(),
                name: "Report.pdf".into(),
                path: "/sdcard/Docs/Report.pdf".into(),
                parent_path: "/sdcard/Docs".into(),
                is_dir: false,
                size: 1024,
                modified_at: 200,
                mime_type: "application/pdf".into(),
                category: RemoteFileCategory::Document,
                source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                mirror_resource_url: None,
                local_cache_path: None,
            },
        ];
        std::fs::write(&legacy_path, serde_json::to_vec(&entries).unwrap()).unwrap();

        service.register_peer(device_id, "FixturePhone", "192.0.2.10");
        assert!(!db_path.exists(), "注册设备时不应提前创建 SQLite 索引");
        assert!(legacy_path.is_file(), "注册设备时不应提前解析或删除旧 JSON 索引");
        assert!(service.device_states()[0].indexed_file_count > 0);

        let hits = service.list_directory(device_id, "/sdcard/Docs").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "Report.pdf");
        assert!(db_path.is_file(), "首次查询后应完成向 SQLite 的按需迁移");
        assert!(!legacy_path.exists(), "迁移完成后应清理旧 JSON 索引");
        assert_eq!(service.device_states()[0].indexed_file_count, 2);
        assert_eq!(service.search_files(device_id, "report").len(), 1);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn ingest_sqlite_media_db_streams_to_index_db_without_json_snapshot() {
        let data_dir =
            std::env::temp_dir().join(format!("remote-media-stream-{}", uuid::Uuid::new_v4()));
        let media_path = data_dir.join("fixture_media.db");
        std::fs::create_dir_all(&data_dir).unwrap();
        {
            let conn = Connection::open(&media_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (
                    _id INTEGER,
                    _data TEXT,
                    _display_name TEXT,
                    _size INTEGER,
                    mime_type TEXT,
                    date_modified INTEGER,
                    media_type INTEGER,
                    format INTEGER
                );",
            )
            .unwrap();
            let ft = unix_secs_to_windows_filetime(1_762_000_000);
            conn.execute(
                "INSERT INTO files VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![
                    1i64,
                    "/storage/emulated/0/DCIM/Camera/笔记Photo.JPG",
                    "笔记Photo.JPG",
                    2048i64,
                    "image/jpeg",
                    ft,
                    1i32,
                    0i32
                ],
            )
            .unwrap();
        }
        let media_bytes = std::fs::read(&media_path).unwrap();
        let service = RemoteFileService::new("fixture-local", &data_dir);
        let dev = "aabbccdd";
        let norm = "AABBCCDD";
        service.register_peer(dev, "FixturePhone", "192.0.2.20");
        assert_eq!(service.ingest_sqlite_media_db(dev, &media_bytes).unwrap(), 1);
        assert!(service.index_db_path(norm).is_file());
        assert!(!service.legacy_index_json_path(norm).exists());
        assert_eq!(
            service
                .list_directory(dev, "/sdcard/DCIM/Camera")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            service
                .list_by_category(dev, RemoteFileCategory::Image)
                .len(),
            1
        );
        assert_eq!(service.search_files(dev, "笔记photo").len(), 1);

        let reopened = RemoteFileService::new("fixture-local", &data_dir);
        reopened.register_peer(dev, "FixturePhone", "192.0.2.20");
        assert_eq!(reopened.search_files(dev, "笔记photo").len(), 1);
        assert!(reopened.device_states()[0].indexed_file_count >= 3);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn remote_upload_rechecks_ownership_before_copying_to_a_mount() {
        let root = tempfile::tempdir().unwrap();
        let mount = root.path().join("mount");
        let local = root.path().join("sample.txt");
        std::fs::write(&local, b"sample").unwrap();
        let service = RemoteFileService::new("example-local", root.path());
        service.bind_test_mount("example-phone", &mount);

        let target = mount.join("folder");
        let result = service.upload_file("example-phone", &local, "/sdcard/folder", || {
            !target.exists()
        });
        assert!(result.is_err());
        assert!(target.is_dir());
        assert!(!target.join("sample.txt").exists());
    }

    #[test]
    fn delete_and_rename_update_sqlite_subtree_without_prefix_leak() {
        let data_dir =
            std::env::temp_dir().join(format!("remote-subtree-{}", uuid::Uuid::new_v4()));
        let mount = data_dir.join("mount");
        std::fs::create_dir_all(mount.join("a")).unwrap();
        std::fs::create_dir_all(mount.join("ab")).unwrap();
        std::fs::write(mount.join("a/target.txt"), b"one").unwrap();
        std::fs::write(mount.join("ab/keep.txt"), b"two").unwrap();

        let service = RemoteFileService::new("fixture-local", &data_dir);
        let dev = "AABBCCDD";
        service.bind_test_mount(dev, &mount);
        service
            .upsert_entries(
                dev,
                vec![
                    RemoteFileEntry {
                        id: "/sdcard/a/target.txt".into(),
                        name: "target.txt".into(),
                        path: "/sdcard/a/target.txt".into(),
                        parent_path: "/sdcard/a".into(),
                        is_dir: false,
                        size: 3,
                        modified_at: 10,
                        mime_type: "text/plain".into(),
                        category: RemoteFileCategory::Document,
                        source_engine: RemoteFileEngineKind::MiDfsSmb,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                    RemoteFileEntry {
                        id: "/sdcard/ab/keep.txt".into(),
                        name: "keep.txt".into(),
                        path: "/sdcard/ab/keep.txt".into(),
                        parent_path: "/sdcard/ab".into(),
                        is_dir: false,
                        size: 3,
                        modified_at: 11,
                        mime_type: "text/plain".into(),
                        category: RemoteFileCategory::Document,
                        source_engine: RemoteFileEngineKind::MiDfsSmb,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                ],
                true,
            )
            .unwrap();

        service
            .rename_or_move_entry(dev, "/sdcard/a", "/sdcard/c")
            .unwrap();
        assert_eq!(service.list_directory(dev, "/sdcard/c").unwrap().len(), 1);
        assert_eq!(service.list_directory(dev, "/sdcard/ab").unwrap().len(), 1);

        service.delete_entry(dev, "/sdcard/c", true).unwrap();
        assert!(service.list_directory(dev, "/sdcard/c").unwrap().is_empty());
        assert_eq!(service.list_directory(dev, "/sdcard/ab").unwrap().len(), 1);
        assert!(service
            .get_indexed_entry(dev, "/sdcard/ab/keep.txt")
            .unwrap()
            .is_some());
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn test_normalize_remote_path_and_parent() {
        assert_eq!(
            RemoteFileService::normalize_remote_path("/storage/emulated/0/DCIM/Camera/IMG_1.jpg"),
            "/sdcard/DCIM/Camera/IMG_1.jpg"
        );
        assert_eq!(
            RemoteFileService::normalize_remote_path("sdcard/Download/"),
            "/sdcard/Download"
        );
        assert_eq!(
            RemoteFileService::parent_remote_path("/sdcard/DCIM/Camera"),
            "/sdcard/DCIM"
        );
        assert_eq!(
            RemoteFileService::parent_remote_path("/sdcard/DCIM"),
            "/sdcard"
        );
    }

    #[test]
    fn unbound_remote_mutations_fail() {
        let service = RemoteFileService::new(
            "mock-device",
            &std::env::temp_dir().join(format!("remote-file-fixture-{}", uuid::Uuid::new_v4())),
        );
        assert!(service
            .create_directory("mock-peer", "/sdcard/Folder")
            .is_err());
        assert!(service
            .delete_entry("mock-peer", "/sdcard/Folder", true)
            .is_err());
        assert!(service
            .rename_or_move_entry("mock-peer", "/sdcard/a", "/sdcard/b")
            .is_err());
        assert_eq!(service.count_disk_entries("mock-peer"), 0);
        assert!(RemoteFileService::checked_remote_file_path("/sdcard/../other").is_err());
        assert!(RemoteFileService::checked_remote_file_path("/sdcard").is_err());
        let root = std::env::temp_dir().join(format!("mock-remote-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let local = root.join("mock-file.txt");
        std::fs::write(&local, b"mock data").unwrap();
        assert!(service
            .upload_file("mock-peer", &local, "/sdcard/Download", || true)
            .is_err());
        assert!(service
            .download_file("mock-peer", "/sdcard/other.txt", &root)
            .is_err());
        assert_eq!(std::fs::read(&local).unwrap(), b"mock data");
        assert!(!root.join("other.txt").exists());
        assert_eq!(service.count_disk_entries("mock-peer"), 0);
        assert!(!service.index_db_path(&canonical_peer_key("mock-peer")).exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mirror_directory_engine_needs_confirmed_access_on_the_current_address() {
        let data_dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let service = RemoteFileService::new("fixture", &data_dir);
        let peer = "fixture-phone";
        let engine = RemoteFileEngineKind::MirrorContentResolver;
        service.register_peer(peer, "", "192.0.2.1");
        assert!(service.list_directory(peer, "/sdcard").unwrap().is_empty());
        let mut state = service.device_states().pop().unwrap();
        assert_eq!(state.mirror_65538_supported, None);
        assert!(!state.available_engines.contains(&engine));
        state.mirror_65538_supported = Some(true);
        RemoteFileService::recompute_engines(&mut state);
        assert!(state.available_engines.contains(&engine));
        state.active_engine = Some(engine);
        service
            .session
            .write()
            .unwrap()
            .device_mut(&state.device_id)
            .state = state.clone();
        service.register_peer(peer, "", "192.0.2.2");
        let updated = service.device_states().pop().unwrap();
        assert_eq!(updated.mirror_65538_supported, None);
        assert!(!updated.available_engines.contains(&engine));
        assert_ne!(updated.active_engine, Some(engine));

        state.mirror_65538_supported = Some(false);
        RemoteFileService::recompute_engines(&mut state);
        assert!(!state.available_engines.contains(&engine));
        assert_ne!(state.active_engine, Some(engine));
    }

    #[test]
    fn test_mirror_65538_json_octet_codec_and_cursor_rows() {
        let req_json = json!({
            "id": "42",
            "type": "io",
            "method": "write",
            "descriptor": "abcdef0123456789abcd",
            "pos": 128
        });
        let tail = b"hello-fuse-proxy";
        let encoded = encode_mirror_65538_http_request(
            "POST",
            "https://192.168.1.88/content/media/external/file/10",
            &req_json,
            Some(tail),
        );
        let sep = encoded
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let header_str = std::str::from_utf8(&encoded[..sep]).unwrap();
        let body = &encoded[sep + 4..];

        let mut headers = BTreeMap::new();
        for line in header_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let (decoded_json, decoded_tail) = decode_mirror_65538_payload(&headers, body).unwrap();
        assert_eq!(decoded_json["method"], "write");
        assert_eq!(decoded_tail, tail);

        let cursor_resp = json!({
            "size": 1,
            "projection": ["_display_name", "_size"],
            "rows": [
                [
                    {"3": "report.pdf"},
                    {"1": 20480}
                ]
            ]
        });
        let rows = parse_mirror_65538_cursor_rows(&cursor_resp).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["_display_name"], json!("report.pdf"));
        assert_eq!(rows[0]["_size"], json!(20480));
    }

    #[test]
    fn test_distributed_file_rpc_and_type_db_ingestion() {
        let svc = RemoteFileService::new(
            "linux_pc_01",
            &std::env::temp_dir().join(format!("remote-file-fixture-{}", uuid::Uuid::new_v4())),
        );
        svc.register_peer("phone_01", "Xiaomi 15 Pro", "192.168.31.99");

        // 1. 导入分类数据库 JSON
        let sample_type_db = json!([
            {
                "_id": "101",
                "_data": "/storage/emulated/0/DCIM/Camera/VID_2026.mp4",
                "_size": 10485760,
                "date_modified": unix_secs_to_windows_filetime(1_762_000_000)
            },
            {
                "_id": "102",
                "_data": "/sdcard/Download/spec.pdf",
                "_size": 524288,
                "date_modified": unix_secs_to_windows_filetime(1_762_100_000)
            }
        ])
        .to_string();
        let count = svc
            .ingest_type_db_json("phone_01", &sample_type_db)
            .unwrap();
        assert_eq!(count, 2);

        let camera_files = svc
            .list_directory("phone_01", "/sdcard/DCIM/Camera")
            .unwrap();
        assert_eq!(camera_files.len(), 1);
        assert_eq!(camera_files[0].name, "VID_2026.mp4");
        assert_eq!(camera_files[0].category, RemoteFileCategory::Video);

        // 2. 模拟手机端回调 `serverstatuslistener@1.onInitResult`
        let callback_req = json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "serverstatuslistener@1.onInitResult",
            "params": [
                "phone_01",
                0,
                {
                    "mUserName": "xiaomi",
                    "mPassword": "{{PASSWORD_q56xbd72}}",
                    "mPort": 55000,
                    "mSambaRoot": "sdcard"
                }
            ]
        });
        let ack = svc
            .handle_rpc_packet("phone_01", &serde_json::to_vec(&callback_req).unwrap())
            .expect("must return JSON-RPC ack");
        let ack_val: Value = serde_json::from_slice(&ack).unwrap();
        assert_eq!(ack_val["id"], 77);

        let states = svc.device_states();
        assert_eq!(
            states[0].active_engine,
            Some(RemoteFileEngineKind::MiDfsSmb)
        );
        assert_eq!(
            states[0]
                .samba_info
                .as_ref()
                .unwrap()
                .smb_url("192.168.31.99"),
            "smb://xiaomi@192.168.31.99:55000/sdcard"
        );
    }

    #[test]
    fn preserves_auth_guide_detail_and_records_json_rpc_errors_and_data_ready() {
        let svc = RemoteFileService::new(
            "LOCAL001",
            &std::env::temp_dir().join(format!("remote-file-fixture-{}", uuid::Uuid::new_v4())),
        );
        let dev = "AABBCCDD";
        svc.register_peer(dev, "MockPhone", "198.51.100.10");

        // RPC 队列按大小写无关的规范设备 ID 归并。
        let pkt = build_rpc_get_path_info(42, "LOCAL001");
        svc.enqueue_rpc("aabbccdd", pkt.clone());
        assert_eq!(svc.drain_outbound_rpc(dev), vec![pkt]);
        assert!(svc.drain_outbound_rpc("aabbccdd").is_empty());

        let before = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        let ready_first = svc.mark_data_channel_ready("aabbccdd");
        assert!(svc.is_data_channel_ready(dev));
        assert!(svc.is_data_channel_ready_since(dev, before));
        let later = Instant::now();
        assert!(!svc.is_data_channel_ready_since(dev, later + Duration::from_secs(1)));

        // 新连接标记 mark_connecting 会清掉旧的数据通道就绪状态。
        svc.mark_connecting("aabbccdd");
        assert!(!svc.is_data_channel_ready(dev));

        std::thread::sleep(Duration::from_millis(2));
        let ready_second = svc.mark_data_channel_ready("aabbccdd");
        // 旧线程退出携带旧时间戳 clear_data_channel_ready 不得清除新通道。
        svc.clear_data_channel_ready(dev, ready_first);
        assert!(svc.is_data_channel_ready(dev));
        svc.clear_data_channel_ready("aabbccdd", ready_second);
        assert!(!svc.is_data_channel_ready(dev));

        // 先收到 onNotifyEvent("authGuide")，随后收到 onInitResult(522) 时应保留更明确的指引。
        let notify = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "serverstatuslistener@1.onNotifyEvent",
            "params": [dev, "authGuide", 0, ""]
        });
        assert!(svc
            .handle_rpc_packet("aabbccdd", &serde_json::to_vec(&notify).unwrap())
            .is_some());

        let init_fail = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "serverstatuslistener@1.onInitResult",
            "params": [dev, 522, Value::Null]
        });
        assert!(svc
            .handle_rpc_packet(dev, &serde_json::to_vec(&init_fail).unwrap())
            .is_some());

        let st = svc
            .device_states()
            .into_iter()
            .find(|s| s.device_id == dev)
            .unwrap();
        assert_eq!(st.auth_status, "rejected");
        assert!(st
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("小米互联互通")));

        // JSON-RPC error 对象也必须记录到 last_error。
        svc.mark_connecting(dev);
        let rpc_err = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "error": { "code": -32601, "message": "Method not found" }
        });
        assert!(svc
            .handle_rpc_packet(dev, &serde_json::to_vec(&rpc_err).unwrap())
            .is_none());
        let st_err = svc
            .device_states()
            .into_iter()
            .find(|s| s.device_id == dev)
            .unwrap();
        assert_eq!(st_err.auth_status, "error");
        assert!(st_err
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("-32601") && e.contains("Method not found")));
    }

    #[test]
    fn auth_ing_and_tip_events_transition_cleanly_before_on_init_result_522() {
        let root = std::env::temp_dir().join(format!(
            "remote-file-authing-522-{}",
            uuid::Uuid::new_v4()
        ));
        let svc = RemoteFileService::new("LOCAL001", &root);
        let dev = "AABBCCDD";
        svc.register_peer(dev, "FixturePhone", "192.0.2.10");

        // 1. 手机发送真实协议事件名 `authIng`（含大写 I）应进入 waiting_phone_confirm。
        let auth_ing = json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "serverstatuslistener@1.onNotifyEvent",
            "params": [dev, "authIng", 0, ""]
        });
        assert!(svc
            .handle_rpc_packet(dev, &serde_json::to_vec(&auth_ing).unwrap())
            .is_some());
        let st = svc.device_states().into_iter().next().unwrap();
        assert_eq!(st.auth_status, "waiting_phone_confirm");
        assert!(st
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("请在手机上点击允许")));

        // 2. 用户确认后收到 `authTipPhonePin`，应清除确认中状态回到 connecting。
        let tip = json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "serverstatuslistener@1.onNotifyEvent",
            "params": [dev, "authTipPhonePin", 0, ""]
        });
        assert!(svc
            .handle_rpc_packet(dev, &serde_json::to_vec(&tip).unwrap())
            .is_some());
        let st = svc.device_states().into_iter().next().unwrap();
        assert_eq!(st.auth_status, "connecting");
        assert_eq!(st.last_error, None);

        // 3. 即使没有中间提示事件，从 `authIng` 直接收到终态 `onInitResult(522)` 也不得滞留 waiting_phone_confirm。
        assert!(svc
            .handle_rpc_packet(dev, &serde_json::to_vec(&auth_ing).unwrap())
            .is_some());
        let init_522 = json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "serverstatuslistener@1.onInitResult",
            "params": [dev, 522, Value::Null]
        });
        assert!(svc
            .handle_rpc_packet(dev, &serde_json::to_vec(&init_522).unwrap())
            .is_some());
        let st = svc.device_states().into_iter().next().unwrap();
        assert_eq!(st.auth_status, "rejected(522)");
        assert!(st
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("SMB 文件服务未就绪 (code=522)")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remote_file_rpc_logs_capture_status_and_event_without_leaking_peer_strings() {
        use crate::host::logging::{tests as log_tests, Reason};

        let temp = tempfile::tempdir().unwrap();
        let svc = RemoteFileService::new("LOCAL001", temp.path());
        let private_peer = "fixture-private-peer";
        let unknown_event = "fixture-private-unknown-event";
        svc.register_peer(private_peer, "FixturePhone", "192.0.2.10");

        let rows = log_tests::capture(|| {
            for payload in [
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "serverstatuslistener@1.onNotifyEvent",
                    "params": [private_peer, "authIng", 0, ""]
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "serverstatuslistener@1.onNotifyEvent",
                    "params": [private_peer, unknown_event, 0, ""]
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "serverstatuslistener@1.onInitResult",
                    "params": [private_peer, 522, Value::Null]
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "serverstatuslistener@1.onNotifyEvent",
                    "params": [private_peer, "authGuide", 0, ""]
                }),
            ] {
                let bytes = serde_json::to_vec(&payload).unwrap();
                let _ = svc.handle_rpc_packet(private_peer, &bytes);
            }
        });

        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].message, "收到手机 DistributedFile onNotifyEvent: authIng");
        assert_eq!(rows[0].metrics.status, Some(1));
        assert_eq!(rows[1].message, "收到手机 DistributedFile onNotifyEvent: 未知事件");
        assert_eq!(rows[1].metrics.status, Some(-1));
        assert_eq!(rows[2].message, "DistributedFile onInitResult 返回非成功状态");
        assert_eq!(rows[2].metrics.status, Some(522));
        assert_eq!(rows[3].message, "收到手机 DistributedFile onNotifyEvent: authGuide");
        assert_eq!(rows[3].metrics.status, Some(10));
        assert_eq!(rows[3].metrics.code, Some(Reason::Authentication));

        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(!serialized.contains(private_peer));
        assert!(!serialized.contains(unknown_event));
        for row in &rows {
            assert!(log_tests::checked_record(&serde_json::to_vec(row).unwrap()).is_some());
        }
    }

    #[test]
    fn samba_share_name_and_gvfs_mount_normalize_slashes_and_case() {
        let samba = RemoteSambaUserInfo {
            user_name: "fixture-user".into(),
            password: "fixture-password".into(),
            port: 1445,
            samba_root: Some("/sdcard/".into()),
            ..Default::default()
        };
        assert_eq!(samba.effective_share_name(), "sdcard");
        assert_eq!(
            samba.smb_url("192.0.2.10"),
            "smb://fixture-user@192.0.2.10:1445/sdcard"
        );
        assert!(RemoteFileService::matches_gvfs_smb_mount(
            "smb-share:server=192.0.2.10,share=SDCARD,user=fixture-user,port=1445",
            "192.0.2.10",
            &samba
        ));
        assert!(!RemoteFileService::matches_gvfs_smb_mount(
            "smb-share:server=192.0.2.10,share=SDCARD,user=fixture-user,port=1445",
            "192.0.2.99",
            &samba
        ));
        assert!(!RemoteFileService::matches_gvfs_smb_mount(
            "smb-share:server=192.0.2.10,share=nas,user=fixture-user,port=1445",
            "192.0.2.10",
            &samba
        ));
        assert!(!RemoteFileService::matches_gvfs_smb_mount(
            "mtp:host=192.0.2.10",
            "192.0.2.10",
            &samba
        ));

        let fallback_samba = RemoteSambaUserInfo {
            samba_root: Some("  / ".into()),
            samba_root_list: vec!["/storage/".into()],
            ..Default::default()
        };
        assert_eq!(fallback_samba.effective_share_name(), "storage");
    }

    #[test]
    fn on_init_result_parses_stringified_samba_info_and_mount_surfaces_errors() {
        let root = std::env::temp_dir().join(format!(
            "remote-file-smb-mount-{}",
            uuid::Uuid::new_v4()
        ));
        let svc = RemoteFileService::new("LOCAL001", &root);
        svc.register_peer("AABBCCDD", "MockPhone", "");

        // 缺少 peer_ip 时直接报局域网未连接，不伪造 SMB URL。
        let no_ip_err = svc
            .mount_and_open_in_system_file_manager("AABBCCDD")
            .unwrap_err()
            .to_string();
        assert!(no_ip_err.contains("局域网连接"));

        // 有 peer_ip 且无 samba_info 但存在明确 last_error 时，透传真实错误。
        svc.register_peer("AABBCCDD", "MockPhone", "192.0.2.10");
        svc.record_channel_error("AABBCCDD", "手机端需要确认文件访问");
        let err_msg = svc
            .mount_and_open_in_system_file_manager("AABBCCDD")
            .unwrap_err()
            .to_string();
        assert_eq!(err_msg, "手机端需要确认文件访问");

        // `params[2]` 为 JSON 字符串时也能解析 SambaUserInfo。
        let samba_json = json!({
            "mUserName": "fixture-smb",
            "mPassword": "fixture-secret-value",
            "mPort": 4455,
            "mSambaRoot": "/sdcard/"
        })
        .to_string();
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 91,
            "method": "serverstatuslistener@1.onInitResult",
            "params": ["AABBCCDD", 0, samba_json]
        });
        assert!(svc
            .handle_rpc_packet("AABBCCDD", &serde_json::to_vec(&init_req).unwrap())
            .is_some());
        assert!(svc.has_active_smb("aabbccdd"));

        let st = svc
            .device_states()
            .into_iter()
            .find(|s| s.device_id == "AABBCCDD")
            .unwrap();
        let info = st.samba_info.unwrap();
        assert_eq!(info.effective_share_name(), "sdcard");
        assert_eq!(info.effective_port(), 4455);
        assert_eq!(
            RemoteFileService::redact_mount_secret(
                "failed with fixture-secret-value",
                &info.password
            ),
            "failed with ***"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn connect_and_authorize_is_not_short_circuited_by_cached_storage_info() {
        let root = std::env::temp_dir().join(format!(
            "remote-file-connect-cache-{}",
            uuid::Uuid::new_v4()
        ));
        let svc = Arc::new(RemoteFileService::new("LOCAL001", &root));
        std::fs::create_dir_all(&svc.cache_dir).unwrap();
        let dev = "AABBCCDD";
        let storage_cache = json!([{
            "mType": 0,
            "mDiskName": "sdcard",
            "mAbsolutePath": "sdcard",
            "mTotalSize": 1000,
            "mAvailableSize": 500
        }]);
        std::fs::write(
            svc.cache_dir.join(format!("storage_{dev}.json")),
            serde_json::to_vec(&storage_cache).unwrap(),
        )
        .unwrap();

        svc.register_peer(dev, "MockPhone", "192.0.2.10");
        assert!(!svc.has_active_smb(dev));

        let svc_cb = svc.clone();
        svc.set_connect_handler(Arc::new(move |peer| {
            let svc_bg = svc_cb.clone();
            let peer_id = peer.to_string();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                let init_req = json!({
                    "jsonrpc": "2.0",
                    "id": 92,
                    "method": "serverstatuslistener@1.onInitResult",
                    "params": [
                        peer_id,
                        0,
                        {
                            "mUserName": "fixture-smb",
                            "mPassword": "fixture-password",
                            "mPort": 4455,
                            "mSambaRoot": "sdcard"
                        }
                    ]
                });
                let _ = svc_bg.handle_rpc_packet(&peer_id, &serde_json::to_vec(&init_req).unwrap());
            });
        }));

        let msg = svc.connect_and_authorize(dev).unwrap();
        assert!(msg.contains("MiDFS/SMB 已就绪"), "got: {msg}");
        assert!(svc.has_active_smb(dev));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn register_peer_preserves_failure_cooldown_until_ip_changes() {
        let root = std::env::temp_dir().join(format!(
            "remote-file-cooldown-{}",
            uuid::Uuid::new_v4()
        ));
        let svc = RemoteFileService::new("LOCAL001", &root);
        let dev = "AABBCCDD";
        svc.register_peer(dev, "MockPhone", "192.0.2.10");

        // 即使先前处于 idle 状态，通道失败也应进入 error 并记录失败冷却时间戳。
        svc.record_channel_error(dev, "对端主动断开逻辑路由");
        let failed = svc.device_states().into_iter().next().unwrap();
        assert_eq!(failed.auth_status, "error");
        let failed_at = failed
            .last_failed_at_ms
            .expect("失败时必须记录 last_failed_at_ms");
        let updated_at = failed.updated_at_ms;
        assert!(!failed.should_auto_connect(failed_at + 5_000));

        // 同 IP 重复 register_peer 不得覆盖 last_failed_at_ms 或无意义刷新 updated_at_ms。
        std::thread::sleep(Duration::from_millis(5));
        svc.register_peer(dev, "MockPhone", "192.0.2.10");
        let after_same_ip = svc.device_states().into_iter().next().unwrap();
        assert_eq!(after_same_ip.last_failed_at_ms, Some(failed_at));
        assert_eq!(after_same_ip.updated_at_ms, updated_at);
        assert!(!after_same_ip.should_auto_connect(failed_at + 10_000));

        // 对端切换到新 IP 时清除冷却时间戳，允许重新尝试建连。
        svc.register_peer(dev, "MockPhone", "192.0.2.20");
        let after_new_ip = svc.device_states().into_iter().next().unwrap();
        assert_eq!(after_new_ip.last_failed_at_ms, None);

        // mark_connecting 与 mark_data_channel_ready 均应清除 last_failed_at_ms。
        svc.record_channel_error(dev, "临时失败");
        assert!(svc.device_states()[0].last_failed_at_ms.is_some());
        svc.mark_connecting(dev);
        assert_eq!(svc.device_states()[0].last_failed_at_ms, None);

        svc.record_channel_error(dev, "再次失败");
        assert!(svc.device_states()[0].last_failed_at_ms.is_some());
        let _ = svc.mark_data_channel_ready(dev);
        assert_eq!(svc.device_states()[0].last_failed_at_ms, None);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn connect_and_authorize_propagates_errors_instead_of_returning_ok() {
        let root = std::env::temp_dir().join(format!(
            "remote-file-connect-err-{}",
            uuid::Uuid::new_v4()
        ));
        let svc = Arc::new(RemoteFileService::new("LOCAL001", &root));
        let dev = "AABBCCDD";

        // 无 peer_ip 时返回 Err，不再吞成 Ok。
        svc.register_peer(dev, "MockPhone", "");
        let offline_err = svc.connect_and_authorize(dev).unwrap_err().to_string();
        assert!(offline_err.contains("WLAN 互联会话"), "got: {offline_err}");

        // 通道失败写入 last_error 时返回 Err，不再吞成 Ok。
        svc.register_peer(dev, "MockPhone", "192.0.2.10");
        let svc_cb = svc.clone();
        svc.set_connect_handler(Arc::new(move |peer| {
            svc_cb.record_channel_failure(
                peer,
                "手机端拒绝通道 (status=52017)",
                Some(RemoteFileChannelBlock::Unsupported),
            );
        }));
        let err = svc.connect_and_authorize(dev).unwrap_err().to_string();
        assert!(err.contains("52017"), "got: {err}");
        assert_eq!(
            svc.device_states()[0].channel_block,
            Some(RemoteFileChannelBlock::Unsupported)
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn clear_account_state_resets_entire_remote_session() {
        let root = std::env::temp_dir().join(format!(
            "remote-file-clear-session-{}",
            uuid::Uuid::new_v4()
        ));
        let svc = RemoteFileService::new("LOCAL001", &root);
        let dev = "AABBCCDD";
        let connect_hits = Arc::new(AtomicU64::new(0));
        let hits_clone = Arc::clone(&connect_hits);
        svc.set_connect_handler(Arc::new(move |_| {
            hits_clone.fetch_add(1, Ordering::Relaxed);
        }));

        svc.register_peer(dev, "FixturePhone", "192.0.2.10");
        svc.auto_connect_if_needed(dev);
        assert_eq!(connect_hits.load(Ordering::Relaxed), 1);
        // 冷却期内二次调用被防抖拦截。
        svc.auto_connect_if_needed(dev);
        assert_eq!(connect_hits.load(Ordering::Relaxed), 1);

        let _ = svc.mark_data_channel_ready(dev);
        svc.enqueue_rpc(dev, build_rpc_get_path_info(1, "LOCAL001"));
        let search_payload = json!({
            "results": [{
                "path": "/sdcard/Download/fixture_report.pdf",
                "name": "fixture_report.pdf",
                "size": 512,
                "isDir": false
            }]
        })
        .to_string();
        assert_eq!(svc.ingest_search_result_json(dev, &search_payload).unwrap(), 1);
        assert!(svc.is_data_channel_ready(dev));
        assert!(!svc.device_states().is_empty());

        // 退登整表换代清零。
        svc.clear_account_state();

        assert!(svc.session.read().unwrap().devices.is_empty());
        assert!(svc.device_states().is_empty());
        assert!(!svc.is_data_channel_ready(dev));
        assert!(svc.drain_outbound_rpc(dev).is_empty());

        // 退登后防抖冷却也已清零，新账号可立即触发连接。
        svc.auto_connect_if_needed(dev);
        assert_eq!(connect_hits.load(Ordering::Relaxed), 2);
        let _ = std::fs::remove_dir_all(root);
    }
}
