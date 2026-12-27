//! 同信道并发（SCC）优先与跨信道并发（MCC）信道规划模块。
//!
//! 严格遵守平台 API 边界：建组前仅计算期望频率 `preferred_frequency_mhz`，
//! 建组完成后必须由系统反查真实频率回填 `actual_go_frequency_mhz`；
//! 严禁在未观测到真实频率时将期望频率伪填为实测频率。

use super::compatibility::EffectiveCompatibilityPolicy;
use crate::driver_api::wifi_p2p::{CapabilityState, WifiBand, WifiConcurrencyCapabilities};
use serde::{Deserialize, Serialize};

/// 并发直连的信道协同模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelConcurrency {
    /// 与主 STA 工作在同一中心频率（延迟与抖动最优）。
    SameChannel,
    /// 同频段但不同信道（存在射频切信道开销）。
    SameBandDifferentChannel,
    /// 硬件支持双频独立射频并发（DBS）。
    DualBandSimultaneous,
    /// 跨频段时分多信道复用（MCC，延迟波动风险最高）。
    TimeSlicedMultiChannel,
    #[default]
    Unknown,
}

impl ChannelConcurrency {
    /// 返回供日志与诊断展示的小写协同模式标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SameChannel => "same_channel",
            Self::SameBandDifferentChannel => "same_band_different_channel",
            Self::DualBandSimultaneous => "dual_band_simultaneous",
            Self::TimeSlicedMultiChannel => "time_sliced_multi_channel",
            Self::Unknown => "unknown",
        }
    }
}

/// 一次并发直连建组前后的信道规划与实测快照。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiChannelPlan {
    pub primary_frequency_mhz: Option<u32>,
    pub peer_frequency_mhz: Option<u32>,
    pub preferred_frequency_mhz: Option<u32>,
    /// 建组完成后从系统实际观测到的 GO 工作频率；严禁把期望频率伪填为此字段。
    pub actual_go_frequency_mhz: Option<u32>,
    pub primary_is_dfs: bool,
    pub concurrency: ChannelConcurrency,
}

/// 信道规划阶段的拒绝原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelPlanRejectReason {
    /// 命中的兼容性规则禁用了跨信道并发（MCC）。
    MccDisabledByRule,
    /// 无线网卡或驱动不支持跨信道并发（MCC）。
    MultiChannelUnsupported,
    /// 双方不存在可用的公共非 DFS 无线信道。
    NoCommonUsableChannel,
}

fn sanitize_freq(freq: Option<u32>) -> Option<u32> {
    freq.filter(|&f| WifiBand::from_frequency_mhz(f).is_some())
}

fn band_supported(band: WifiBand, caps: &WifiConcurrencyCapabilities) -> bool {
    caps.bands.is_empty() || caps.bands.contains(&band)
}

/// 根据主 STA 频率、对端偏好频率、网卡能力画像与兼容性规则计算并发建组信道规划。
///
/// 返回的 `WifiChannelPlan::actual_go_frequency_mhz` 恒为 `None`，需在建组完成后调用
/// [`finalize_observed_go_channel`] 填入真实观测频率。
pub fn plan_concurrent_channel(
    primary_freq_mhz: Option<u32>,
    peer_freq_mhz: Option<u32>,
    caps: &WifiConcurrencyCapabilities,
    compat: &EffectiveCompatibilityPolicy,
) -> Result<WifiChannelPlan, ChannelPlanRejectReason> {
    let primary = sanitize_freq(primary_freq_mhz);
    let peer = sanitize_freq(peer_freq_mhz);
    let primary_is_dfs = primary.is_some_and(WifiBand::is_dfs_frequency_mhz);

    // 优先尝试与主 STA 达成同信道并发（SCC），规避 DFS 雷达信道。
    let preferred = if let Some(p_freq) = primary {
        if !primary_is_dfs
            && WifiBand::from_frequency_mhz(p_freq).is_some_and(|b| band_supported(b, caps))
        {
            Some(p_freq)
        } else if let Some(peer_f) = peer.filter(|&f| {
            !WifiBand::is_dfs_frequency_mhz(f)
                && WifiBand::from_frequency_mhz(f).is_some_and(|b| band_supported(b, caps))
        }) {
            Some(peer_f)
        } else if band_supported(WifiBand::Band5Ghz, caps) {
            Some(5745)
        } else if band_supported(WifiBand::Band24Ghz, caps) {
            Some(2437)
        } else {
            return Err(ChannelPlanRejectReason::NoCommonUsableChannel);
        }
    } else {
        peer.filter(|&f| {
            !WifiBand::is_dfs_frequency_mhz(f)
                && WifiBand::from_frequency_mhz(f).is_some_and(|b| band_supported(b, caps))
        })
    };

    // 若期望频率与主 STA 频率不同，说明必须跨信道并发（MCC），需检查能力与规则门禁。
    if let (Some(p_freq), Some(pref_freq)) = (primary, preferred) {
        if p_freq != pref_freq {
            if compat.disable_mcc {
                return Err(ChannelPlanRejectReason::MccDisabledByRule);
            }
            if caps.multi_channel == CapabilityState::Unsupported
                || (compat.prefer_same_channel
                    && !caps.multi_channel.is_usable_for_concurrent())
            {
                return Err(ChannelPlanRejectReason::MultiChannelUnsupported);
            }
        }
    }

    Ok(WifiChannelPlan {
        primary_frequency_mhz: primary,
        peer_frequency_mhz: peer,
        preferred_frequency_mhz: preferred,
        actual_go_frequency_mhz: None,
        primary_is_dfs,
        concurrency: ChannelConcurrency::Unknown,
    })
}

