//! 主网络保护守卫（`NetworkProtectionGuard`）与运行期异常止损裁决。
//!
//! 严格遵守两条红线：
//! 1. 绝不为恢复网络而禁用或重启整张物理无线网卡；
//! 2. 绝不在用户主动切换到新 Wi-Fi 后强行把电脑抢回旧 Wi-Fi。

use crate::driver_api::wifi_p2p::{ConnectivityState, NetworkAnomaly, PrimaryNetworkSnapshot};
use std::time::{Duration, Instant};

/// 主网 IPv4 地址短暂丢失时的默认 DHCP 续租宽限窗口（1500 ms）。
pub const DEFAULT_PRIMARY_IPV4_GRACE: Duration = Duration::from_millis(1_500);

/// 主网络保护守卫对单次快照复核给出的处置裁决。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtectionVerdict {
    /// 主网络与默认路由保持正常。
    Healthy,
    /// 主网质量恶化但未断网：通知速率协调器压低文件互传带宽配额。
    ThrottleTransfer { factor_pct: u8 },
    /// 检测到用户主动切换到了新的 Wi-Fi 网络：立即停止旧网恢复，完全尊重用户操作。
    RespectUserWifiSwitch { new_snapshot: PrimaryNetworkSnapshot },
    /// 检测到不可接受的主网异常：立即释放本次直连并按需标记驱动熔断。
    AbortAndRecover {
        anomaly: NetworkAnomaly,
        mark_unstable: bool,
        attempt_restore_primary: bool,
    },
}

/// 贯穿单次并发直连建组与业务会话全生命周期的主网络保护守卫。
#[derive(Debug, Clone)]
pub struct NetworkProtectionGuard {
    baseline: Option<PrimaryNetworkSnapshot>,
    ipv4_lost_since: Option<Instant>,
    ipv4_grace: Duration,
    user_switched_wifi: bool,
    permission_revoked: bool,
    quality_degraded: bool,
}

impl NetworkProtectionGuard {
    /// 以并发直连启动前采集的主网络基线快照构造保护守卫。
    pub fn new(baseline: Option<PrimaryNetworkSnapshot>) -> Self {
        Self {
            baseline,
            ipv4_lost_since: None,
            ipv4_grace: DEFAULT_PRIMARY_IPV4_GRACE,
            user_switched_wifi: false,
            permission_revoked: false,
            quality_degraded: false,
        }
    }

    /// 自定义主网 IPv4 丢失宽限时长（主要用于单元测试）。
    pub fn with_ipv4_grace(mut self, grace: Duration) -> Self {
        self.ipv4_grace = grace;
        self
    }

    /// 返回建组前采集的主网络基线快照。
    pub fn baseline(&self) -> Option<&PrimaryNetworkSnapshot> {
        self.baseline.as_ref()
    }

    /// 本守卫生命周期内是否已观测到用户主动切换 Wi-Fi。
    pub fn has_user_switched_wifi(&self) -> bool {
        self.user_switched_wifi
    }

    /// 标记用户已撤销直连许可（例如设置切至 `LanOnly`），下次评估将立即中止。
    pub fn revoke_permission(&mut self) {
        self.permission_revoked = true;
    }

    /// 上报主网或 KCP 排队时延/重传恶化信号。
    pub fn report_quality_degraded(&mut self, degraded: bool) {
        self.quality_degraded = degraded;
    }

    /// 将当前采集的主网络快照与基线比对，输出本轮保护裁决。
    pub fn evaluate(
        &mut self,
        current: Option<&PrimaryNetworkSnapshot>,
        now: Instant,
    ) -> ProtectionVerdict {
        // 1. 用户撤销直连许可优先级最高，立即退出且不将驱动误判为 Unstable。
        if self.permission_revoked {
            return ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::PermissionRevoked,
                mark_unstable: false,
                attempt_restore_primary: false,
            };
        }

        let Some(base) = self.baseline.as_ref() else {
            return if self.quality_degraded {
                ProtectionVerdict::ThrottleTransfer { factor_pct: 40 }
            } else {
                ProtectionVerdict::Healthy
            };
        };

        // 建组前主 Wi-Fi 本身未连接（例如有线联网 + Wi-Fi 空闲）：
        // 若运行期用户主动连上了新 Wi-Fi，同样尊重用户操作并更新基线。
        if !base.connected {
            if let Some(cur) = current {
                if cur.connected
                    && cur.network_fingerprint != [0u8; 32]
                    && cur.network_fingerprint != base.network_fingerprint
                {
                    self.user_switched_wifi = true;
                    self.baseline = Some(cur.clone());
                    return ProtectionVerdict::RespectUserWifiSwitch {
                        new_snapshot: cur.clone(),
                    };
                }
            }
            return if self.quality_degraded {
                ProtectionVerdict::ThrottleTransfer { factor_pct: 40 }
            } else {
                ProtectionVerdict::Healthy
            };
        }

