//! 经真机回归确认的无线网卡驱动兼容性修正规则表与版本区间匹配器。
//!
//! 严格遵循准入铁律：仅在可重复真机日志证明某 `(vendor, bus_type, driver_version_range)`
//! 存在确定性缺陷后才可向内置规则表新增条目，默认空表，绝不按厂商一刀切禁用探测。

use crate::driver_api::wifi_p2p::{WifiBusType, WifiConcurrencyCapabilities, WifiVendor};
use std::cmp::Ordering;
use std::time::Duration;

/// 驱动版本号半开区间 `[min_inclusive, max_exclusive)`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionRange {
    pub min_inclusive: Option<String>,
    pub max_exclusive: Option<String>,
}

impl VersionRange {
    /// 判断给定驱动版本号是否落入当前区间。空版本号视为不匹配。
    pub fn matches(&self, version: &str) -> bool {
        let Some(actual) = parse_version_components(version) else {
            return false;
        };
        if let Some(min) = self.min_inclusive.as_deref() {
            let Some(min_parts) = parse_version_components(min) else {
                return false;
            };
            if compare_version_parts(&actual, &min_parts) == Ordering::Less {
                return false;
            }
        }
        if let Some(max) = self.max_exclusive.as_deref() {
            let Some(max_parts) = parse_version_components(max) else {
                return false;
            };
            if compare_version_parts(&actual, &max_parts) != Ordering::Less {
                return false;
            }
        }
        true
    }
}

fn parse_version_components(raw: &str) -> Option<Vec<u64>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('.') {
        let digits: String = segment
            .trim()
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            break;
        }
        parts.push(digits.parse::<u64>().ok()?);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn compare_version_parts(a: &[u64], b: &[u64]) -> Ordering {
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = *a.get(i).unwrap_or(&0);
        let bv = *b.get(i).unwrap_or(&0);
        match av.cmp(&bv) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

/// 经可重复真机回归确认的驱动兼容性修正规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiCompatibilityRule {
    pub vendor: WifiVendor,
    pub bus_type: Option<WifiBusType>,
    /// 命中的驱动版本区间；为 `None` 时表示该厂商/总线下的已知通病。
    pub driver_version_range: Option<VersionRange>,
    /// 强制优先同信道并发（SCC），尽量避免跨信道切换。
    pub prefer_same_channel: bool,
    /// 禁用不稳定驱动的并发 Autonomous GO。
    pub disable_concurrent_go: bool,
    /// 禁用不稳定驱动的并发独立 P2P GC。
    pub disable_concurrent_gc: bool,
    /// 禁用跨信道并发（MCC），仅允许同信道或回退局域网。
    pub disable_mcc: bool,
    /// 覆盖虚拟接口等待有效 IPv4 的超时预算（例如慢启动驱动放宽至 3500 ms）。
    pub readiness_timeout: Option<Duration>,
    /// 限制文件互传空口占空比上限（百分比，例如 `60`），防止低端驱动吞吐打满掉线。
    pub max_airtime_ratio_pct: Option<u8>,
}

impl WifiCompatibilityRule {
    /// 判断本条规则是否命中当前无线网卡画像。
    pub fn matches(&self, caps: &WifiConcurrencyCapabilities) -> bool {
        if self.vendor != caps.vendor {
            return false;
        }
        if let Some(bus) = self.bus_type {
            if caps.bus_type != bus {
                return false;
            }
        }
        if let Some(range) = &self.driver_version_range {
            let Some(version) = caps.driver_version.as_deref() else {
                return false;
            };
            if !range.matches(version) {
                return false;
            }
        }
        true
    }
}

/// 内置静态兼容性修正规则表；按准入铁律默认空表，仅随可重复真机证据增量补充。
pub fn builtin_compatibility_rules() -> &'static [WifiCompatibilityRule] {
    &[]
}

/// 合并所有命中规则后得到的生效兼容性约束。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveCompatibilityPolicy {
    pub prefer_same_channel: bool,
    pub disable_concurrent_go: bool,
    pub disable_concurrent_gc: bool,
    pub disable_mcc: bool,
    pub readiness_timeout: Option<Duration>,
    pub max_airtime_ratio_pct: Option<u8>,
    pub matched_rule_count: usize,
}