/// 建组完成后将系统实测的 GO 工作频率回填至规划，并判定最终信道协同模式。
///
/// 若系统未能观测到真实频率（`actual_freq_mhz` 为 `None` 或 `< 2400`），
/// `actual_go_frequency_mhz` 保持 `None` 且 `concurrency` 保持 `Unknown`，绝不伪填期望频率。
pub fn finalize_observed_go_channel(
    plan: &mut WifiChannelPlan,
    actual_freq_mhz: Option<u32>,
    caps: &WifiConcurrencyCapabilities,
) {
    let observed = sanitize_freq(actual_freq_mhz);
    plan.actual_go_frequency_mhz = observed;

    plan.concurrency = match (plan.primary_frequency_mhz, observed) {
        (Some(primary), Some(actual)) if primary == actual => ChannelConcurrency::SameChannel,
        (Some(primary), Some(actual)) => {
            let primary_band = WifiBand::from_frequency_mhz(primary);
            let actual_band = WifiBand::from_frequency_mhz(actual);
            if primary_band.is_some() && primary_band == actual_band {
                ChannelConcurrency::SameBandDifferentChannel
            } else if caps.max_concurrent_channels.is_some_and(|n| n >= 2)
                && caps.multi_channel == CapabilityState::Verified
            {
                ChannelConcurrency::DualBandSimultaneous
            } else {
                ChannelConcurrency::TimeSlicedMultiChannel
            }
        }
        _ => ChannelConcurrency::Unknown,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_dfs_primary_prefers_same_channel_and_never_fabricates_actual() {
        let caps = WifiConcurrencyCapabilities {
            sta_go: CapabilityState::Advertised,
            same_channel: CapabilityState::Advertised,
            multi_channel: CapabilityState::Unsupported,
            bands: vec![WifiBand::Band24Ghz, WifiBand::Band5Ghz],
            ..Default::default()
        };
        let mut plan = plan_concurrent_channel(
            Some(5745),
            Some(2437),
            &caps,
            &EffectiveCompatibilityPolicy::default(),
        )
        .unwrap();
        assert_eq!(plan.preferred_frequency_mhz, Some(5745));
        assert_eq!(plan.actual_go_frequency_mhz, None);
        assert!(!plan.primary_is_dfs);

        // 未观测到实际频率时不得伪填 preferred_frequency_mhz。
        finalize_observed_go_channel(&mut plan, None, &caps);
        assert_eq!(plan.actual_go_frequency_mhz, None);
        assert_eq!(plan.concurrency, ChannelConcurrency::Unknown);

        // 实测同频 -> SameChannel。
        finalize_observed_go_channel(&mut plan, Some(5745), &caps);
        assert_eq!(plan.actual_go_frequency_mhz, Some(5745));
        assert_eq!(plan.concurrency, ChannelConcurrency::SameChannel);

        // 实测跨频段 -> TimeSlicedMultiChannel。
        finalize_observed_go_channel(&mut plan, Some(2437), &caps);
        assert_eq!(plan.concurrency, ChannelConcurrency::TimeSlicedMultiChannel);
    }

    #[test]
    fn dfs_primary_respects_mcc_disabled_and_unsupported_gates() {
        let caps_no_mcc = WifiConcurrencyCapabilities {
            sta_go: CapabilityState::Advertised,
            multi_channel: CapabilityState::Unsupported,
            bands: vec![WifiBand::Band5Ghz],
            ..Default::default()
        };
        assert_eq!(
            plan_concurrent_channel(
                Some(5500),
                Some(5745),
                &caps_no_mcc,
                &EffectiveCompatibilityPolicy::default(),
            ),
            Err(ChannelPlanRejectReason::MultiChannelUnsupported)
        );

        let caps_with_mcc = WifiConcurrencyCapabilities {
            sta_go: CapabilityState::Advertised,
            multi_channel: CapabilityState::Advertised,
            bands: vec![WifiBand::Band5Ghz],
            ..Default::default()
        };
        let compat_block = EffectiveCompatibilityPolicy {
            disable_mcc: true,
            ..Default::default()
        };
        assert_eq!(
            plan_concurrent_channel(Some(5500), Some(5745), &caps_with_mcc, &compat_block),
            Err(ChannelPlanRejectReason::MccDisabledByRule)
        );

        let plan = plan_concurrent_channel(
            Some(5500),
            Some(5745),
            &caps_with_mcc,
            &EffectiveCompatibilityPolicy::default(),
        )
        .unwrap();
        assert!(plan.primary_is_dfs);
        assert_eq!(plan.preferred_frequency_mhz, Some(5745));
    }
}
