//! IPC 强类型线路协议定义。
//!
//! 所有跨进程请求、应答与服务端推送事件均使用强类型枚举编码，
//! 不引入动态 JSON 对象或字符串分发器，确保与 `application_api` 领域模型单源一致。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::application_api::{
    AccountState, AppResult, ClipboardItemView, ClipboardState, CloudContentScope,
    CloudFindDeviceView, CloudMediaView, CloudNoteView, CloudPeerOptions, CloudSnapshot,
    CloudTodoView, DeviceMode,
    DeviceState, FindCommand, HistoryRead, HotspotState, LoginAction, LoginOutcome,
    MiShareTransferView, MirrorNavigation, MirrorSnapshot, NetworkAdvancedSettings,
    NotificationState, QrImageFormat, QrWaitOutcome, RelayState, RemoteDeviceFileState,
    RemoteFileCategory, RemoteFileEntry, RingState, SessionId, SettingsState,
    TransferPreferences, Update, UpdateChannel, UpdaterState, WifiDirectMode, WifiSelfTestReport,
};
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
    /// 通知主界面进程进入互传页并暂存待发送的外部文件路径。
    OpenMiShareSend { paths: Vec<PathBuf> },
    /// 通知客户端守护进程即将退出。
    Shutdown,
}

/// 布尔类系统设置的强类型键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum BoolSettingKey {
    Notifications,
    TrayFlash,
    CrossDeviceFlow,
    NotificationRelay,
    MirrorRelay,
    SpoofAsPad,
    HistoryPersistence,
    Autostart,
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

