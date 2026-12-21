//! 入站应用会话使用 SDK 公共线路参数；业务别名留在应用。
pub(super) use interconnect_core::sdk::protocol::session::constants::*;

pub(super) const UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE: &str = "pcmanager:universalClipboard";

pub(super) const MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE: &str =
    "com.milink.service:universalClipboard";
