//! IPC 强类型线路协议定义。
//!
//! 所有跨进程请求、应答与服务端推送事件均使用强类型枚举编码，
//! 通过 [`TypedRpc`] 与 `define_domain_rpc!` 在编译期绑定每条请求结构体、领域子枚举、
//! 无载荷诊断标识 `(Operation, CommandName)` 以及期望的 [`RpcResponse`] 解包类型，
//! 不引入动态 JSON 对象或字符串分发器，确保与 `application_api` 领域模型单源一致。

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::application_api::{
    AcceptedTransfers, AccountState, AppError, AppResult, ClipboardItemView, ClipboardState,
    CloudContentScope, CloudFindDeviceView, CloudMediaView, CloudNoteView, CloudPeerOptions,
    CloudSnapshot, CloudTodoView, DeviceMode, DeviceState, FindCommand, HistoryRead, HotspotState,
    LoginAction, LoginOutcome, MiShareTransferView, MirrorNavigation, MirrorSnapshot,
    NetworkAdvancedSettings, NotificationCategory, NotificationState, QrCodeChallenge,
    QrImageFormat, QrWaitOutcome, RelayState, RemoteDeviceFileState, RemoteFileCategory,
    RemoteFileEntry, RingState, SessionId, SettingsState, TransferPreferences, Update,
    UpdateChannel, UpdaterApplyOutcome, UpdaterState, WifiDirectMode, WifiSelfTestReport,
};
use crate::application_events::commands::{CommandName, Operation};
use crate::application_events::Domain;
use crate::services::micloud::{CloudAlbumView, CloudNoteFolderView, CloudTransferTaskView};

/// 接入守护进程 IPC 的客户端角色。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum ClientRole {
    /// 主桌面工作台界面进程，接收领域变更与窗口激活推送。
    Ui,
    /// 短生命周期启动器进程，仅用于探测或转发激活请求。
    Launcher,
    /// 独立互传确认弹窗进程，订阅相关状态并回传确认结果。
    ConfirmWindow,
    /// 独立投屏渲染窗口进程。
    MirrorWindow,
}

/// 跨进程传输的顶层帧消息。
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum WireMessage {
    /// 客户端连接建立后的首帧握手。
    Hello {
        build_id: String,
        role: ClientRole,
    },
    /// 服务端握手应答，携带构建标识与初始元数据快照。
    HelloAck {
        build_id: String,
        data_dir: PathBuf,
        account_generation: u64,
        current_uid: Option<String>,
        history_ttl_seconds: i32,
        mishare_save_dir: PathBuf,
        #[serde(default)]
        language: crate::i18n::LanguagePreference,
        server_pid: u32,
    },
    /// 客户端发起的强类型 RPC 请求。
    Request {
        id: u64,
        /// 老客户端缺省，由接收端生成。仅供日志关联，不能参与路由或授权。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace: Option<crate::host::logging::Trace>,
        op: RpcRequest,
    },
    /// 服务端针对指定请求编号返回的强类型结果。
    Response {
        id: u64,
        result: AppResult<RpcResponse>,
    },
    /// 服务端主动推送的异步事件。
    Event(ServerEvent),
}

/// 服务端推送至主界面的外部互传待发送批次。
/// `append == true` 表示该批属于上一轮多选唤起的续传批次，UI 应去重追加而非覆盖。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExternalMiShareSend {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) append: bool,
}

impl From<Vec<PathBuf>> for ExternalMiShareSend {
    fn from(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            append: false,
        }
    }
}

/// 服务端向已连接客户端推送的事件。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ServerEvent {
    /// 业务领域缓存失效通知；`Domain::Transfer` 可附带增量任务号列表。
    DomainChanged {
        domain: Domain,
        tasks: Option<Vec<String>>,
    },
    /// 账号代次或高频只读配置的实时同步快照。
    StateSync {
        account_generation: u64,
        current_uid: Option<String>,
        history_ttl_seconds: i32,
        mishare_save_dir: PathBuf,
        #[serde(default)]
        language: crate::i18n::LanguagePreference,
    },
    /// 通知主界面进程置前并激活主窗口。
    ActivateWindow,
    /// 投屏触发的跨端本机认证（Touch ID）起止守卫，供 macOS 主窗口维持原层级不被系统误抬升。
    MirrorUnlockGuard { active: bool },
    /// 通知主界面进程进入互传页并暂存待发送的外部文件路径。
    /// `append == true` 表示该批属于上一轮多选唤起的续传批次，UI 应去重追加而非覆盖。
    OpenMiShareSend {
        paths: Vec<PathBuf>,
        #[serde(default)]
        append: bool,
    },
    /// 通知客户端守护进程即将退出。
    Shutdown,
}

/// 布尔类系统设置的强类型键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum BoolSettingKey {
    Notifications,
    NotificationCategory(NotificationCategory),
    TrayFlash,
    CrossDeviceFlow,
    NotificationRelay,
    MirrorRelay,
    SpoofAsPad,
    HistoryPersistence,
    Autostart,
    WindowsContextMenu,
    WindowsSendTo,
    ClipboardSync,
}

