//! 脱敏的本机无线网卡兼容性运行记录状态机。
//!
//! 本模块不直接执行任何磁盘读写；所有持久化由上层 `HostAdapter` 回调完成。
//! 严格区分无手机参与的本地建组自检（`LocalGoVerified`）与真实业务闭环验证（`Verified`），
//! 并在驱动升级、OS 升级、频段切换或熔断冷却到期时自动重评回 `Advertised`。

use crate::driver_api::wifi_p2p::{
    AdapterCompatibilityRecord, AdapterVerificationLevel, CapabilityState, P2pAction, WifiBand,
    WifiConcurrencyCapabilities,
};
use std::collections::HashMap;

/// 首次触发 `Unstable` 熔断时的基础冷却时长（24 小时）。
pub const DEFAULT_UNSTABLE_COOLDOWN_MS: u64 = 24 * 60 * 60 * 1000;
/// 指数退避冷却时长上限（7 天）。
const MAX_UNSTABLE_COOLDOWN_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// 进程内无线网卡兼容性历史记录存储，按脱敏 `adapter_fingerprint` 索引。
#[derive(Debug, Clone, Default)]
pub struct CompatibilityHistoryStore {
    records: HashMap<String, AdapterCompatibilityRecord>,
}

impl CompatibilityHistoryStore {
    /// 由宿主持久化回调加载的记录列表构造内存存储，并自动迁移旧版共享验证/冷却字段。
    pub fn new(records: Vec<AdapterCompatibilityRecord>) -> Self {
        let mut map = HashMap::new();
        for mut record in records {
            if record.adapter_fingerprint.is_empty() {
                continue;
            }
            Self::migrate_legacy_record(&mut record);
            map.insert(record.adapter_fingerprint.clone(), record);
        }
        Self { records: map }
    }

    fn migrate_legacy_record(record: &mut AdapterCompatibilityRecord) {
        if record.sta_go_verification_level == AdapterVerificationLevel::None
            && record.sta_gc_verification_level == AdapterVerificationLevel::None
            && record.verification_level != AdapterVerificationLevel::None
        {
            match record.verification_level {
                AdapterVerificationLevel::LocalGoVerified => {
                    record.sta_go_verification_level = AdapterVerificationLevel::LocalGoVerified;
                }
                AdapterVerificationLevel::Verified => {
                    if record.sta_go_state == CapabilityState::Verified {
                        record.sta_go_verification_level = AdapterVerificationLevel::Verified;
                    }
                    if record.sta_gc_state == CapabilityState::Verified {
                        record.sta_gc_verification_level = AdapterVerificationLevel::Verified;
                    }
                }
                AdapterVerificationLevel::None => {}
            }
        }
        if record.sta_go_cooldown_until_unix_ms.is_none()
            && record.sta_gc_cooldown_until_unix_ms.is_none()
            && record.cooldown_until_unix_ms.is_some()
        {
            if record.sta_go_state == CapabilityState::Unstable {
                record.sta_go_cooldown_until_unix_ms = record.cooldown_until_unix_ms;
                record.sta_go_consecutive_failures = record.consecutive_failures.max(1);
            }
            if record.sta_gc_state == CapabilityState::Unstable {
                record.sta_gc_cooldown_until_unix_ms = record.cooldown_until_unix_ms;
                record.sta_gc_consecutive_failures = record.consecutive_failures.max(1);
            }
        }
        Self::sync_summary_fields(record);
    }

    fn environment_changed(
        record: &AdapterCompatibilityRecord,
        raw: &WifiConcurrencyCapabilities,
        current_band: Option<WifiBand>,
    ) -> bool {
        let driver_changed = record.driver_version != raw.driver_version;
        let os_changed = raw.os_version.as_deref().is_some_and(|os| {
            !os.is_empty() && !record.os_version.is_empty() && os != record.os_version
        });
        let band_changed =
            record.band.is_some() && current_band.is_some() && record.band != current_band;
        driver_changed || os_changed || band_changed
    }