        // 2. 主接口消失或驱动重置（快照直接不可采集）。
        let Some(cur) = current else {
            return ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::AdapterResetOrRemoved,
                mark_unstable: true,
                attempt_restore_primary: false,
            };
        };

        // 3. 优先判定用户是否已主动切换到新的 Wi-Fi（严禁抢回旧网）。
        // 指纹仅反映 Wi-Fi 关联身份（不含默认网关），因此路由消失/被抢占不会误入此分支。
        if cur.connected
            && base.network_fingerprint != [0u8; 32]
            && cur.network_fingerprint != [0u8; 32]
            && cur.network_fingerprint != base.network_fingerprint
        {
            self.user_switched_wifi = true;
            self.ipv4_lost_since = None;
            self.baseline = Some(cur.clone());
            return ProtectionVerdict::RespectUserWifiSwitch {
                new_snapshot: cur.clone(),
            };
        }

        // 4. 接口标识突变为非原接口且已断开且无地址，判定为网卡重置/移除。
        if cur.interface != base.interface && !cur.connected && cur.local_addresses.is_empty() {
            return ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::AdapterResetOrRemoved,
                mark_unstable: true,
                attempt_restore_primary: false,
            };
        }

        // 5. 主 Wi-Fi 在非用户换网前提下意外断开。
        if !cur.connected || cur.connectivity == ConnectivityState::Disconnected {
            return ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::PrimaryWifiDisconnected,
                mark_unstable: true,
                attempt_restore_primary: !self.user_switched_wifi,
            };
        }

        // 6. 默认路由被 P2P 虚拟接口抢占或原默认路由消失。
        if let Some(base_route) = &base.default_route {
            let route_hijacked = match &cur.default_route {
                None => true,
                Some(cur_route) => cur_route.interface != base_route.interface,
            };
            if route_hijacked {
                return ProtectionVerdict::AbortAndRecover {
                    anomaly: NetworkAnomaly::DefaultRouteHijacked,
                    mark_unstable: true,
                    attempt_restore_primary: !self.user_switched_wifi,
                };
            }
        }

        // 7. 主网 IPv4 地址丢失：给予 1500 ms DHCP 续租宽限窗口，超时仍未恢复则止损退出。
        let base_has_ipv4 = base.local_addresses.iter().any(|ip| ip.is_ipv4());
        let cur_has_ipv4 = cur.local_addresses.iter().any(|ip| ip.is_ipv4());
        if base_has_ipv4 && !cur_has_ipv4 {
            let lost_at = *self.ipv4_lost_since.get_or_insert(now);
            if now.saturating_duration_since(lost_at) >= self.ipv4_grace {
                return ProtectionVerdict::AbortAndRecover {
                    anomaly: NetworkAnomaly::PrimaryIpv4Lost,
                    mark_unstable: true,
                    attempt_restore_primary: !self.user_switched_wifi,
                };
            }
            return ProtectionVerdict::Healthy;
        }
        self.ipv4_lost_since = None;

        // 8. 上网质量明显恶化：压低互传速率但保持直连不断开。
        if self.quality_degraded {
            return ProtectionVerdict::ThrottleTransfer { factor_pct: 40 };
        }

        ProtectionVerdict::Healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::wifi_p2p::{NetworkInterfaceId, RouteInfo};

    fn baseline_snapshot() -> PrimaryNetworkSnapshot {
        PrimaryNetworkSnapshot {
            connected: true,
            interface: NetworkInterfaceId("wlan0".into()),
            network_fingerprint: [0x11; 32],
            local_addresses: vec!["192.0.2.10".parse().unwrap()],
            default_route: Some(RouteInfo {
                interface: NetworkInterfaceId("wlan0".into()),
                gateway: Some("192.0.2.1".parse().unwrap()),
                metric: 25,
            }),
            frequency_mhz: Some(5745),
            connectivity: ConnectivityState::Online,
        }
    }

    #[test]
    fn healthy_and_quality_degraded_verdicts() {
        let base = baseline_snapshot();
        let mut guard = NetworkProtectionGuard::new(Some(base.clone()));
        let t0 = Instant::now();
        assert_eq!(guard.evaluate(Some(&base), t0), ProtectionVerdict::Healthy);

        guard.report_quality_degraded(true);
        assert_eq!(
            guard.evaluate(Some(&base), t0),
            ProtectionVerdict::ThrottleTransfer { factor_pct: 40 }
        );
    }

    #[test]
    fn primary_disconnect_and_route_hijack_trigger_abort_and_unstable() {
        let base = baseline_snapshot();
        let t0 = Instant::now();

        let mut disconnected = base.clone();
        disconnected.connected = false;
        disconnected.connectivity = ConnectivityState::Disconnected;
        let mut guard = NetworkProtectionGuard::new(Some(base.clone()));
        assert_eq!(
            guard.evaluate(Some(&disconnected), t0),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::PrimaryWifiDisconnected,
                mark_unstable: true,
                attempt_restore_primary: true,
            }
        );

        let mut hijacked = base.clone();
        hijacked.default_route = Some(RouteInfo {
            interface: NetworkInterfaceId("p2p-go0".into()),
            gateway: Some("192.0.2.254".parse().unwrap()),
            metric: 5,
        });
        let mut guard = NetworkProtectionGuard::new(Some(base));
        assert_eq!(
            guard.evaluate(Some(&hijacked), t0),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::DefaultRouteHijacked,
                mark_unstable: true,
                attempt_restore_primary: true,
            }
        );
    }

    #[test]
    fn ipv4_loss_waits_1500ms_grace_before_aborting() {
        let base = baseline_snapshot();
        let mut no_v4 = base.clone();
        no_v4.local_addresses.clear();

        let mut guard = NetworkProtectionGuard::new(Some(base.clone()));
        let t0 = Instant::now();
        assert_eq!(guard.evaluate(Some(&no_v4), t0), ProtectionVerdict::Healthy);
        assert_eq!(
            guard.evaluate(Some(&no_v4), t0 + Duration::from_millis(1_499)),
            ProtectionVerdict::Healthy
        );
        assert_eq!(
            guard.evaluate(Some(&no_v4), t0 + Duration::from_millis(1_500)),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::PrimaryIpv4Lost,
                mark_unstable: true,
                attempt_restore_primary: true,
            }
        );

        // 若在宽限期内 DHCP 续租恢复，则计时清零。
        let mut guard2 = NetworkProtectionGuard::new(Some(base.clone()));
        assert_eq!(guard2.evaluate(Some(&no_v4), t0), ProtectionVerdict::Healthy);
        assert_eq!(
            guard2.evaluate(Some(&base), t0 + Duration::from_millis(800)),
            ProtectionVerdict::Healthy
        );
        assert_eq!(
            guard2.evaluate(Some(&no_v4), t0 + Duration::from_millis(1_600)),
            ProtectionVerdict::Healthy
        );
    }

    #[test]
    fn user_switched_wifi_is_strictly_respected_and_never_reverted() {
        let base = baseline_snapshot();
        let mut switched = base.clone();
        switched.network_fingerprint = [0x22; 32];

        let mut guard = NetworkProtectionGuard::new(Some(base));
        let t0 = Instant::now();
        assert_eq!(
            guard.evaluate(Some(&switched), t0),
            ProtectionVerdict::RespectUserWifiSwitch {
                new_snapshot: switched.clone(),
            }
        );
        assert!(guard.has_user_switched_wifi());

        // 用户已主动换网后即使新网暂时断开，也绝不再尝试抢回旧 Wi-Fi。
        let mut new_disconnected = switched;
        new_disconnected.connected = false;
        new_disconnected.connectivity = ConnectivityState::Disconnected;
        assert_eq!(
            guard.evaluate(Some(&new_disconnected), t0 + Duration::from_secs(1)),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::PrimaryWifiDisconnected,
                mark_unstable: true,
                attempt_restore_primary: false,
            }
        );
    }

    #[test]
    fn adapter_removed_and_permission_revoked_are_handled_cleanly() {
        let base = baseline_snapshot();
        let t0 = Instant::now();

        let mut guard = NetworkProtectionGuard::new(Some(base.clone()));
        assert_eq!(
            guard.evaluate(None, t0),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::AdapterResetOrRemoved,
                mark_unstable: true,
                attempt_restore_primary: false,
            }
        );

        let mut guard2 = NetworkProtectionGuard::new(Some(base.clone()));
        guard2.revoke_permission();
        assert_eq!(
            guard2.evaluate(Some(&base), t0),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::PermissionRevoked,
                mark_unstable: false,
                attempt_restore_primary: false,
            }
        );
    }

    #[test]
    fn default_route_loss_with_real_fingerprint_triggers_abort_not_user_switch() {
        use crate::driver_api::wifi_p2p::compute_network_fingerprint;

        let base = PrimaryNetworkSnapshot {
            connected: true,
            interface: NetworkInterfaceId("wlan0".into()),
            network_fingerprint: compute_network_fingerprint("wlan0", "fixture-home-5g"),
            local_addresses: vec!["192.0.2.10".parse().unwrap()],
            default_route: Some(RouteInfo {
                interface: NetworkInterfaceId("wlan0".into()),
                gateway: Some("192.0.2.1".parse().unwrap()),
                metric: 25,
            }),
            frequency_mhz: Some(5745),
            connectivity: ConnectivityState::Online,
        };
        let t0 = Instant::now();

        // 场景 A：P2P 建组导致默认路由消失（网关变为 None），Wi-Fi 关联身份未变。
        let route_lost = PrimaryNetworkSnapshot {
            connected: true,
            interface: NetworkInterfaceId("wlan0".into()),
            network_fingerprint: compute_network_fingerprint("wlan0", "fixture-home-5g"),
            local_addresses: vec!["192.0.2.10".parse().unwrap()],
            default_route: None,
            frequency_mhz: Some(5745),
            connectivity: ConnectivityState::LocalOnly,
        };
        let mut guard = NetworkProtectionGuard::new(Some(base.clone()));
        assert_eq!(
            guard.evaluate(Some(&route_lost), t0),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::DefaultRouteHijacked,
                mark_unstable: true,
                attempt_restore_primary: true,
            }
        );
        assert!(!guard.has_user_switched_wifi());

        // 场景 B：默认路由被虚拟 GO 抢占且网关变化，不得误判为用户换网。
        let route_hijacked = PrimaryNetworkSnapshot {
            connected: true,
            interface: NetworkInterfaceId("wlan0".into()),
            network_fingerprint: compute_network_fingerprint("wlan0", "fixture-home-5g"),
            local_addresses: vec!["192.0.2.10".parse().unwrap()],
            default_route: Some(RouteInfo {
                interface: NetworkInterfaceId("p2p-go0".into()),
                gateway: Some("198.51.100.1".parse().unwrap()),
                metric: 5,
            }),
            frequency_mhz: Some(5745),
            connectivity: ConnectivityState::Online,
        };
        let mut guard2 = NetworkProtectionGuard::new(Some(base.clone()));
        assert_eq!(
            guard2.evaluate(Some(&route_hijacked), t0),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::DefaultRouteHijacked,
                mark_unstable: true,
                attempt_restore_primary: true,
            }
        );

        // 场景 C：主 Wi-Fi 掉线瞬间 SSID 变空但残留旧 IPv4，空 token 指纹为全零，不会误判换网。
        let disassociated = PrimaryNetworkSnapshot {
            connected: true,
            interface: NetworkInterfaceId("wlan0".into()),
            network_fingerprint: compute_network_fingerprint("wlan0", ""),
            local_addresses: vec!["192.0.2.10".parse().unwrap()],
            default_route: None,
            frequency_mhz: None,
            connectivity: ConnectivityState::LocalOnly,
        };
        let mut guard3 = NetworkProtectionGuard::new(Some(base.clone()));
        assert_eq!(
            guard3.evaluate(Some(&disassociated), t0),
            ProtectionVerdict::AbortAndRecover {
                anomaly: NetworkAnomaly::DefaultRouteHijacked,
                mark_unstable: true,
                attempt_restore_primary: true,
            }
        );

        // 场景 D：用户真正切换到另一个 SSID，正确识别为 RespectUserWifiSwitch。
        let user_switched = PrimaryNetworkSnapshot {
            connected: true,
            interface: NetworkInterfaceId("wlan0".into()),
            network_fingerprint: compute_network_fingerprint("wlan0", "fixture-cafe-5g"),
            local_addresses: vec!["203.0.113.10".parse().unwrap()],
            default_route: Some(RouteInfo {
                interface: NetworkInterfaceId("wlan0".into()),
                gateway: Some("203.0.113.1".parse().unwrap()),
                metric: 25,
            }),
            frequency_mhz: Some(5180),
            connectivity: ConnectivityState::Online,
        };
        let mut guard4 = NetworkProtectionGuard::new(Some(base));
        assert_eq!(
            guard4.evaluate(Some(&user_switched), t0),
            ProtectionVerdict::RespectUserWifiSwitch {
                new_snapshot: user_switched,
            }
        );
        assert!(guard4.has_user_switched_wifi());
    }
}
