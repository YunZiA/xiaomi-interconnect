//! 桌面应用的进程内接口。业务调用由客户端分发，视图不持有运行时或协议对象。
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

mod account;
mod client;
mod clipboard;
mod cloud;
#[cfg(unix)]
pub(crate) mod compat;
mod device;
mod diagnostics;
pub(crate) use crate::host::logging::{
    Level as LogLevel, Record as LogRecord, Report as LogReport, Role as LogRole,
    Settings as LogSettings, Stage as LogStage,
};
mod error;
pub(crate) use crate::application_events as events;
pub(crate) use crate::host::device_profile::{
    Business, IdentityPlan,
    DeviceJoinCode, DeviceMode, DeviceProfileState, LanReceiverState, IdentityCredentials, MiShareSendMode, NetworkAdvancedSettings,
    SelfTestStepStatus, TransferPreferences, WifiDirectMode, WifiSelfTestGrade, WifiSelfTestPhase,
    WifiSelfTestReport,
};
#[cfg(test)]
pub(crate) use crate::host::device_profile::WifiSelfTestStep;
mod hotspot;
pub(crate) mod map_tiles;
mod mirror;
pub mod models;
mod notification;
pub(crate) use crate::host::notification_preferences::{
    NotificationCategory, NotificationPreferences,
};
mod profile_cache;
mod remote_file;
mod ring;
mod settings;
mod state;
mod system;
#[cfg(test)]
pub(crate) mod test_support;
mod transfer;
mod updater;

pub(crate) use self::remote_file::{RemoteDeviceFileState, RemoteFileCategory, RemoteFileEntry};
pub(crate) use crate::services::file_transfer::confirmation::{ConfirmationReply, ReceivePrompt};

/// 启动时注入宿主的接收入口，允许后台工作者向当前桌面实例递交确认请求。
pub(crate) type ReceivePromptHandler = std::sync::Arc<dyn Fn(ReceivePrompt) + Send + Sync>;

/// 视图只表达导航意图，不依赖投屏协议编号。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MirrorNavigation {
    Back,
    Home,
    Recents,
}

impl MirrorNavigation {
    fn wire_command(self) -> i32 {
        use crate::services::mirror::protocol::command_type;
        match self {
            Self::Back => command_type::BACK,
            Self::Home => command_type::HOME,
            Self::Recents => command_type::MENU,
        }
    }
}

pub fn parent_remote_path(path: &str) -> String {
    crate::services::remote_file::RemoteFileService::parent_remote_path(path)
}

pub(crate) use self::account::{
    LoginAction, LoginOutcome, LoginSession, QrCodeChallenge, QrImageFormat, QrLoginSession,
    QrWaitOutcome, VerifyChannel,
};
#[cfg(test)]
pub(crate) use self::account::{QrLoginTestDriver, QrTestWaitDecision};
#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use self::account::QrTestCredential;
pub(crate) use self::client::{AppClient, SystemApi, TransferApi};
pub(crate) use self::transfer::AcceptedTransfers;
pub(crate) use self::updater::UpdaterApplyOutcome;
pub(crate) use crate::host::updater::{
    AvailableUpdate, InstallCapability, UpdateAvailabilityKind, UpdateChannel,
    UpdaterPhase, UpdaterView, VersionNoteBlock, PROJECT_AUTHOR_NAME, PROJECT_AUTHOR_URL,
    PROJECT_CONTRIBUTORS_URL, PROJECT_LICENSE_NAME, PROJECT_LICENSE_URL, PROJECT_RELEASES_URL,
    PROJECT_REPO_DISPLAY, PROJECT_REPO_URL,
};
#[cfg(test)]
pub(crate) use crate::host::updater::NoteCategoryGroup;
pub(crate) use crate::services::deviceprofile::cloud::CloudPeerOptions;
#[cfg(test)]
pub(crate) use crate::services::deviceprofile::cloud::CloudPeerOption;
pub(crate) use self::cloud::{CloudAuthorization, CloudSession, FindCommand};
pub(crate) use self::error::{AppError, AppResult};
#[allow(unused_imports)]
pub(crate) use self::error::LoginError;
pub use self::models::*;
pub(crate) use self::settings::{retention_label, RETENTION_SECONDS};
pub(crate) use crate::i18n::LanguagePreference;
pub(crate) use self::state::{HistoryQuery, HistoryRead, HISTORY_PAGE_SIZE};
#[cfg(test)]
pub(crate) use crate::services::micloud::CloudTransferTaskView;
pub(crate) use crate::services::micloud::{
    CloudContentScope, CloudFindDeviceView, CloudMediaView, CloudNoteView, CloudSnapshot,
    CloudTodoView,
};
