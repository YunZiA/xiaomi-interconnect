//! constants responsibilities of the Xiaomi inbound service.
use std::time::Duration;

pub(super) const WIFI_LAN1_MEDIUM_TYPE: u32 = 0x100;

pub(super) const WIFI_LAN_MEDIUM_GROUP: u32 = 0x80; // ConnectMediumType.WLAN (128)

pub(super) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);


pub(super) const MESSAGE_CENTER_SYNC_SERVICE: &str = "00150323";

pub(super) const SAME_ACCOUNT_TRUST_LEVEL: u32 = 0x10;

// The phone's own SyncInfo requests carry SAME_ACCOUNT (16); the reciprocal
// must match, or the phone's client state machine rejects the flight.
pub(super) const RECIPROCAL_SYNC_TRUST_LEVEL: u32 = SAME_ACCOUNT_TRUST_LEVEL;

pub(super) const LOGICAL_SYNC_TIMEOUT_MS: u32 = 10_000;

pub(super) const MAX_CONCURRENT_SESSIONS: usize = 8;

pub(super) const UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE: &str = "pcmanager:universalClipboard";

pub(super) const MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE: &str =
    "com.milink.service:universalClipboard";
