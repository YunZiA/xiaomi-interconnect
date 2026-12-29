//! 诊断用的无载荷命令名与操作分组。
//!
//! 具体的 IPC 请求到 `(Operation, CommandName)` 的无载荷映射由 `crate::ipc::protocol` 中的
//! `define_domain_rpc!` 宏统一生成，确保日志与追踪不读取任何请求参数。

macro_rules! declare_commands {
    ($($group:ident => [$($name:ident),*]),*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        pub(crate) enum CommandName { $($($name,)*)* }
        #[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        pub(crate) enum Operation { $($group),* }
    };
}

declare_commands! {
    ReadDomain => [ReadDomain],
    Account => [AccountSnapshot, AccountRefreshProfile, AccountMigrateSavedLogin,
        AccountLoadSavedLoginMetadata, AccountLoadSavedLoginCredentials, AccountForgetSavedPassword],
    Login => [AccountLoginSubmit, AccountQrLoginStart, AccountQrLoginWait, AccountQrLoginCancel],
    Logout => [AccountLogout],
    Discovery => [DeviceRefresh],
    Device => [DeviceCloudPeers, DeviceSnapshot],
    Clipboard => [ClipboardHistoryPage, ClipboardWriteText, ClipboardCopyItem,
        ClipboardToggleFavorite, ClipboardDeleteRecord, ClipboardClearHistory],
    SendFiles => [TransferSendFiles, TransferSendDirect, OpenMiShareSend],
    Transfer => [TransferList, TransferTask, TransferClear, TransferCancel, TransferRemove],
    Confirm => [TransferReplyReceivePrompt],
    Mirror => [MirrorSnapshot, MirrorStopDevice, MirrorCloseSession, MirrorNavigate,
        MirrorRequestIdr, MirrorSetAudioRouting, MirrorQueryRecentApps],
    Cast => [MirrorOpenScreen, MirrorOpenApp, MirrorUnlockPhone],
    RemoteFile => [RemoteFileStatus, RemoteFileConnect, RemoteFileList, RemoteFileCategory,
        RemoteFileSearch, RemoteFileMkdir, RemoteFileRename, RemoteFileDelete, RemoteFileDownload,
        RemoteFileUpload, RemoteFileMountOpen, RemoteFileWriteback, RemoteFileStatusSnapshot],
    Notification => [NotificationHistoryPage, NotificationRelay, NotificationDelete, NotificationClear],
    Ring => [RingSnapshot, RingStart, RingStop],
    Hotspot => [HotspotSnapshot, HotspotSetEnabled, HotspotConnectWifi],
    Cloud => [CloudLoadSnapshot, CloudSaveSnapshot, CloudSync, CloudAuthorize, CloudSendFindCommand, CloudRefreshFindDevice,
        CloudSaveNote, CloudUpdateTodo, CloudDownloadMedia, CloudUploadMedia, CloudSimpleCommand],
    Settings => [SettingsSnapshot, SettingsDeviceJoinCode, SettingsEnrolNewMacbook, SettingsCheckJoinCode,
        SettingsEnrolOtherPc, SettingsEnrolLanReceiver, SettingsSetLanReceiver,
        SettingsSetDeviceMode, SettingsSetIdentityPlan, SettingsSetTransferPreferences, SettingsSetWifiDirectMode,
        SettingsSetNetworkAdvanced, SettingsSetBool, SettingsSetHistoryTtl,
        SettingsSetDeviceName, SettingsSetMishareSaveDir, SettingsSetLanguage],
    Updater => [UpdaterSnapshot, UpdaterSetChannel, UpdaterSetAutoCheck, UpdaterSetAutoDownload,
        UpdaterIgnoreBuild, UpdaterCheckNow, UpdaterStartDownload, UpdaterCancelDownload,
        UpdaterApplyReady],
    System => [ActivateUi, SystemShutdown, SystemRefreshFirewallCache,
        DiagnosticsRunWifiSelfTest, DiagnosticsCancelWifiSelfTest]
}