/// 覆盖全部 13 个领域 API 及系统控制的强类型 RPC 请求。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum RpcRequest {
    /// 统一领域读取入口。
    ReadDomain {
        domain: Domain,
        tasks: Option<Vec<String>>,
        history: HistoryRead,
    },

    // 账号领域
    AccountSnapshot,
    AccountRefreshProfile,
    AccountLogout,
    AccountLoginSubmit {
        session_id: u64,
        generation: u64,
        action: LoginAction,
        account: String,
        secret: String,
        remember: bool,
    },
    AccountQrLoginStart {
        session_id: u64,
        generation: u64,
    },
    AccountQrLoginWait {
        session_id: u64,
        generation: u64,
    },
    AccountQrLoginCancel {
        session_id: u64,
    },
    AccountMigrateSavedLogin,
    AccountLoadSavedLoginMetadata,
    AccountLoadSavedLoginCredentials,
    AccountForgetSavedPassword {
        account: String,
    },

    // 设备领域
    DeviceRefresh,
    DeviceCloudPeers {
        target: String,
        change: Option<(String, Option<String>)>,
    },
    DeviceSnapshot,

    // 剪贴板领域
    ClipboardHistoryPage(HistoryRead),
    ClipboardWriteText {
        text: String,
    },
    ClipboardCopyItem {
        item: ClipboardItemView,
    },
    ClipboardToggleFavorite {
        id: i64,
    },
    ClipboardDeleteRecord {
        id: i64,
    },
    ClipboardClearHistory,

    // 互传领域
    TransferSendFiles {
        target: Option<String>,
        paths: Vec<PathBuf>,
    },
    /// 使用独立命令，避免旧后台忽略新增字段后按普通发送处理本次直连。
    TransferSendDirect {
        target: String,
        paths: Vec<PathBuf>,
        device_mode: DeviceMode,
        account_generation: u64,
    },
    TransferList,
    TransferTask {
        id: String,
    },
    TransferClear,
    TransferCancel {
        id: String,
    },
    TransferRemove {
        id: String,
    },
    TransferReplyReceivePrompt {
        prompt_id: String,
        accepted: bool,
    },

    // 投屏领域
    MirrorSnapshot,
    MirrorOpenScreen {
        device: String,
        ip: Option<String>,
    },
    MirrorStopDevice {
        device: String,
        ip: Option<String>,
    },
    MirrorCloseSession {
        id: SessionId,
    },
    MirrorNavigate {
        id: SessionId,
        command: MirrorNavigation,
    },
    MirrorRequestIdr {
        id: SessionId,
    },
    MirrorSetAudioRouting {
        id: SessionId,
        on_pc: bool,
    },
    MirrorQueryRecentApps {
        device: String,
    },
    MirrorOpenApp {
        device: String,
        package: String,
    },

    // 远程文件领域
    RemoteFileStatus,
    RemoteFileConnect {
        device: String,
    },
    RemoteFileList {
        device: String,
        path: String,
    },
    RemoteFileCategory {
        id: String,
        category: RemoteFileCategory,
    },
    RemoteFileSearch {
        id: String,
        query: String,
    },
    RemoteFileMkdir {
        id: String,
        path: String,
    },
    RemoteFileRename {
        id: String,
        source: String,
        destination: String,
    },
    RemoteFileDelete {
        id: String,
        path: String,
        is_dir: bool,
    },
    RemoteFileDownload {
        id: String,
        path: String,
        dir: Option<PathBuf>,
    },
    RemoteFileUpload {
        id: String,
        path: PathBuf,
        dir: String,
    },
    RemoteFileMountOpen {
        id: String,
    },
    RemoteFileWriteback {
        url: String,
        path: String,
    },

    // 通知与中继领域
    NotificationHistoryPage(HistoryRead),
    NotificationRelay,
    NotificationDelete {
        ids: Vec<i64>,
    },
    NotificationClear,

    // 查找响铃领域
    RingSnapshot,
    RingStart {
        device_id: String,
        name: String,
    },
    RingStop {
        device_id: String,
    },

    // 便携热点领域
    HotspotSnapshot,
    HotspotSetEnabled {
        device_id: String,
        enabled: bool,
    },
    HotspotConnectWifi {
        device_id: String,
    },

    // 云服务领域
    CloudLoadSnapshot {
        uid: String,
    },
    CloudSaveSnapshot {
        uid: String,
        generation: u64,
        write_seq: u64,
        snapshot: CloudSnapshot,
    },
    CloudAuthorize {
        uid: String,
        generation: u64,
        action: crate::application_api::CloudAuthorization,
    },
    CloudSync {
        uid: String,
        generation: u64,
        previous: CloudSnapshot,
    },
    CloudSendFindCommand {
        uid: String,
        generation: u64,
        device: CloudFindDeviceView,
        command: FindCommand,
    },
    CloudRefreshFindDevice {
        uid: String,
        generation: u64,
        device: CloudFindDeviceView,
    },
    CloudSaveNote {
        scope: CloudContentScope,
        uid: String,
        generation: u64,
        existing: Option<CloudNoteView>,
        subject: String,
        content: String,
        folder_id: String,
    },
    CloudUpdateTodo {
        scope: CloudContentScope,
        uid: String,
        generation: u64,
        item: CloudTodoView,
        title: String,
        done: bool,
    },
    CloudDownloadMedia {
        scope: CloudContentScope,
        uid: String,
        generation: u64,
        media: CloudMediaView,
        dir: PathBuf,
    },
    CloudUploadMedia {
        scope: CloudContentScope,
        uid: String,
        generation: u64,
        paths: Vec<PathBuf>,
        album_id: String,
    },
    CloudSimpleCommand {
        scope: CloudContentScope,
        uid: String,
        generation: u64,
        op: CloudSimpleOp,
    },

    // 设置领域
    SettingsSnapshot,
    SettingsDeviceJoinCode,
    /// 与身份切换分开的显式授权，只适用于发起确认时的账号代次。
    SettingsEnrolNewMacbook { account_generation: u64 },
    SettingsCheckJoinCode { scope: [u8; 32] },
    SettingsSetDeviceMode {
        mode: DeviceMode,
    },
    SettingsSetTransferPreferences {
        mode: DeviceMode,
        preferences: TransferPreferences,
    },
    /// 设置指定设备身份下的核心网络与 Wi-Fi Direct 连接模式。
    SettingsSetWifiDirectMode {
        mode: DeviceMode,
        direct_mode: WifiDirectMode,
    },
    /// 设置指定设备身份下与连接模式正交的高级网络体验选项。
    SettingsSetNetworkAdvanced {
        mode: DeviceMode,
        advanced: NetworkAdvancedSettings,
    },
    SettingsSetBool {
        key: BoolSettingKey,
        value: bool,
    },
    SettingsSetHistoryTtl {
        seconds: i32,
    },
    SettingsSetDeviceName {
        name: String,
    },
    SettingsSetMishareSaveDir {
        path: PathBuf,
    },
    SettingsSetLanguage {
        language: crate::i18n::LanguagePreference,
    },

    // 自动更新领域
    UpdaterSnapshot,
    UpdaterSetChannel {
        channel: UpdateChannel,
    },
    UpdaterSetAutoCheck {
        enabled: bool,
    },
    UpdaterSetAutoDownload {
        enabled: bool,
    },
    UpdaterIgnoreBuild {
        build_id: Option<String>,
    },
    UpdaterCheckNow,
    UpdaterStartDownload,
    UpdaterCancelDownload,
    UpdaterApplyReady {
        reopen_ui: bool,
    },

    // 系统与生命周期控制
    ActivateUi,
    OpenMiShareSend {
        paths: Vec<PathBuf>,
    },
    SystemShutdown,
    /// 失效守护进程侧防火墙只读探测缓存并推送设备/诊断域刷新。
    SystemRefreshFirewallCache,
    /// 启动无线网卡兼容性自检（阶段 1 静态检查或阶段 2 受控并发实测）。
    DiagnosticsRunWifiSelfTest {
        include_stage2: bool,
    },
    /// 取消正在进行的无线网卡并发实测。
    DiagnosticsCancelWifiSelfTest,
    /// 仅读取已有远程文件连接的状态，避免跟进进度时启动新的连接。
    RemoteFileStatusSnapshot,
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
