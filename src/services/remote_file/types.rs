//! 远程文件设备、目录项及分类模型。

use super::*;

/// 远程文件分类枚举（对应 `MediaTools.java:28-33`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteFileCategory {
    All = 0,
    Image = 1,
    Video = 2,
    Document = 3,
    Audio = 4,
    Archive = 5,
}

impl RemoteFileCategory {
    pub fn from_type_code(code: i32) -> Self {
        match code {
            1 => Self::Image,
            2 => Self::Video,
            3 => Self::Document,
            4 => Self::Audio,
            5 => Self::Archive,
            _ => Self::All,
        }
    }

    pub fn type_code(self) -> i32 {
        self as i32
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部文件",
            Self::Image => "图片",
            Self::Video => "视频",
            Self::Document => "文档",
            Self::Audio => "音频",
            Self::Archive => "压缩包",
        }
    }

    pub fn infer_from_path_or_mime(path: &str, mime: &str) -> Self {
        let lower_mime = mime.to_ascii_lowercase();
        if lower_mime.starts_with("image/") {
            return Self::Image;
        }
        if lower_mime.starts_with("video/") {
            return Self::Video;
        }
        if lower_mime.starts_with("audio/") {
            return Self::Audio;
        }
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "dng" | "raw" => {
                Self::Image
            }
            "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "3gp" | "ts" => Self::Video,
            "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "opus" | "wma" => Self::Audio,
            "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "pdf" | "wps" | "txt" | "md"
            | "csv" | "json" | "xml" | "epub" => Self::Document,
            "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "apk" | "iso" => Self::Archive,
            _ => Self::All,
        }
    }
}

/// 当前激活或可用的远程文件引擎类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteFileEngineKind {
    /// `com.milink.service` 动态拉起的 `IMiDfs` / Samba (`smbd`) + 系统原生挂载/直连。
    MiDfsSmb,
    /// `com.milink.service:DistributedFile` RPC + `DistributedFileServer` MediaStore SQLite/分类流。
    MilinkDistributedRpc,
    /// `com.xiaomi.mirror` Channel `65538` 远程 `ContentProvider` + FUSE 随机读写代理。
    MirrorContentResolver,
    /// `com.xiaomi.mirror` `/api/1.0/*` 跨屏单文件流式 GET 与 POST 原地写回。
    MirrorResourceApi,
    /// 兼容旧版本的缓存来源标识，当前不再执行未绑定设备的 ADB 操作。
    AdbFallback,
}

impl RemoteFileEngineKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::MiDfsSmb => "MiDFS 原生文件服务 (SMB)",
            Self::MilinkDistributedRpc => "互联互通 DistributedFile 索引通道",
            Self::MirrorContentResolver => "妙享 Channel 65538 ContentProvider 代理",
            Self::MirrorResourceApi => "妙享 /api/1.0/* 流式读写通道",
            Self::AdbFallback => "ADB / 本地索引兜底通道",
        }
    }
}

/// 手机存储卷容量信息（对应 `com.xiaomi.dist.file.service.rpc.PathInfo`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteStoragePathInfo {
    #[serde(rename = "mType", alias = "type", default)]
    pub path_type: i32,
    #[serde(rename = "mDiskName", alias = "diskName", default)]
    pub disk_name: String,
    #[serde(rename = "mAbsolutePath", alias = "absolutePath", default)]
    pub absolute_path: String,
    #[serde(rename = "mTotalSize", alias = "totalSize", default)]
    pub total_size: u64,
    #[serde(rename = "mAvailableSize", alias = "availableSize", default)]
    pub available_size: u64,
}

/// 手机端 `DFSManager` 动态生成的 Samba 认证凭据（对应 `SambaUserInfo.java`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSambaUserInfo {
    #[serde(rename = "mUserName", alias = "userName", default)]
    pub user_name: String,
    #[serde(rename = "mPassword", alias = "password", default)]
    pub password: String,
    #[serde(rename = "mPort", alias = "port", default)]
    pub port: u16,
    #[serde(rename = "mSambaRoot", alias = "sambaRoot", default)]
    pub samba_root: Option<String>,
    #[serde(rename = "mSambaRootList", alias = "sambaRootList", default)]
    pub samba_root_list: Vec<String>,
    #[serde(rename = "mUploadPath", alias = "uploadPath", default)]
    pub upload_path: Option<String>,
}