/// 对应 `CloudSession` 简单云命令集合的强类型操作枚举。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CloudSimpleOp {
    CreateAlbum { name: String },
    DeleteAlbum { id: String, tag: String },
    DeleteMedia { id: String, tag: String },
    RecoverMedia { id: String, tag: String },
    PurgeMedia { id: String, tag: String },
    GetNoteDetail { id: String },
    GetNoteImage { id: String },
    GetMediaThumbnail { id: String },
    UploadNoteImage { data: String },
    DeleteNoteOrFolder { id: String, tag: String },
    CreateNoteFolder { name: String },
    RestoreNote { id: String },
    PurgeNoteOrFolder { id: String, tag: String },
    CreateTodo { title: String },
    DeleteTodo { id: String, tag: String },
}

/// 请求与应答的编译期关联契约：消除调用点手写 `match RpcResponse` 与协议失配样板。
pub(crate) trait TypedRpc: Into<RpcRequest> {
    type Output;

    /// 将服务端返回的 [`RpcResponse`] 解包为当前请求声明的强类型输出。
    fn decode_response(resp: RpcResponse) -> AppResult<Self::Output>;
}

#[inline]
fn unexpected_ipc_response() -> AppError {
    AppError::Internal("ipc_protocol_mismatch".into())
}

/// 声明一个领域的强类型 RPC 子枚举、逐请求结构体、`TypedRpc` 实现以及无载荷诊断映射。
macro_rules! define_domain_rpc {
    (
        $(#[$enum_meta:meta])*
        enum $DomainEnum:ident in mod $mod_name:ident => RpcRequest::$TopVariant:ident {
            $(
                $(#[$var_meta:meta])*
                $Variant:ident $( { $( $(#[$field_meta:meta])* $field:ident : $field_ty:ty ),* $(,)? } )?
                    [$op:expr, $cmd:expr] => $Output:ty {
                        $resp_pat:pat => $resp_expr:expr
                    }
            ),* $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        #[derive(Clone, Debug, Serialize, Deserialize)]
        pub(crate) enum $DomainEnum {
            $(
                $(#[$var_meta])*
                $Variant $( { $( $(#[$field_meta])* $field: $field_ty ),* } )?,
            )*
        }

        impl $DomainEnum {
            /// 返回该请求对应的无载荷诊断操作分组与命令名。
            pub(crate) fn identity(&self) -> (Operation, CommandName) {
                match self {
                    $(
                        Self::$Variant { .. } => ($op, $cmd),
                    )*
                }
            }
        }

        impl From<$DomainEnum> for RpcRequest {
            fn from(req: $DomainEnum) -> Self {
                Self::$TopVariant(req)
            }
        }

        pub(crate) mod $mod_name {
            #[allow(unused_imports)]
            use super::*;

            $(
                define_domain_rpc!(@req_struct
                    $(#[$var_meta])*
                    $DomainEnum, $TopVariant, $Variant
                    $( { $( $(#[$field_meta])* $field : $field_ty ),* } )?
                    => $Output { $resp_pat => $resp_expr }
                );
            )*
        }
    };

    (@req_struct
        $(#[$var_meta:meta])*
        $DomainEnum:ident, $TopVariant:ident, $Variant:ident
        => $Output:ty { $resp_pat:pat => $resp_expr:expr }
    ) => {
        $(#[$var_meta])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub(crate) struct $Variant;

        impl From<$Variant> for super::$DomainEnum {
            fn from(_: $Variant) -> Self {
                Self::$Variant
            }
        }

        impl From<$Variant> for super::RpcRequest {
            fn from(req: $Variant) -> Self {
                Self::$TopVariant(req.into())
            }
        }

        impl super::TypedRpc for $Variant {
            type Output = $Output;

            fn decode_response(resp: super::RpcResponse) -> super::AppResult<Self::Output> {
                #[allow(unreachable_patterns)]
                match resp {
                    $resp_pat => Ok($resp_expr),
                    _ => Err(super::unexpected_ipc_response()),
                }
            }
        }
    };

    (@req_struct
        $(#[$var_meta:meta])*
        $DomainEnum:ident, $TopVariant:ident, $Variant:ident
        { $( $(#[$field_meta:meta])* $field:ident : $field_ty:ty ),* }
        => $Output:ty { $resp_pat:pat => $resp_expr:expr }
    ) => {
        $(#[$var_meta])*
        #[derive(Clone, Debug)]
        pub(crate) struct $Variant {
            $(
                $(#[$field_meta])*
                pub(crate) $field: $field_ty,
            )*
        }

        impl From<$Variant> for super::$DomainEnum {
            fn from(req: $Variant) -> Self {
                Self::$Variant {
                    $($field: req.$field,)*
                }
            }
        }

        impl From<$Variant> for super::RpcRequest {
            fn from(req: $Variant) -> Self {
                Self::$TopVariant(req.into())
            }
        }

        impl super::TypedRpc for $Variant {
            type Output = $Output;

            fn decode_response(resp: super::RpcResponse) -> super::AppResult<Self::Output> {
                #[allow(unreachable_patterns)]
                match resp {
                    $resp_pat => Ok($resp_expr),
                    _ => Err(super::unexpected_ipc_response()),
                }
            }
        }
    };
}

/// 覆盖全部 14 个分层领域（统一领域读取 + 13 个业务与系统控制域）的强类型 RPC 请求。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum RpcRequest {
    /// 统一领域读取入口。
    ReadDomain(ReadDomainRpc),
    /// 账号领域。
    Account(AccountRpc),
    /// 设备领域。
    Device(DeviceRpc),
    /// 剪贴板领域。
    Clipboard(ClipboardRpc),
    /// 互传领域。
    Transfer(TransferRpc),
    /// 投屏领域。
    Mirror(MirrorRpc),
    /// 远程文件领域。
    RemoteFile(RemoteFileRpc),
    /// 通知与中继领域。
    Notification(NotificationRpc),
    /// 查找响铃领域。
    Ring(RingRpc),
    /// 便携热点领域。
    Hotspot(HotspotRpc),
    /// 云服务领域。
    Cloud(CloudRpc),
    /// 设置领域。
    Settings(SettingsRpc),
    /// 自动更新领域。
    Updater(UpdaterRpc),
    /// 系统与诊断控制领域。
    System(SystemRpc),
}

impl RpcRequest {
    /// 返回该请求对应的无载荷诊断操作分组与命令名。
    pub(crate) fn identity(&self) -> (Operation, CommandName) {
        match self {
            Self::ReadDomain(req) => req.identity(),
            Self::Account(req) => req.identity(),
            Self::Device(req) => req.identity(),
            Self::Clipboard(req) => req.identity(),
            Self::Transfer(req) => req.identity(),
            Self::Mirror(req) => req.identity(),
            Self::RemoteFile(req) => req.identity(),
            Self::Notification(req) => req.identity(),
            Self::Ring(req) => req.identity(),
            Self::Hotspot(req) => req.identity(),
            Self::Cloud(req) => req.identity(),
            Self::Settings(req) => req.identity(),
            Self::Updater(req) => req.identity(),
            Self::System(req) => req.identity(),
        }
    }
}

define_domain_rpc! {
    /// 统一领域读取请求集合。
    enum ReadDomainRpc in mod read_domain_rpc => RpcRequest::ReadDomain {
        /// 读取指定领域的状态快照或增量更新。
        Read {
            domain: Domain,
            tasks: Option<Vec<String>>,
            history: HistoryRead,
        } [Operation::ReadDomain, CommandName::ReadDomain] => Update {
            RpcResponse::Update(update) => update
        },
    }
}

define_domain_rpc! {
    /// 账号领域 RPC 请求集合。
    enum AccountRpc in mod account_rpc => RpcRequest::Account {
        Snapshot [Operation::Account, CommandName::AccountSnapshot] => AccountState {
            RpcResponse::AccountState(state) => state
        },
        RefreshProfile [Operation::Account, CommandName::AccountRefreshProfile] => () {
            RpcResponse::Unit => ()
        },
        Logout [Operation::Logout, CommandName::AccountLogout] => () {
            RpcResponse::AccountLoggedOut { .. } => ()
        },
        LoginSubmit {
            session_id: u64,
            generation: u64,
            action: LoginAction,
            account: String,
            secret: String,
            remember: bool,
        } [Operation::Login, CommandName::AccountLoginSubmit] => LoginOutcome {
            RpcResponse::LoginOutcome { outcome, .. } => outcome
        },
        QrLoginStart {
            session_id: u64,
            generation: u64,
        } [Operation::Login, CommandName::AccountQrLoginStart] => QrCodeChallenge {
            RpcResponse::QrCodeChallenge {
                image_bytes,
                image_format,
                expires_in,
            } => QrCodeChallenge {
                image_bytes: Arc::from(image_bytes),
                image_format,
                expires_in,
            }
        },
        QrLoginWait {
            session_id: u64,
            generation: u64,
        } [Operation::Login, CommandName::AccountQrLoginWait] => QrWaitOutcome {
            RpcResponse::QrWaitOutcome { outcome, .. } => outcome
        },
        QrLoginCancel {
            session_id: u64,
        } [Operation::Login, CommandName::AccountQrLoginCancel] => () {
            RpcResponse::Unit => ()
        },
        MigrateSavedLogin [Operation::Account, CommandName::AccountMigrateSavedLogin] => () {
            RpcResponse::Unit => ()
        },
        LoadSavedLoginMetadata [Operation::Account, CommandName::AccountLoadSavedLoginMetadata] => (String, bool) {
            RpcResponse::SavedLoginMetadata { account, remember } => (account, remember)
        },
        LoadSavedLoginCredentials [Operation::Account, CommandName::AccountLoadSavedLoginCredentials] => (String, String, bool) {
            RpcResponse::SavedLoginCredentials {
                account,
                secret,
                remember,
            } => (account, secret, remember)
        },
        ForgetSavedPassword {
            account: String,
        } [Operation::Account, CommandName::AccountForgetSavedPassword] => () {
            RpcResponse::Unit => ()
        },
    }
}

define_domain_rpc! {
    /// 设备领域 RPC 请求集合。
    enum DeviceRpc in mod device_rpc => RpcRequest::Device {
        Refresh [Operation::Discovery, CommandName::DeviceRefresh] => () {
            RpcResponse::Unit => ()
        },
        CloudPeers {
            target: String,
            change: Option<(String, Option<String>)>,
        } [Operation::Device, CommandName::DeviceCloudPeers] => CloudPeerOptions {
            RpcResponse::CloudPeerOptions(options) => options
        },
        Snapshot [Operation::Device, CommandName::DeviceSnapshot] => DeviceState {
            RpcResponse::DeviceState(state) => state
        },
    }
}

define_domain_rpc! {
    /// 剪贴板领域 RPC 请求集合。
    enum ClipboardRpc in mod clipboard_rpc => RpcRequest::Clipboard {
        HistoryPage {
            read: HistoryRead,
        } [Operation::Clipboard, CommandName::ClipboardHistoryPage] => ClipboardState {
            RpcResponse::ClipboardState(page) => page
        },
        WriteText {
            text: String,
        } [Operation::Clipboard, CommandName::ClipboardWriteText] => () {
            RpcResponse::Unit => ()
        },
        CopyItem {
            item: ClipboardItemView,
        } [Operation::Clipboard, CommandName::ClipboardCopyItem] => () {
            RpcResponse::Unit => ()
        },
        ToggleFavorite {
            id: i64,
        } [Operation::Clipboard, CommandName::ClipboardToggleFavorite] => () {
            RpcResponse::Unit => ()
        },
        DeleteRecord {
            id: i64,
        } [Operation::Clipboard, CommandName::ClipboardDeleteRecord] => () {
            RpcResponse::Unit => ()
        },
        ClearHistory [Operation::Clipboard, CommandName::ClipboardClearHistory] => () {
            RpcResponse::Unit => ()
        },
    }
}

define_domain_rpc! {
    /// 互传领域 RPC 请求集合。
    enum TransferRpc in mod transfer_rpc => RpcRequest::Transfer {
        SendFiles {
            target: Option<String>,
            paths: Vec<PathBuf>,
        } [Operation::SendFiles, CommandName::TransferSendFiles] => AcceptedTransfers {
            RpcResponse::AcceptedTransfers { ids } => AcceptedTransfers { ids }
        },
        /// 使用独立命令，避免旧后台忽略新增字段后按普通发送处理本次直连。
        SendDirect {
            target: String,
            paths: Vec<PathBuf>,
            device_mode: DeviceMode,
            account_generation: u64,
        } [Operation::SendFiles, CommandName::TransferSendDirect] => AcceptedTransfers {
            RpcResponse::AcceptedTransfers { ids } => AcceptedTransfers { ids }
        },
        List [Operation::Transfer, CommandName::TransferList] => Vec<MiShareTransferView> {
            RpcResponse::Transfers(items) => items
        },
        Task {
            id: String,
        } [Operation::Transfer, CommandName::TransferTask] => Option<MiShareTransferView> {
            RpcResponse::TransferTask(item) => item
        },
        Clear [Operation::Transfer, CommandName::TransferClear] => () {
            RpcResponse::Unit => ()
        },
        Cancel {
            id: String,
        } [Operation::Transfer, CommandName::TransferCancel] => () {
            RpcResponse::Unit => ()
        },
        Remove {
            id: String,
        } [Operation::Transfer, CommandName::TransferRemove] => () {
            RpcResponse::Unit => ()
        },
        ReplyReceivePrompt {
            prompt_id: String,
            accepted: bool,
        } [Operation::Confirm, CommandName::TransferReplyReceivePrompt] => bool {
            RpcResponse::Bool(decided) => decided
        },
    }
}

define_domain_rpc! {
    /// 投屏领域 RPC 请求集合。
    enum MirrorRpc in mod mirror_rpc => RpcRequest::Mirror {
        Snapshot [Operation::Mirror, CommandName::MirrorSnapshot] => MirrorSnapshot {
            RpcResponse::MirrorSnapshot(snapshot) => snapshot
        },
        OpenScreen {
            device: String,
            ip: Option<String>,
        } [Operation::Cast, CommandName::MirrorOpenScreen] => () {
            RpcResponse::Unit => ()
        },
        StopDevice {
            device: String,
            ip: Option<String>,
        } [Operation::Mirror, CommandName::MirrorStopDevice] => () {
            RpcResponse::Unit => ()
        },
        CloseSession {
            id: SessionId,
        } [Operation::Mirror, CommandName::MirrorCloseSession] => () {
            RpcResponse::Unit => ()
        },
        Navigate {
            id: SessionId,
            command: MirrorNavigation,
        } [Operation::Mirror, CommandName::MirrorNavigate] => () {
            RpcResponse::Unit => ()
        },
        RequestIdr {
            id: SessionId,
        } [Operation::Mirror, CommandName::MirrorRequestIdr] => () {
            RpcResponse::Unit => ()
        },
        SetAudioRouting {
            id: SessionId,
            on_pc: bool,
        } [Operation::Mirror, CommandName::MirrorSetAudioRouting] => () {
            RpcResponse::Unit => ()
        },
        QueryRecentApps {
            device: String,
        } [Operation::Mirror, CommandName::MirrorQueryRecentApps] => () {
            RpcResponse::Unit => ()
        },
        OpenApp {
            device: String,
            package: String,
        } [Operation::Cast, CommandName::MirrorOpenApp] => () {
            RpcResponse::Unit => ()
        },
        UnlockPhone {
            device: String,
        } [Operation::Cast, CommandName::MirrorUnlockPhone] => () {
            RpcResponse::Unit => ()
        },
    }
}

define_domain_rpc! {
    /// 远程文件领域 RPC 请求集合。
    enum RemoteFileRpc in mod remote_file_rpc => RpcRequest::RemoteFile {
        Status [Operation::RemoteFile, CommandName::RemoteFileStatus] => Vec<RemoteDeviceFileState> {
            RpcResponse::RemoteFileDevices(states) => states
        },
        /// 仅读取已有远程文件连接的状态，避免跟进进度时启动新的连接。
        StatusSnapshot [Operation::RemoteFile, CommandName::RemoteFileStatusSnapshot] => Vec<RemoteDeviceFileState> {
            RpcResponse::RemoteFileDevices(states) => states
        },
        Connect {
            device: String,
        } [Operation::RemoteFile, CommandName::RemoteFileConnect] => (String, Vec<RemoteDeviceFileState>) {
            RpcResponse::RemoteFileConnected { device_id, states } => (device_id, states)
        },
        List {
            device: String,
            path: String,
        } [Operation::RemoteFile, CommandName::RemoteFileList] => (String, Vec<RemoteFileEntry>) {
            RpcResponse::RemoteFileListed { path, entries } => (path, entries)
        },
        Category {
            id: String,
            category: RemoteFileCategory,
        } [Operation::RemoteFile, CommandName::RemoteFileCategory] => Vec<RemoteFileEntry> {
            RpcResponse::RemoteFileEntries(entries) => entries
        },
        Search {
            id: String,
            query: String,
        } [Operation::RemoteFile, CommandName::RemoteFileSearch] => Vec<RemoteFileEntry> {
            RpcResponse::RemoteFileEntries(entries) => entries
        },
        Mkdir {
            id: String,
            path: String,
        } [Operation::RemoteFile, CommandName::RemoteFileMkdir] => () {
            RpcResponse::Unit => ()
        },
        Rename {
            id: String,
            source: String,
            destination: String,
        } [Operation::RemoteFile, CommandName::RemoteFileRename] => () {
            RpcResponse::Unit => ()
        },
        Delete {
            id: String,
            path: String,
            is_dir: bool,
        } [Operation::RemoteFile, CommandName::RemoteFileDelete] => () {
            RpcResponse::Unit => ()
        },
        Download {
            id: String,
            path: String,
            dir: Option<PathBuf>,
        } [Operation::RemoteFile, CommandName::RemoteFileDownload] => PathBuf {
            RpcResponse::Path(saved) => saved
        },
        Upload {
            id: String,
            path: PathBuf,
            dir: String,
            /// 旧客户端缺少身份代次时，拒绝该次上传，保留 IPC 连接。
            identity_revision: Option<u64>,
        } [Operation::RemoteFile, CommandName::RemoteFileUpload] => String {
            RpcResponse::Text(remote) => remote
        },
        MountOpen {
            id: String,
        } [Operation::RemoteFile, CommandName::RemoteFileMountOpen] => String {
            RpcResponse::Text(mount_path) => mount_path
        },
        Writeback {
            url: String,
            path: String,
        } [Operation::RemoteFile, CommandName::RemoteFileWriteback] => () {
            RpcResponse::Unit => ()
        },
    }
}

define_domain_rpc! {
    /// 通知与中继领域 RPC 请求集合。
    enum NotificationRpc in mod notification_rpc => RpcRequest::Notification {
        HistoryPage {
            read: HistoryRead,
        } [Operation::Notification, CommandName::NotificationHistoryPage] => NotificationState {
            RpcResponse::NotificationState(page) => page
        },
        Relay [Operation::Notification, CommandName::NotificationRelay] => RelayState {
            RpcResponse::RelayState(state) => state
        },
        Delete {
            ids: Vec<i64>,
        } [Operation::Notification, CommandName::NotificationDelete] => () {
            RpcResponse::Unit => ()
        },
        Clear [Operation::Notification, CommandName::NotificationClear] => () {
            RpcResponse::Unit => ()
        },
    }
}

define_domain_rpc! {
    /// 查找响铃领域 RPC 请求集合。
    enum RingRpc in mod ring_rpc => RpcRequest::Ring {
        Snapshot [Operation::Ring, CommandName::RingSnapshot] => RingState {
            RpcResponse::RingState(state) => state
        },
        Start {
            device_id: String,
            name: String,
        } [Operation::Ring, CommandName::RingStart] => () {
            RpcResponse::Unit => ()
        },
        Stop {
            device_id: String,
        } [Operation::Ring, CommandName::RingStop] => () {
            RpcResponse::Unit => ()
        },
    }
}

define_domain_rpc! {
    /// 便携热点领域 RPC 请求集合。
    enum HotspotRpc in mod hotspot_rpc => RpcRequest::Hotspot {
        Snapshot [Operation::Hotspot, CommandName::HotspotSnapshot] => HotspotState {
            RpcResponse::HotspotState(state) => state
        },
        SetEnabled {
            device_id: String,
            enabled: bool,
        } [Operation::Hotspot, CommandName::HotspotSetEnabled] => () {
            RpcResponse::Unit => ()
        },
        ConnectWifi {
            device_id: String,
        } [Operation::Hotspot, CommandName::HotspotConnectWifi] => () {
            RpcResponse::Unit => ()
        },
    }
}

define_domain_rpc! {
    /// 云服务领域 RPC 请求集合。
    enum CloudRpc in mod cloud_rpc => RpcRequest::Cloud {
        LoadSnapshot {
            uid: String,
        } [Operation::Cloud, CommandName::CloudLoadSnapshot] => Option<CloudSnapshot> {
            RpcResponse::CloudSnapshotOpt(snapshot) => snapshot
        },
        SaveSnapshot {
            uid: String,
            generation: u64,
            write_seq: u64,
            snapshot: CloudSnapshot,
        } [Operation::Cloud, CommandName::CloudSaveSnapshot] => () {
            RpcResponse::Unit => ()
        },
        Authorize {
            uid: String,
            generation: u64,
            action: crate::application_api::CloudAuthorization,
        } [Operation::Cloud, CommandName::CloudAuthorize] => Vec<String> {
            RpcResponse::CloudAuthorized(models) => models
        },
        Sync {
            uid: String,
            generation: u64,
            previous: CloudSnapshot,
        } [Operation::Cloud, CommandName::CloudSync] => CloudSnapshot {
            RpcResponse::CloudSnapshot(snapshot) => snapshot
        },
        SendFindCommand {
            uid: String,
            generation: u64,
            device: CloudFindDeviceView,
            command: FindCommand,
        } [Operation::Cloud, CommandName::CloudSendFindCommand] => () {
            RpcResponse::Unit => ()
        },
        RefreshFindDevice {
            uid: String,
            generation: u64,
            device: CloudFindDeviceView,
        } [Operation::Cloud, CommandName::CloudRefreshFindDevice] => CloudFindDeviceView {
            RpcResponse::CloudFindDevice(updated) => updated
        },
        SaveNote {
            scope: CloudContentScope,
            uid: String,
            generation: u64,
            existing: Option<CloudNoteView>,
            subject: String,
            content: String,
            folder_id: String,
        } [Operation::Cloud, CommandName::CloudSaveNote] => CloudNoteView {
            RpcResponse::CloudNote(note) => note
        },
        UpdateTodo {
            scope: CloudContentScope,
            uid: String,
            generation: u64,
            item: CloudTodoView,
            title: String,
            done: bool,
        } [Operation::Cloud, CommandName::CloudUpdateTodo] => CloudTodoView {
            RpcResponse::CloudTodo(todo) => todo
        },
        DownloadMedia {
            scope: CloudContentScope,
            uid: String,
            generation: u64,
            media: CloudMediaView,
            dir: PathBuf,
        } [Operation::Cloud, CommandName::CloudDownloadMedia] => (PathBuf, CloudTransferTaskView) {
            RpcResponse::CloudDownloadedMedia { path, task } => (path, task)
        },
        UploadMedia {
            scope: CloudContentScope,
            uid: String,
            generation: u64,
            paths: Vec<PathBuf>,
            album_id: String,
        } [Operation::Cloud, CommandName::CloudUploadMedia] => (Vec<CloudTransferTaskView>, Vec<CloudAlbumView>, Vec<CloudMediaView>) {
            RpcResponse::CloudUploadedMedia {
                tasks,
                albums,
                media,
            } => (tasks, albums, media)
        },
        SimpleCommand {
            scope: CloudContentScope,
            uid: String,
            generation: u64,
            op: CloudSimpleOp,
        } [Operation::Cloud, CommandName::CloudSimpleCommand] => RpcResponse {
            resp => resp
        },
    }
}

define_domain_rpc! {
    /// 设置领域 RPC 请求集合。
    enum SettingsRpc in mod settings_rpc => RpcRequest::Settings {
        Snapshot [Operation::Settings, CommandName::SettingsSnapshot] => SettingsState {
            RpcResponse::SettingsState(state) => state
        },
        DeviceJoinCode [Operation::Settings, CommandName::SettingsDeviceJoinCode] => crate::application_api::DeviceJoinCode {
            RpcResponse::DeviceJoinCode(code) => code
        },
        /// 与身份切换分开的显式授权，只适用于发起确认时的账号代次。
        EnrolNewMacbook {
            account_generation: u64,
        } [Operation::Settings, CommandName::SettingsEnrolNewMacbook] => () {
            RpcResponse::Unit => ()
        },
        /// 签发类型 21 主身份档案，不启用副接收端。
        EnrolOtherPc {
            account_generation: u64,
        } [Operation::Settings, CommandName::SettingsEnrolOtherPc] => () {
            RpcResponse::Unit => ()
        },
        /// 仅在用户确认申请新证书后调用，后续开关只能复用已有档案。
        EnrolLanReceiver {
            account_generation: u64,
        } [Operation::Settings, CommandName::SettingsEnrolLanReceiver] => () {
            RpcResponse::Unit => ()
        },
        SetLanReceiver {
            account_generation: u64,
            enabled: bool,
        } [Operation::Settings, CommandName::SettingsSetLanReceiver] => () {
            RpcResponse::Unit => ()
        },
        CheckJoinCode {
            scope: [u8; 32],
        } [Operation::Settings, CommandName::SettingsCheckJoinCode] => bool {
            RpcResponse::Bool(current) => current
        },
        SetIdentityPlan {
            account_generation: u64,
            primary: DeviceMode,
            plan: Option<crate::application_api::IdentityPlan>,
        } [Operation::Settings, CommandName::SettingsSetIdentityPlan] => () {
            RpcResponse::Unit => ()
        },
        SetDeviceMode {
            mode: DeviceMode,
        } [Operation::Settings, CommandName::SettingsSetDeviceMode] => () {
            RpcResponse::Unit => ()
        },
        SetTransferPreferences {
            mode: DeviceMode,
            preferences: TransferPreferences,
        } [Operation::Settings, CommandName::SettingsSetTransferPreferences] => () {
            RpcResponse::Unit => ()
        },
        /// 设置指定设备身份下的核心网络与 Wi-Fi Direct 连接模式。
        SetWifiDirectMode {
            mode: DeviceMode,
            direct_mode: WifiDirectMode,
        } [Operation::Settings, CommandName::SettingsSetWifiDirectMode] => () {
            RpcResponse::Unit => ()
        },
        /// 设置指定设备身份下与连接模式正交的高级网络体验选项。
        SetNetworkAdvanced {
            mode: DeviceMode,
            advanced: NetworkAdvancedSettings,
        } [Operation::Settings, CommandName::SettingsSetNetworkAdvanced] => () {
            RpcResponse::Unit => ()
        },
        SetBool {
            key: BoolSettingKey,
            value: bool,
        } [Operation::Settings, CommandName::SettingsSetBool] => () {
            RpcResponse::Unit => ()
        },
        SetHistoryTtl {
            seconds: i32,
        } [Operation::Settings, CommandName::SettingsSetHistoryTtl] => () {
            RpcResponse::Unit => ()
        },
        SetDeviceName {
            name: String,
        } [Operation::Settings, CommandName::SettingsSetDeviceName] => () {
            RpcResponse::Unit => ()
        },
        SetMishareSaveDir {
            path: PathBuf,
        } [Operation::Settings, CommandName::SettingsSetMishareSaveDir] => () {
            RpcResponse::Unit => ()
        },
        SetLanguage {
            language: crate::i18n::LanguagePreference,
        } [Operation::Settings, CommandName::SettingsSetLanguage] => () {
            RpcResponse::Unit => ()
        },
    }
}

define_domain_rpc! {
    /// 自动更新领域 RPC 请求集合。
    enum UpdaterRpc in mod updater_rpc => RpcRequest::Updater {
        Snapshot [Operation::Updater, CommandName::UpdaterSnapshot] => UpdaterState {
            RpcResponse::UpdaterState(state) => state
        },
        SetChannel {
            channel: UpdateChannel,
        } [Operation::Updater, CommandName::UpdaterSetChannel] => () {
            RpcResponse::Unit => ()
        },
        SetAutoCheck {
            enabled: bool,
        } [Operation::Updater, CommandName::UpdaterSetAutoCheck] => () {
            RpcResponse::Unit => ()
        },
        SetAutoDownload {
            enabled: bool,
        } [Operation::Updater, CommandName::UpdaterSetAutoDownload] => () {
            RpcResponse::Unit => ()
        },
        IgnoreBuild {
            build_id: Option<String>,
        } [Operation::Updater, CommandName::UpdaterIgnoreBuild] => () {
            RpcResponse::Unit => ()
        },
        CheckNow [Operation::Updater, CommandName::UpdaterCheckNow] => () {
            RpcResponse::Unit => ()
        },
        StartDownload [Operation::Updater, CommandName::UpdaterStartDownload] => () {
            RpcResponse::Unit => ()
        },
        CancelDownload [Operation::Updater, CommandName::UpdaterCancelDownload] => () {
            RpcResponse::Unit => ()
        },
        ApplyReady {
            reopen_ui: bool,
        } [Operation::Updater, CommandName::UpdaterApplyReady] => UpdaterApplyOutcome {
            RpcResponse::UpdaterApplied {
                restarting,
                opened_path,
            } => UpdaterApplyOutcome {
                restarting,
                opened_path,
            }
        },
    }
}

define_domain_rpc! {
    /// 系统与诊断控制 RPC 请求集合。
    enum SystemRpc in mod system_rpc => RpcRequest::System {
        ActivateUi [Operation::System, CommandName::ActivateUi] => () {
            RpcResponse::Unit => ()
        },
        OpenMiShareSend {
            paths: Vec<PathBuf>,
        } [Operation::SendFiles, CommandName::OpenMiShareSend] => () {
            RpcResponse::Unit => ()
        },
        SystemShutdown [Operation::System, CommandName::SystemShutdown] => () {
            RpcResponse::Unit => ()
        },
        /// 失效守护进程侧防火墙只读探测缓存并推送设备/诊断域刷新。
        RefreshFirewallCache [Operation::System, CommandName::SystemRefreshFirewallCache] => () {
            RpcResponse::Unit => ()
        },
        /// 启动无线网卡兼容性自检（阶段 1 静态检查或阶段 2 受控并发实测）。
        RunWifiSelfTest {
            include_stage2: bool,
        } [Operation::System, CommandName::DiagnosticsRunWifiSelfTest] => WifiSelfTestReport {
            RpcResponse::WifiSelfTestReport(report) => report
        },
        /// 取消正在进行的无线网卡并发实测。
        CancelWifiSelfTest [Operation::System, CommandName::DiagnosticsCancelWifiSelfTest] => WifiSelfTestReport {
            RpcResponse::WifiSelfTestReport(report) => report
        },
    }
}

/// 与 [`RpcRequest`] 一一对应的强类型 RPC 应答载荷。
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum RpcResponse {
    Unit,
    DeviceJoinCode(crate::application_api::DeviceJoinCode),
    Bool(bool),
    Text(String),
    Path(PathBuf),
    Update(Update),
    AccountState(AccountState),
    LoginOutcome {
        outcome: LoginOutcome,
        account_generation: u64,
        current_uid: Option<String>,
    },
    QrCodeChallenge {
        image_bytes: Vec<u8>,
        image_format: QrImageFormat,
        expires_in: std::time::Duration,
    },
    QrWaitOutcome {
        outcome: QrWaitOutcome,
        account_generation: u64,
        current_uid: Option<String>,
    },
    AccountLoggedOut {
        account_generation: u64,
        current_uid: Option<String>,
    },
    SavedLoginMetadata {
        account: String,
        remember: bool,
    },
    SavedLoginCredentials {
        account: String,
        secret: String,
        remember: bool,
    },
    DeviceState(DeviceState),
    CloudPeerOptions(CloudPeerOptions),
    ClipboardState(ClipboardState),
    AcceptedTransfers {
        ids: Vec<String>,
    },
    Transfers(Vec<MiShareTransferView>),
    TransferTask(Option<MiShareTransferView>),
    MirrorSnapshot(MirrorSnapshot),
    RemoteFileDevices(Vec<RemoteDeviceFileState>),
    RemoteFileConnected {
        device_id: String,
        states: Vec<RemoteDeviceFileState>,
    },
    RemoteFileListed {
        path: String,
        entries: Vec<RemoteFileEntry>,
    },
    RemoteFileEntries(Vec<RemoteFileEntry>),
    NotificationState(NotificationState),
    RelayState(RelayState),
    RingState(RingState),
    HotspotState(HotspotState),
    CloudSnapshotOpt(Option<CloudSnapshot>),
    CloudAuthorized(Vec<String>),
    CloudSnapshot(CloudSnapshot),
    CloudFindDevice(CloudFindDeviceView),
    CloudNote(CloudNoteView),
    CloudNoteFolder(CloudNoteFolderView),
    CloudTodo(CloudTodoView),
    CloudAlbum(CloudAlbumView),
    CloudDownloadedMedia {
        path: PathBuf,
        task: CloudTransferTaskView,
    },
    CloudUploadedMedia {
        tasks: Vec<CloudTransferTaskView>,
        albums: Vec<CloudAlbumView>,
        media: Vec<CloudMediaView>,
    },
    SettingsState(SettingsState),
    UpdaterState(UpdaterState),
    UpdaterApplied {
        restarting: bool,
        opened_path: Option<PathBuf>,
    },
    /// 无线网卡兼容性两阶段自检报告。
    WifiSelfTestReport(WifiSelfTestReport),
}
