//! 诊断用的无载荷命令名。与 IPC 的穷举匹配共用下表，避免为日志读取请求参数。
macro_rules! command_names {
    ($emit:ident) => {
        $emit! {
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
            Cast => [MirrorOpenScreen, MirrorOpenApp],
            RemoteFile => [RemoteFileStatus, RemoteFileConnect, RemoteFileList, RemoteFileCategory,
                RemoteFileSearch, RemoteFileMkdir, RemoteFileRename, RemoteFileDelete, RemoteFileDownload,
                RemoteFileUpload, RemoteFileMountOpen, RemoteFileWriteback, RemoteFileStatusSnapshot],
            Notification => [NotificationHistoryPage, NotificationRelay, NotificationDelete, NotificationClear],
            Ring => [RingSnapshot, RingStart, RingStop],
            Hotspot => [HotspotSnapshot, HotspotSetEnabled, HotspotConnectWifi],
            Cloud => [CloudLoadSnapshot, CloudSaveSnapshot, CloudSync, CloudAuthorize, CloudSendFindCommand, CloudRefreshFindDevice,
                CloudSaveNote, CloudUpdateTodo, CloudDownloadMedia, CloudUploadMedia, CloudSimpleCommand],
            Settings => [SettingsSnapshot, SettingsDeviceJoinCode, SettingsEnrolNewMacbook, SettingsCheckJoinCode,
                SettingsSetDeviceMode, SettingsSetTransferPreferences, SettingsSetWifiDirectMode,
                SettingsSetNetworkAdvanced, SettingsSetBool, SettingsSetHistoryTtl,
                SettingsSetDeviceName, SettingsSetMishareSaveDir, SettingsSetLanguage],
            Updater => [UpdaterSnapshot, UpdaterSetChannel, UpdaterSetAutoCheck, UpdaterSetAutoDownload,
                UpdaterIgnoreBuild, UpdaterCheckNow, UpdaterStartDownload, UpdaterCancelDownload,
                UpdaterApplyReady],
            System => [ActivateUi, SystemShutdown, SystemRefreshFirewallCache,
                DiagnosticsRunWifiSelfTest, DiagnosticsCancelWifiSelfTest]
        }
    };
}
pub(crate) use command_names;

macro_rules! declare_commands {
    ($($group:ident => [$($name:ident),*]),*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        pub(crate) enum CommandName { $($($name,)*)* }
        #[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        pub(crate) enum Operation { $($group),* }
    };
}
command_names!(declare_commands);