impl RemoteSambaUserInfo {
    /// 获取默认共享名（手机端 `smbd` 默认共享根目录名通常为 `"sdcard"` 或 `mSambaRoot`），统一去除首尾斜杠。
    pub fn effective_share_name(&self) -> &str {
        self.samba_root
            .as_deref()
            .map(|s| s.trim().trim_matches('/'))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.samba_root_list
                    .first()
                    .map(|s| s.trim().trim_matches('/'))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("sdcard")
    }

    pub fn effective_port(&self) -> u16 {
        if self.port > 0 {
            self.port
        } else {
            445
        }
    }

    pub fn smb_url(&self, peer_ip: &str) -> String {
        let port = self.effective_port();
        let share = self.effective_share_name();
        if port == 445 {
            format!("smb://{}@{}/{}", self.user_name, peer_ip, share)
        } else {
            format!("smb://{}@{}:{}/{}", self.user_name, peer_ip, port, share)
        }
    }
}

/// 统一远程文件/目录条目模型（融合 SMB、MediaStore SQLite、Mirror ContentProvider 与 ADB）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFileEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub parent_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_at: i64,
    pub mime_type: String,
    pub category: RemoteFileCategory,
    pub source_engine: RemoteFileEngineKind,
    /// 若来自 `/api/1.0/*` 或 `65538` 通道，保存原始远端 URL 以便直读与 POST 原地写回。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_resource_url: Option<String>,
    /// 本机已缓存或已挂载对应的本地路径（如果存在）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_cache_path: Option<String>,
}

/// 暂停当前设备自动建连的原因。用户手动重连时重新探测，不把本次结果当作机型能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteFileChannelBlock {
    /// 对端没有注册请求的服务，可能随手机设置或互联服务版本变化。
    Unregistered,
    /// 对端不支持请求的协议或通道。
    Unsupported,
}

/// 单个设备的远程文件管理会话状态快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteDeviceFileState {
    pub device_id: String,
    pub device_name: String,
    pub peer_ip: String,
    pub active_engine: Option<RemoteFileEngineKind>,
    pub available_engines: Vec<RemoteFileEngineKind>,
    pub auth_status: String,
    pub storage_info: Vec<RemoteStoragePathInfo>,
    pub samba_info: Option<RemoteSambaUserInfo>,
    pub local_mount_path: Option<String>,
    /// 仅授权目录查询成功可置为 true。未验证为 None，明确拒绝为 false。
    pub mirror_65538_supported: Option<bool>,
    /// 仅在当前账号会话内生效。None 表示自动连接只受挂载、授权状态和冷却时间约束。
    #[serde(skip)]
    pub(crate) channel_block: Option<RemoteFileChannelBlock>,
    pub indexed_file_count: usize,
    pub last_error: Option<String>,
    /// 最近一次通道连接失败的毫秒时间戳，用于自动重连冷却判断（不被同 IP 的 `register_peer` 覆盖）。
    #[serde(default)]
    pub last_failed_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

impl Default for RemoteDeviceFileState {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            device_name: String::new(),
            peer_ip: String::new(),
            active_engine: None,
            available_engines: Vec::new(),
            auth_status: "idle".to_string(),
            storage_info: Vec::new(),
            samba_info: None,
            local_mount_path: None,
            mirror_65538_supported: None,
            channel_block: None,
            indexed_file_count: 0,
            last_error: None,
            last_failed_at_ms: None,
            updated_at_ms: 0,
        }
    }
}

/// 临时连接失败后重新进入远程文件页面允许自动恢复的冷却时间（毫秒）。
pub const AUTO_RECONNECT_ERROR_COOLDOWN_MS: i64 = 30_000;

impl RemoteDeviceFileState {
    /// 页面查询只对空闲或临时失败且冷却结束的设备发起连接。被暂停的设备仍可手动重试。
    pub fn should_auto_connect(&self, now_ms: i64) -> bool {
        if self.samba_info.is_some() || self.channel_block.is_some() {
            return false;
        }
        if self.auth_status == "error" || self.last_failed_at_ms.is_some() {
            let failed_at = self.last_failed_at_ms.unwrap_or(self.updated_at_ms);
            if now_ms.saturating_sub(failed_at) < AUTO_RECONNECT_ERROR_COOLDOWN_MS {
                return false;
            }
            return matches!(self.auth_status.as_str(), "idle" | "error");
        }
        self.auth_status == "idle"
    }
}