    fn sync_summary_fields(entry: &mut AdapterCompatibilityRecord) {
        entry.verification_level = entry
            .sta_go_verification_level
            .max(entry.sta_gc_verification_level);
        entry.consecutive_failures = entry
            .sta_go_consecutive_failures
            .max(entry.sta_gc_consecutive_failures);
        entry.cooldown_until_unix_ms = match (
            entry.sta_go_cooldown_until_unix_ms,
            entry.sta_gc_cooldown_until_unix_ms,
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }

    /// 导出全部脱敏记录供宿主回调落盘（按指纹排序保证输出确定性）。
    pub fn records(&self) -> Vec<AdapterCompatibilityRecord> {
        let mut out: Vec<_> = self.records.values().cloned().collect();
        out.sort_by(|a, b| a.adapter_fingerprint.cmp(&b.adapter_fingerprint));
        out
    }

    /// 按脱敏硬件指纹查询单条历史记录。
    pub fn get(&self, fingerprint: &str) -> Option<&AdapterCompatibilityRecord> {
        self.records.get(fingerprint)
    }

    /// 手动清除指定网卡的历史记录（用于诊断页用户触发立即重评）。
    pub fn reset_adapter(&mut self, fingerprint: &str) -> bool {
        self.records.remove(fingerprint).is_some()
    }

    /// 被动采样的频率缓存过期时，无法确认当前仍在历史记录所属的频段。
    /// 此时诊断只展示驱动声明，保留原记录供主动协商继续执行熔断保护。
    pub(super) fn diagnostic_capabilities(
        &self,
        raw: &WifiConcurrencyCapabilities,
        current_band: Option<WifiBand>,
        now_unix_ms: u64,
    ) -> WifiConcurrencyCapabilities {
        if current_band.is_none()
            && self
                .get(&raw.adapter_fingerprint)
                .is_some_and(|record| record.band.is_some())
        {
            return raw.clone();
        }
        self.effective_capabilities(raw, current_band, now_unix_ms)
    }

    /// 将实时探测得到的静态能力画像与本机历史记录融合，输出当前生效的能力画像。
    ///
    /// 自动重评规则：
    /// 1. 驱动版本变更、操作系统版本变更或频段变更（如 2.4 GHz ↔ 5/6 GHz）：
    ///    将历史 `Verified` / `Unstable` 自动回落为 `Advertised` 重新受控验证；
    /// 2. `Unstable` 冷却期到期（GO 与 GC 各自独立计时，`now_unix_ms >= cooldown_until_unix_ms`）：
    ///    自动解除对应角色熔断，回落为 `Advertised`；
    /// 3. `LocalGoVerified` 绝不将 `sta_go` 晋升为 `Verified`，保持 `Advertised`。
    pub fn effective_capabilities(
        &self,
        raw: &WifiConcurrencyCapabilities,
        current_band: Option<WifiBand>,
        now_unix_ms: u64,
    ) -> WifiConcurrencyCapabilities {
        let mut merged = raw.clone();
        if raw.adapter_fingerprint.is_empty() {
            return merged;
        }
        let Some(record) = self.records.get(&raw.adapter_fingerprint) else {
            return merged;
        };

        if Self::environment_changed(record, raw, current_band) {
            // 环境变化后，原本声明或验证过的并发能力统一度量回 Advertised 重新受控验证。
            if merged.sta_go.is_usable_for_concurrent() {
                merged.sta_go = CapabilityState::Advertised;
            }
            if merged.sta_gc.is_usable_for_concurrent() {
                merged.sta_gc = CapabilityState::Advertised;
            }
            return merged;
        }

        merged.sta_go = merge_capability_state(
            raw.sta_go,
            record.sta_go_state,
            record.sta_go_verification_level,
            record.sta_go_cooldown_until_unix_ms,
            now_unix_ms,
        );
        merged.sta_gc = merge_capability_state(
            raw.sta_gc,
            record.sta_gc_state,
            record.sta_gc_verification_level,
            record.sta_gc_cooldown_until_unix_ms,
            now_unix_ms,
        );
        merged
    }

    /// 记录无手机参与的本地虚拟 GO 自检通过：仅记为 `LocalGoVerified`，不得标为 `Verified`，
    /// 且绝不干扰 GC 角色的验证状态或熔断冷却时间。
    pub fn record_local_go_self_test_verified(
        &mut self,
        caps: &WifiConcurrencyCapabilities,
        band: Option<WifiBand>,
        now_unix_ms: u64,
    ) -> AdapterCompatibilityRecord {
        let entry = self.upsert_base(caps, band, now_unix_ms);
        if entry.sta_go_verification_level != AdapterVerificationLevel::Verified {
            entry.sta_go_verification_level = AdapterVerificationLevel::LocalGoVerified;
            if caps.sta_go.is_usable_for_concurrent() {
                entry.sta_go_state = CapabilityState::Advertised;
            }
        }
        entry.sta_go_cooldown_until_unix_ms = None;
        entry.sta_go_consecutive_failures = 0;
        Self::sync_summary_fields(entry);
        entry.updated_at_unix_ms = now_unix_ms;
        entry.clone()
    }

    /// 记录已认证对端完成直连业务且主网零中断：仅将对应角色晋升为 `Verified`，
    /// 绝不清空另一角色的熔断冷却时间。
    pub fn record_verified(
        &mut self,
        caps: &WifiConcurrencyCapabilities,
        action: P2pAction,
        band: Option<WifiBand>,
        now_unix_ms: u64,
    ) -> AdapterCompatibilityRecord {
        let entry = self.upsert_base(caps, band, now_unix_ms);
        match action {
            P2pAction::HostAutonomousGo => {
                entry.sta_go_state = CapabilityState::Verified;
                entry.sta_go_verification_level = AdapterVerificationLevel::Verified;
                entry.sta_go_consecutive_failures = 0;
                entry.sta_go_cooldown_until_unix_ms = None;
            }
            P2pAction::JoinConcurrentGc => {
                entry.sta_gc_state = CapabilityState::Verified;
                entry.sta_gc_verification_level = AdapterVerificationLevel::Verified;
                entry.sta_gc_consecutive_failures = 0;
                entry.sta_gc_cooldown_until_unix_ms = None;
            }
            P2pAction::JoinLegacySwitchSta => {}
        }
        entry.consecutive_successes = entry.consecutive_successes.saturating_add(1);
        Self::sync_summary_fields(entry);
        entry.updated_at_unix_ms = now_unix_ms;
        entry.clone()
    }

    /// 记录运行期触发主网断开/路由抢占/驱动重置：仅将对应角色置为 `Unstable` 并独立指数退避冷却。
    pub fn record_unstable(
        &mut self,
        caps: &WifiConcurrencyCapabilities,
        action: P2pAction,
        band: Option<WifiBand>,
        primary_interrupted: bool,
        now_unix_ms: u64,
    ) -> AdapterCompatibilityRecord {
        let entry = self.upsert_base(caps, band, now_unix_ms);
        match action {
            P2pAction::HostAutonomousGo => {
                entry.sta_go_state = CapabilityState::Unstable;
                if entry.sta_go_verification_level == AdapterVerificationLevel::Verified {
                    entry.sta_go_verification_level = AdapterVerificationLevel::None;
                }
                entry.sta_go_consecutive_failures =
                    entry.sta_go_consecutive_failures.saturating_add(1);
                let shift = entry.sta_go_consecutive_failures.saturating_sub(1).min(4);
                let backoff = DEFAULT_UNSTABLE_COOLDOWN_MS
                    .saturating_mul(1u64 << shift)
                    .min(MAX_UNSTABLE_COOLDOWN_MS);
                entry.sta_go_cooldown_until_unix_ms = Some(now_unix_ms.saturating_add(backoff));
            }
            P2pAction::JoinConcurrentGc => {
                entry.sta_gc_state = CapabilityState::Unstable;
                if entry.sta_gc_verification_level == AdapterVerificationLevel::Verified {
                    entry.sta_gc_verification_level = AdapterVerificationLevel::None;
                }
                entry.sta_gc_consecutive_failures =
                    entry.sta_gc_consecutive_failures.saturating_add(1);
                let shift = entry.sta_gc_consecutive_failures.saturating_sub(1).min(4);
                let backoff = DEFAULT_UNSTABLE_COOLDOWN_MS
                    .saturating_mul(1u64 << shift)
                    .min(MAX_UNSTABLE_COOLDOWN_MS);
                entry.sta_gc_cooldown_until_unix_ms = Some(now_unix_ms.saturating_add(backoff));
            }
            P2pAction::JoinLegacySwitchSta => {}
        }
        entry.consecutive_successes = 0;
        if primary_interrupted {
            entry.primary_interruptions = entry.primary_interruptions.saturating_add(1);
        }
        Self::sync_summary_fields(entry);
        entry.updated_at_unix_ms = now_unix_ms;
        entry.clone()
    }

    fn upsert_base(
        &mut self,
        caps: &WifiConcurrencyCapabilities,
        band: Option<WifiBand>,
        now_unix_ms: u64,
    ) -> &mut AdapterCompatibilityRecord {
        let fp = caps.adapter_fingerprint.clone();
        let existed = self.records.contains_key(&fp);
        let entry = self.records.entry(fp.clone()).or_insert_with(|| {
            AdapterCompatibilityRecord {
                adapter_fingerprint: fp,
                vendor: caps.vendor,
                bus_type: caps.bus_type,
                driver_version: caps.driver_version.clone(),
                os_version: caps.os_version.clone().unwrap_or_default(),
                band,
                sta_go_state: reset_capability_to_raw(caps.sta_go),
                sta_gc_state: reset_capability_to_raw(caps.sta_gc),
                updated_at_unix_ms: now_unix_ms,
                ..Default::default()
            }
        });
        if existed && Self::environment_changed(entry, caps, band) {
            // 驱动版本、系统版本或频段变更时，写入前必须彻底清空旧环境的验证等级与熔断记录，
            // 严禁旧驱动的 Verified 等级被新驱动自检错误继承。
            entry.sta_go_state = reset_capability_to_raw(caps.sta_go);
            entry.sta_gc_state = reset_capability_to_raw(caps.sta_gc);
            entry.sta_go_verification_level = AdapterVerificationLevel::None;
            entry.sta_gc_verification_level = AdapterVerificationLevel::None;
            entry.sta_go_consecutive_failures = 0;
            entry.sta_gc_consecutive_failures = 0;
            entry.sta_go_cooldown_until_unix_ms = None;
            entry.sta_gc_cooldown_until_unix_ms = None;
            entry.verification_level = AdapterVerificationLevel::None;
            entry.consecutive_successes = 0;
            entry.consecutive_failures = 0;
            entry.cooldown_until_unix_ms = None;
        }
        entry.vendor = caps.vendor;
        entry.bus_type = caps.bus_type;
        entry.driver_version = caps.driver_version.clone();
        if let Some(os) = &caps.os_version {
            entry.os_version = os.clone();
        }
        if band.is_some() {
            entry.band = band;
        }
        entry
    }
}

fn reset_capability_to_raw(raw: CapabilityState) -> CapabilityState {
    if raw.is_usable_for_concurrent() {
        CapabilityState::Advertised
    } else {
        raw
    }
}

fn merge_capability_state(
    raw: CapabilityState,
    stored: CapabilityState,
    role_level: AdapterVerificationLevel,
    role_cooldown_until_unix_ms: Option<u64>,
    now_unix_ms: u64,
) -> CapabilityState {
    // 硬件/系统底层明确不支持或未知时，绝不因历史记录盲目放行。
    if matches!(raw, CapabilityState::Unsupported | CapabilityState::Unknown) {
        return raw;
    }
    match stored {
        CapabilityState::Verified => {
            if role_level == AdapterVerificationLevel::Verified {
                CapabilityState::Verified
            } else {
                CapabilityState::Advertised
            }
        }
        CapabilityState::Unstable => {
            // 若冷却截止时间缺失或已到期，自动恢复为 Advertised，防止角色永久锁死在 Unstable。
            let cooldown_expired =
                role_cooldown_until_unix_ms.is_none_or(|until| now_unix_ms >= until);
            if cooldown_expired {
                CapabilityState::Advertised
            } else {
                CapabilityState::Unstable
            }
        }
        _ => raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::wifi_p2p::{WifiBusType, WifiVendor};

    fn sample_caps(driver: &str, os: &str) -> WifiConcurrencyCapabilities {
        WifiConcurrencyCapabilities {
            vendor: WifiVendor::Intel,
            bus_type: WifiBusType::Pcie,
            driver_version: Some(driver.into()),
            os_version: Some(os.into()),
            adapter_fingerprint: "fixture-adapter-fp-01".into(),
            sta_go: CapabilityState::Advertised,
            sta_gc: CapabilityState::Unsupported,
            ..Default::default()
        }
    }

    #[test]
    fn local_go_self_test_never_promotes_to_full_verified() {
        let mut store = CompatibilityHistoryStore::default();
        let caps = sample_caps("23.50.0.1", "Windows 11 24H2");
        let rec = store.record_local_go_self_test_verified(&caps, Some(WifiBand::Band5Ghz), 1_000);
        assert_eq!(rec.verification_level, AdapterVerificationLevel::LocalGoVerified);
        let eff = store.effective_capabilities(&caps, Some(WifiBand::Band5Ghz), 2_000);
        assert_eq!(eff.sta_go, CapabilityState::Advertised);
    }

    #[test]
    fn verified_re_evaluates_on_driver_os_or_band_change() {
        let mut store = CompatibilityHistoryStore::default();
        let caps = sample_caps("23.50.0.1", "Windows 11 24H2");
        store.record_verified(
            &caps,
            P2pAction::HostAutonomousGo,
            Some(WifiBand::Band5Ghz),
            1_000,
        );
        assert_eq!(
            store
                .effective_capabilities(&caps, Some(WifiBand::Band5Ghz), 2_000)
                .sta_go,
            CapabilityState::Verified
        );

        // 驱动升级 -> 自动回退到 Advertised 重评。
        let newer_driver = sample_caps("23.60.0.1", "Windows 11 24H2");
        assert_eq!(
            store
                .effective_capabilities(&newer_driver, Some(WifiBand::Band5Ghz), 2_000)
                .sta_go,
            CapabilityState::Advertised
        );

        // OS 升级 -> 自动回退到 Advertised 重评。
        let newer_os = sample_caps("23.50.0.1", "Windows 11 25H2");
        assert_eq!(
            store
                .effective_capabilities(&newer_os, Some(WifiBand::Band5Ghz), 2_000)
                .sta_go,
            CapabilityState::Advertised
        );

        // 频段从 5 GHz 切到 2.4 GHz -> 自动回退到 Advertised 重评。
        assert_eq!(
            store
                .effective_capabilities(&caps, Some(WifiBand::Band24Ghz), 2_000)
                .sta_go,
            CapabilityState::Advertised
        );
    }

    #[test]
    fn expired_passive_band_does_not_restore_history_after_a_band_change() {
        let mut store = CompatibilityHistoryStore::default();
        let mut caps = sample_caps("示例驱动", "示例系统");
        caps.sta_gc = CapabilityState::Advertised;
        let band = Some(WifiBand::Band5Ghz);
        store.record_verified(&caps, P2pAction::HostAutonomousGo, band, 1_000);
        store.record_unstable(&caps, P2pAction::JoinConcurrentGc, band, true, 2_000);

        let known = store.diagnostic_capabilities(&caps, band, 3_000);
        assert_eq!(known.sta_go, CapabilityState::Verified);
        assert_eq!(known.sta_gc, CapabilityState::Unstable);
        let changed = store.diagnostic_capabilities(&caps, Some(WifiBand::Band6Ghz), 4_000);
        assert_eq!(changed, caps);
        assert_eq!(store.diagnostic_capabilities(&caps, None, 35_000), caps);
        assert_eq!(store.effective_capabilities(&caps, None, 35_000), known);
        assert_eq!(store.diagnostic_capabilities(&caps, band, 36_000), known);
    }

    #[test]
    fn unstable_cooldown_expires_back_to_advertised() {
        let mut store = CompatibilityHistoryStore::default();
        let caps = sample_caps("23.50.0.1", "Windows 11 24H2");
        let rec = store.record_unstable(
            &caps,
            P2pAction::HostAutonomousGo,
            Some(WifiBand::Band5Ghz),
            true,
            10_000,
        );
        assert_eq!(rec.primary_interruptions, 1);
        let until = rec.cooldown_until_unix_ms.unwrap();
        assert_eq!(
            store
                .effective_capabilities(&caps, Some(WifiBand::Band5Ghz), until - 1)
                .sta_go,
            CapabilityState::Unstable
        );
        assert_eq!(
            store
                .effective_capabilities(&caps, Some(WifiBand::Band5Ghz), until)
                .sta_go,
            CapabilityState::Advertised
        );
    }

    #[test]
    fn driver_upgrade_followed_by_local_go_self_test_never_inherits_old_verified() {
        let mut store = CompatibilityHistoryStore::default();
        let old_driver = sample_caps("23.40.0.1", "Windows 11 24H2");
        store.record_verified(
            &old_driver,
            P2pAction::HostAutonomousGo,
            Some(WifiBand::Band5Ghz),
            1_000,
        );
        assert_eq!(
            store
                .effective_capabilities(&old_driver, Some(WifiBand::Band5Ghz), 2_000)
                .sta_go,
            CapabilityState::Verified
        );

        // 驱动升级后仅执行无手机参与的本地建组自检，绝不能继承旧驱动的 Verified 等级。
        let new_driver = sample_caps("23.50.0.1", "Windows 11 24H2");
        let rec = store.record_local_go_self_test_verified(
            &new_driver,
            Some(WifiBand::Band5Ghz),
            3_000,
        );
        assert_eq!(rec.driver_version.as_deref(), Some("23.50.0.1"));
        assert_eq!(
            rec.sta_go_verification_level,
            AdapterVerificationLevel::LocalGoVerified
        );
        assert_eq!(
            rec.verification_level,
            AdapterVerificationLevel::LocalGoVerified
        );
        assert_eq!(
            store
                .effective_capabilities(&new_driver, Some(WifiBand::Band5Ghz), 4_000)
                .sta_go,
            CapabilityState::Advertised
        );
    }

    #[test]
    fn go_success_and_self_test_preserve_independent_gc_unstable_cooldown() {
        let mut store = CompatibilityHistoryStore::default();
        let mut caps = sample_caps("23.50.0.1", "Linux 6.12");
        caps.sta_gc = CapabilityState::Advertised;

        // GC 触发熔断进入冷却。
        let unstable_rec = store.record_unstable(
            &caps,
            P2pAction::JoinConcurrentGc,
            Some(WifiBand::Band5Ghz),
            true,
            10_000,
        );
        let gc_until = unstable_rec
            .sta_gc_cooldown_until_unix_ms
            .expect("GC 应拥有独立冷却截止时间");
        assert_eq!(
            store
                .effective_capabilities(&caps, Some(WifiBand::Band5Ghz), gc_until - 1)
                .sta_gc,
            CapabilityState::Unstable
        );

        // GO 建组业务验证成功与本地自检均不得清空 GC 的独立冷却时间。
        store.record_verified(
            &caps,
            P2pAction::HostAutonomousGo,
            Some(WifiBand::Band5Ghz),
            20_000,
        );
        store.record_local_go_self_test_verified(&caps, Some(WifiBand::Band5Ghz), 25_000);

        let during_cooldown =
            store.effective_capabilities(&caps, Some(WifiBand::Band5Ghz), gc_until - 1);
        assert_eq!(during_cooldown.sta_go, CapabilityState::Verified);
        assert_eq!(during_cooldown.sta_gc, CapabilityState::Unstable);

        // GC 原冷却期到期后必须正常恢复为 Advertised，而非永久锁死在 Unstable。
        let after_cooldown =
            store.effective_capabilities(&caps, Some(WifiBand::Band5Ghz), gc_until);
        assert_eq!(after_cooldown.sta_go, CapabilityState::Verified);
        assert_eq!(after_cooldown.sta_gc, CapabilityState::Advertised);
    }
}
