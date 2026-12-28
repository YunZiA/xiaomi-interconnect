//! 跨平台 GitHub Release / Nightly 自动更新引擎。
//!
//! 职责边界：
//! - 纯宿主基础设施层，不依赖 `runtime`、`services` 或 `gpui_app`；
//! - 统一维护项目开源元数据、构建身份解析、双通道新旧判定、清单拉取（含 404 API 回退）、
//!   流式下载与 `SHA-256` 校验，以及按平台安装所有权分流的原子替换与回滚逻辑。

pub mod fetch;
pub mod installer;
pub mod version;
pub mod zip_extract;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// 项目 GitHub 仓库展示文本。
pub const PROJECT_REPO_DISPLAY: &str = "github.com/YunZiA/xiaomi-interconnect";
/// 项目 GitHub 仓库地址。
pub const PROJECT_REPO_URL: &str = "https://github.com/YunZiA/xiaomi-interconnect";
/// 项目 GitHub Releases 页面地址。
pub const PROJECT_RELEASES_URL: &str = "https://github.com/YunZiA/xiaomi-interconnect/releases";
/// 项目开源许可证展示名称。
pub const PROJECT_LICENSE_NAME: &str = "GNU AGPL-3.0-only";
/// 项目开源许可证文件地址。
pub const PROJECT_LICENSE_URL: &str =
    "https://github.com/YunZiA/xiaomi-interconnect/blob/main/LICENSE";
/// 项目作者名称。
pub const PROJECT_AUTHOR_NAME: &str = "YunZiA";
/// 项目作者 GitHub 主页地址。
pub const PROJECT_AUTHOR_URL: &str = "https://github.com/YunZiA";
/// 项目 GitHub 代码贡献者列表地址。
pub const PROJECT_CONTRIBUTORS_URL: &str =
    "https://github.com/YunZiA/xiaomi-interconnect/graphs/contributors";

/// 更新通道。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    /// 正式版（GitHub Latest Release）。
    #[default]
    Release,
    /// 每夜预览版（GitHub 滚动 `nightly` Pre-release）。
    Nightly,
}

impl UpdateChannel {
    /// 返回界面展示名称。
    pub fn label(self) -> &'static str {
        match self {
            Self::Release => crate::i18n::tr("正式版", "Stable"),
            Self::Nightly => "Nightly",
        }
    }

    /// 返回该通道默认的后台自动下载策略。
    ///
    /// 正式版默认开启后台静默预下载；Nightly 迭代频繁，默认关闭以免频繁消耗流量，用户可手动开启。
    pub const fn default_auto_download(self) -> bool {
        matches!(self, Self::Release)
    }

    /// 按当前运行二进制的 `CLIPBOARD_SYNC_BUILD_ID` 推断首次启动的默认通道。
    pub fn default_for_build_id(app_version: &str, build_id: &str) -> Self {
        match version::BuildIdentity::parse(app_version, build_id).flavor {
            version::InstalledFlavor::Nightly { .. } => Self::Nightly,
            version::InstalledFlavor::Release { .. }
            | version::InstalledFlavor::DevSource { .. } => Self::Release,
        }
    }
}

/// 当前安装形态支持的更新安装能力。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstallCapability {
    /// 支持应用内原子替换并自动重启（macOS 可写 `.app`、Windows 可写便携目录、Linux `$APPIMAGE` / `~/.local/opt`）。
    InAppRestart,
    /// 系统受管只读目录或只读挂载卷：下载并校验安装包后交给系统打开。
    OpenDownloadedPackage,
}

/// 远端版本相对于本地版本的更新语义。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateAvailabilityKind {
    /// 常规新版本升级（可触发未读红点与后台自动下载）。
    Upgrade,
    /// 当前运行 Nightly 预览版，用户切换到正式版通道且远端正式版主版本号不高于当前开发基线，
    /// 仅作为显式手动“切回稳定版”入口，不触发红点或自动下载。
    ChannelRollback,
}

/// 清单中附带的近期历史正式版日志条目（用于跨版本升级时补齐中间版本说明）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalReleaseNote {
    pub version: String,
    #[serde(default)]
    pub published_at_utc: String,
    #[serde(default)]
    pub notes_markdown: String,
}

/// 单类变更分组（如「新增」「修复」「优化」「更新」）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteCategoryGroup {
    /// 分类标题（`"新增"` / `"修复"` / `"优化"` / `"更新"`）。
    pub category: String,
    /// 已清洗的变更条目文本（不含前导 `- ` 或裸 `feat(scope):` 代码前缀）。
    pub items: Vec<String>,
}

/// 单个版本的更新日志块（单版本升级时仅 1 块，跨多版本升级时按从新到旧排列多块）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionNoteBlock {
    /// 版本号展示标题（如 `"v0.3.0"` 或 `"v0.1.0-nightly.20261226.da220f1"`）。
    pub version_label: String,
    /// 按类别归组的变更列表。
    pub groups: Vec<NoteCategoryGroup>,
    /// 超出摘要长度的条目数，完整内容可通过弹窗中的发布说明查看。
    #[serde(default)]
    pub omitted_count: usize,
}

