//! 远程文件兼容线路使用的信任级别。

pub const SHARED_SAME_ACCOUNT_TRUST_LEVEL: u32 = 0x10;
/// 跨设备共享信任级别（对应 `TrustLevel.TRUST_SHARED = 40`），新版 `DistributedFile` 客户端会协商该级别。
pub const SHARED_TRUST_SHARED_LEVEL: u32 = 0x28;
/// 同账号/同组高信任级别（对应 `0x30 = 48`），与官方辅助线路白名单一致。
pub const SHARED_TRUST_SAME_GROUP_LEVEL: u32 = 0x30;

#[cfg(test)]
mod tests {
    use super::SHARED_TRUST_SHARED_LEVEL;
    use interconnect_core::sdk::protocol::session::shared_routes::is_accepted_subroute_trust_level;

    #[test]
    fn shared_trust_level_is_compatible_with_the_sdk_validator() {
        assert_eq!(SHARED_TRUST_SHARED_LEVEL, 0x28);
        assert!(is_accepted_subroute_trust_level(0x10, 0x10));
        assert!(is_accepted_subroute_trust_level(0x20, 0x10));
        assert!(is_accepted_subroute_trust_level(0x28, 0x10));
        assert!(is_accepted_subroute_trust_level(0x30, 0x10));
        assert!(is_accepted_subroute_trust_level(0x28, 0x28));
        assert!(!is_accepted_subroute_trust_level(0x00, 0x10));
        assert!(!is_accepted_subroute_trust_level(0x99, 0x10));
    }
}
