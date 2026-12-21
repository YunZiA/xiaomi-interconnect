//! 双向会话共用的线路值及默认运行限制。
use std::time::Duration;

pub const WIFI_LAN1_MEDIUM_TYPE: u32 = 0x100;
pub const WIFI_LAN_MEDIUM_GROUP: u32 = 0x80;
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub const MESSAGE_CENTER_SYNC_SERVICE: &str = "00150323";
pub const SAME_ACCOUNT_TRUST_LEVEL: u32 = 0x10;
/// 对端 SyncInfo 与本地应答使用同样的信任级别及超时（毫秒）。
pub const LOGICAL_SYNC_TIMEOUT_MS: u32 = 10_000;
pub const MAX_CONCURRENT_SESSIONS: usize = 8;
