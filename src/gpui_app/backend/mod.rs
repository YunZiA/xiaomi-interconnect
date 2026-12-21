pub mod client;
pub(crate) mod map_tiles;
mod profile_cache;
pub mod models;

pub use crate::services::notify_trans::{ClientPhase, ClientStatus};
pub(crate) use crate::services::file_transfer::confirmation::ConfirmationReply;
pub use crate::services::remote_file::{
    RemoteDeviceFileState, RemoteFileCategory, RemoteFileEntry,
};

/// 视图只表达导航意图，不依赖投屏协议编号。
#[derive(Clone, Copy)]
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

pub use crate::services::micloud;
pub use crate::services::micloud::passport;

pub use self::client::*;
pub use self::models::*;
pub use crate::services::micloud::*;