/// 评估规则列表并合并所有命中项：禁用项取逻辑或、就绪超时取最大值、空口上限取最严最小值。
pub fn evaluate_compatibility_rules(
    caps: &WifiConcurrencyCapabilities,
    rules: &[WifiCompatibilityRule],
) -> EffectiveCompatibilityPolicy {
    let mut policy = EffectiveCompatibilityPolicy::default();
    for rule in rules {
        if !rule.matches(caps) {
            continue;
        }
        policy.matched_rule_count += 1;
        policy.prefer_same_channel |= rule.prefer_same_channel;
        policy.disable_concurrent_go |= rule.disable_concurrent_go;
        policy.disable_concurrent_gc |= rule.disable_concurrent_gc;
        policy.disable_mcc |= rule.disable_mcc;
        if let Some(timeout) = rule.readiness_timeout {
            policy.readiness_timeout = Some(
                policy
                    .readiness_timeout
                    .map_or(timeout, |prev| prev.max(timeout)),
            );
        }
        if let Some(cap) = rule.max_airtime_ratio_pct {
            let clamped = cap.clamp(15, 100);
            policy.max_airtime_ratio_pct = Some(
                policy
                    .max_airtime_ratio_pct
                    .map_or(clamped, |prev| prev.min(clamped)),
            );
        }
    }
    policy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_rules_start_empty_per_evidence_gate() {
        assert!(builtin_compatibility_rules().is_empty());
    }

    #[test]
    fn version_range_compares_numeric_segments_accurately() {
        let range = VersionRange {
            min_inclusive: Some("22.100.0.1".into()),
            max_exclusive: Some("23.10.0.0".into()),
        };
        assert!(!range.matches("22.99.9.9"));
        assert!(range.matches("22.100.0.1"));
        assert!(range.matches("22.250.1.2-beta"));
        assert!(!range.matches("23.10.0.0"));
        assert!(!range.matches(""));
    }

    #[test]
    fn evaluate_rules_merges_constraints_conservatively() {
        let caps = WifiConcurrencyCapabilities {
            vendor: WifiVendor::Realtek,
            bus_type: WifiBusType::Pcie,
            driver_version: Some("6001.15.120.1".into()),
            ..Default::default()
        };
        let rules = [
            WifiCompatibilityRule {
                vendor: WifiVendor::Realtek,
                bus_type: Some(WifiBusType::Pcie),
                driver_version_range: Some(VersionRange {
                    min_inclusive: Some("6001.15.0.0".into()),
                    max_exclusive: Some("6001.16.0.0".into()),
                }),
                prefer_same_channel: true,
                disable_concurrent_go: false,
                disable_concurrent_gc: false,
                disable_mcc: true,
                readiness_timeout: Some(Duration::from_millis(3500)),
                max_airtime_ratio_pct: Some(70),
            },
            WifiCompatibilityRule {
                vendor: WifiVendor::Realtek,
                bus_type: None,
                driver_version_range: None,
                prefer_same_channel: false,
                disable_concurrent_go: false,
                disable_concurrent_gc: true,
                disable_mcc: false,
                readiness_timeout: Some(Duration::from_millis(2800)),
                max_airtime_ratio_pct: Some(60),
            },
            WifiCompatibilityRule {
                vendor: WifiVendor::Intel,
                bus_type: None,
                driver_version_range: None,
                prefer_same_channel: true,
                disable_concurrent_go: true,
                disable_concurrent_gc: true,
                disable_mcc: true,
                readiness_timeout: Some(Duration::from_millis(9000)),
                max_airtime_ratio_pct: Some(20),
            },
        ];

        let effective = evaluate_compatibility_rules(&caps, &rules);
        assert_eq!(effective.matched_rule_count, 2);
        assert!(effective.prefer_same_channel);
        assert!(!effective.disable_concurrent_go);
        assert!(effective.disable_concurrent_gc);
        assert!(effective.disable_mcc);
        assert_eq!(effective.readiness_timeout, Some(Duration::from_millis(3500)));
        assert_eq!(effective.max_airtime_ratio_pct, Some(60));
    }
}
