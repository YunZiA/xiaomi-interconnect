//! 云业务视图数据与同步快照。

use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudQuotaView {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub gallery_used_bytes: u64,
    pub dc: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CloudFindDeviceView {
    pub fid: String,
    pub user_id: String,
    pub device_type: String,
    pub device_category: String,
    pub model_name: String,
    pub display_name: String,
    pub online: bool,
    pub battery_level: Option<i32>,
    pub battery_charging: bool,
    /// 设备上报电量的时间戳（毫秒），缺失时不采用位置更新时间替代。
    #[serde(default)]
    pub battery_update_time: Option<i64>,
    /// 旧缓存不记录充电字段是否缺失，无法确认时界面不应显示“未充电”。
    #[serde(default)]
    pub charging_known: bool,
    pub address: String,
    pub area: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub accuracy: Option<f64>,
    pub location_update_time: i64,
    pub can_ring: bool,
    pub can_stop_ring: bool,
    pub can_locate: bool,
    pub can_lost_mode: bool,
    pub default_component_id: i32,
    /// 仅用于本次状态查询。缓存不允许为新的响铃请求提供执行回执。
    #[serde(skip)]
    pub ring_receipts: Vec<FindRingReceipt>,
    /// 其他组件在线不能证明响铃组件在线。状态查询后重新选择，不复用缓存。
    #[serde(skip)]
    pub ring_component_online: bool,
    #[serde(default)]
    pub stop_ring_component_id: Option<i32>,
}

/// 保留可与本次云命令精确关联的状态。布尔值仅在明确有剩余时长或收到明确停止状态时有效。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindRingReceipt {
    pub message_id: String,
    pub component_id: i32,
    pub ringing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudTodoView {
    pub sync_id: String,
    pub e_tag: String,
    pub entity_id: i64,
    pub title: String,
    pub content: String,
    pub is_finish: bool,
    pub finish_time: i64,
    pub remind_time: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub sort_order: i64,
    /// 服务端原始记录，更新时保留桌面端不认识的字段；旧缓存缺少此字段时必须先同步。
    #[serde(default)]
    pub raw_record: Option<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudNoteFolderView {
    pub sync_id: String,
    pub sync_tag: String,
    pub name: String,
    pub modify_date: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudNoteView {
    pub sync_id: String,
    pub sync_tag: String,
    pub uuid: String,
    pub subject: String,
    pub content: String,
    pub snippet: String,
    pub folder_id: String,
    pub folder_name: String,
    pub note_type: String,
    pub create_date: i64,
    pub modify_date: i64,
    pub color_id: i32,
    pub sticky_time: i64,
    #[serde(default)]
    pub deleted_at: i64,
    /// 仅单篇详情或成功写入的完整记录可以用于编辑，列表摘要不能作为写入依据。
    #[serde(default)]
    pub full_entry: Option<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudAlbumView {
    pub album_id: String,
    pub tag: String,
    pub name: String,
    pub count: usize,
    pub updated_at: i64,
    pub is_system: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudMediaView {
    pub file_id: String,
    pub tag: String,
    pub file_name: String,
    pub media_type: String, // "image" | "video"
    pub mime_type: String,
    pub size: u64,
    pub sha1: String,
    pub group_id: String,
    pub album_name: String,
    pub date_taken: i64,
    pub date_modified: i64,
    pub duration: i64,
    #[serde(default)]
    pub delete_time: i64,
    pub small_thumb_url: String,
    pub large_thumb_url: String,
    pub local_thumb_path: Option<PathBuf>,
    /// 仅供当前同步预取使用，封装信息不经 IPC 传递。
    #[serde(skip)]
    pub(crate) thumb_info: Value,
    /// 受保护的缩略图只在当前会话传递，使用 Base64 限制 JSON 帧开销。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_thumb: Option<String>,
    pub local_download_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudTransferTaskView {
    pub task_id: String,
    pub file_name: String,
    pub size: u64,
    pub is_upload: bool,
    pub status: String, // "transferring" | "completed" | "failed"
    pub finished_at: i64,
    pub local_path: Option<PathBuf>,
}

/// 仅描述本轮同步。沿用旧快照的 `sync_errors` 模块名列表，新增字段缺失时不推断失败原因。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudSyncErrors {
    #[serde(rename = "sync_errors")]
    pub modules: Vec<String>,
    /// 需要可信设备验证的模块，不包含仅要求调整请求头的模块。
    pub e2ee_modules: Vec<String>,
    /// 至少一个失败模块沿用了当前账号的非空数据。
    pub retained_cache: bool,
    /// 本轮未取得加密状态，普通内容只能沿用同账号旧缓存，禁止用本轮结果覆盖磁盘。
    #[serde(default)]
    pub(crate) content_unconfirmed: bool,
}

/// 同一账号内，只有相同的可读状态才可合并本地编辑或复用预览。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CloudContentScope {
    #[default]
    Plain,
    Locked,
    Authorized(u64),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CloudSnapshot {
    pub user_id: String,
    pub synced_at_ms: i64,
    /// 受保护快照仅供当前会话展示，禁止序列化到普通磁盘缓存。
    pub e2ee_enabled: bool,
    /// 仅已授权的快照携带本次授权的随机标识，普通缓存和锁定状态均为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) authorization_id: Option<u64>,
    pub quota: CloudQuotaView,
    pub find_devices: Vec<CloudFindDeviceView>,
    pub todos: Vec<CloudTodoView>,
    pub note_folders: Vec<CloudNoteFolderView>,
    pub notes: Vec<CloudNoteView>,
    pub albums: Vec<CloudAlbumView>,
    pub medias: Vec<CloudMediaView>,
    #[serde(default)]
    pub deleted_notes: Vec<CloudNoteView>,
    #[serde(default)]
    pub deleted_medias: Vec<CloudMediaView>,
    #[serde(default)]
    pub transfers: Vec<CloudTransferTaskView>,
    #[serde(flatten)]
    pub sync_errors: CloudSyncErrors,
}

impl CloudSnapshot {
    /// 缺少授权标识的受保护结果不能用于恢复编辑器，关闭提示也不会解锁。
    pub(crate) fn content_scope(&self) -> CloudContentScope {
        if !self.sync_errors.e2ee_modules.is_empty() {
            CloudContentScope::Locked
        } else if let Some(id) = self.authorization_id {
            CloudContentScope::Authorized(id)
        } else if self.e2ee_enabled {
            CloudContentScope::Locked
        } else {
            CloudContentScope::Plain
        }
    }

    /// 一次授权覆盖所有内容业务，任一分支发现失效都要撤回其他分支已返回的明文。
    pub(crate) fn lock_content(&mut self) {
        self.clear_content();
        self.e2ee_enabled = true;
        self.authorization_id = None;
        for name in ["待办", "笔记", "已删除笔记", "相册", "已删除相册"] {
            let errors = &mut self.sync_errors;
            if !errors.modules.iter().any(|m| m == name) {
                errors.modules.push(name.into());
            }
            if !errors.e2ee_modules.iter().any(|m| m == name) {
                errors.e2ee_modules.push(name.into());
            }
        }
    }

    /// 授权失效时，独立的配额与查找设备仍可使用。
    pub(crate) fn clear_content(&mut self) {
        self.todos.clear();
        self.note_folders.clear();
        self.notes.clear();
        self.deleted_notes.clear();
        self.albums.clear();
        self.medias.clear();
        self.deleted_medias.clear();
        self.transfers.clear();
    }
}