/// 远端 `update-manifest.json` 对应的静态清单结构。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub channel: UpdateChannel,
    pub base_version: String,
    pub release_version: String,
    pub tag: String,
    pub build_id: String,
    pub git_sha: String,
    pub published_at_utc: String,
    pub html_url: String,
    #[serde(default)]
    pub notes_markdown: String,
    #[serde(default)]
    pub recent_releases: Vec<HistoricalReleaseNote>,
    #[serde(default)]
    pub assets: Vec<UpdateAssetSpec>,
}

/// 清单中的单个平台安装包条目。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAssetSpec {
    pub name: String,
    pub platform: String,
    pub kind: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

/// 已匹配当前平台并可展示/下载的目标更新信息。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableUpdate {
    pub channel: UpdateChannel,
    pub availability: UpdateAvailabilityKind,
    pub release_version: String,
    pub base_version: String,
    pub build_id: String,
    pub git_sha: String,
    pub published_at: String,
    pub html_url: String,
    #[serde(default)]
    pub release_notes: Vec<VersionNoteBlock>,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_sha256: String,
    pub asset_size: u64,
    pub capability: InstallCapability,
}

/// 更新状态机当前阶段。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdaterPhase {
    /// 尚未检查或空闲。
    #[default]
    Idle,
    /// 正在向 GitHub 查询更新清单。
    Checking,
    /// 已检查且当前已是最新。
    UpToDate,
    /// 所选通道在远端尚无已发布的构建（例如尚未首次发布 `nightly`）。
    NoPublishedRelease,
    /// 检测到可安装版本或可切回稳定版。
    Available(AvailableUpdate),
    /// 正在后台流式下载安装包。
    Downloading {
        target: AvailableUpdate,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    /// 安装包已下载并通过 `SHA-256` 校验，等待重启替换或打开安装。
    ReadyToInstall {
        target: AvailableUpdate,
        staged_path: PathBuf,
        install_command_hint: Option<String>,
    },
    /// 检查或下载失败。
    Error {
        message: String,
        fallback_url: String,
    },
}

impl UpdaterPhase {
    /// 仅在可以查看版本、跟踪下载或执行安装时有目标，检查失败不会沿用旧目标。
    pub(crate) fn target(&self) -> Option<&AvailableUpdate> {
        match self {
            Self::Available(target)
            | Self::Downloading { target, .. }
            | Self::ReadyToInstall { target, .. } => Some(target),
            Self::Idle | Self::Checking | Self::UpToDate | Self::NoPublishedRelease
            | Self::Error { .. } => None,
        }
    }
}

/// 暴露给应用层与 GPUI 的单源更新视图快照。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdaterView {
    pub channel: UpdateChannel,
    pub installed_is_nightly: bool,
    pub installed_is_dev_source: bool,
    pub auto_check_enabled: bool,
    pub auto_download_enabled: bool,
    pub ignored_build_id: Option<String>,
    pub last_checked_unix_ms: Option<i64>,
    pub phase: UpdaterPhase,
}

impl Default for UpdaterView {
    fn default() -> Self {
        Self {
            channel: UpdateChannel::Release,
            installed_is_nightly: false,
            installed_is_dev_source: false,
            auto_check_enabled: true,
            auto_download_enabled: true,
            ignored_build_id: None,
            last_checked_unix_ms: None,
            phase: UpdaterPhase::Idle,
        }
    }
}

impl UpdaterView {
    /// 是否应在侧栏设置入口与「关于」分页上展示未读更新圆点。
    pub fn has_unread_badge(&self) -> bool {
        if self.installed_is_dev_source {
            return false;
        }
        match &self.phase {
            UpdaterPhase::ReadyToInstall { target, .. } | UpdaterPhase::Available(target) => {
                target.availability == UpdateAvailabilityKind::Upgrade
                    && self.ignored_build_id.as_deref() != Some(target.build_id.as_str())
            }
            _ => false,
        }
    }
}

/// 执行更新应用动作后的结果，供守护进程决定是否立即优雅退出。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyAction {
    /// 已安排原地替换并拉起新实例，调用方需立即触发守护进程退出。
    RestartScheduled,
    /// 已调用系统打开下载好的安装包或所在目录，守护进程保持运行。
    OpenedExternal(PathBuf),
}

/// 暂存目录元数据（用于守护进程重启前或重开设置面板时复用已校验的更新包）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedUpdateMeta {
    pub target: AvailableUpdate,
    pub staged_path: PathBuf,
    pub install_command_hint: Option<String>,
}

/// 解析 `<data_dir>/updates/staging` 目录路径。
pub fn staging_dir(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("updates").join("staging")
}

/// 清理已生效更新遗留的 `.exe.old` 与暂存文件。
pub fn cleanup_after_update(data_dir: &std::path::Path, current_build_id: &str) {
    installer::cleanup_after_update(data_dir, current_build_id);
}
