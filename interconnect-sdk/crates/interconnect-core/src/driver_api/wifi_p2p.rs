//! 无线网络关联驱动契约。驱动不处理协议协商、认证或者逻辑通道。

use super::StopToken;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
mod capabilities;
mod connection;
mod diagnostics;
pub use capabilities::*;
pub use connection::*;
pub use diagnostics::*;

static P2P_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 原生驱动之间共用的物理无线资源租约；同一进程只允许一个关联操作持有无线网卡。
/// 业务会话状态仍由各 SDK 实例独立持有。
pub struct P2pSessionToken(());

impl P2pSessionToken {
    /// 非阻塞取得租约；已有持有者时立即失败。
    pub fn acquire() -> anyhow::Result<Self> {
        if P2P_SESSION_ACTIVE.swap(true, Ordering::AcqRel) {
            anyhow::bail!("另一个 Wi-Fi Direct 会话正在进行，跳过本次升级");
        }
        Ok(Self(()))
    }
}

impl Drop for P2pSessionToken {
    fn drop(&mut self) {
        P2P_SESSION_ACTIVE.store(false, Ordering::Release);
    }
}

/// 原生 `gc:go` 角色组合。手机建立 GO，电脑作为客户端入组。
pub const ROLE_PAIR_GC_GO: i32 = 1;
/// 原生 `sta:soft-ap` 角色组合。手机 SoftAP 入组使用 DHCP 获取本机地址。
pub const ROLE_PAIR_STA_SOFT_AP: i32 = 4;

/// 手机下发的网络关联参数；协议层负责解析控制帧及网段。
#[derive(Clone, Default)]
pub struct P2pJoinConfig {
    pub ssid: String,
    pub pwd: String,
    pub auth_type: u32,
    pub band_type: u32,
    pub channel: u32,
    pub local_ip: String,
    pub mac_addr: String,
    pub peer_ipv4: Option<Ipv4Addr>,
    /// 已完成角色协商的线路类型。零表示旧调用方未携带角色，驱动按角色 1 兼容处理。
    pub role_pair_type: i32,
}

/// 本机 Wi-Fi P2P 驱动能力声明。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct P2pCapabilities {
    /// 可作为客户端关联对端的无线热点；不保证具体组的准入成功。
    pub join_legacy_ap: bool,
    pub discover_group: bool,
    /// 平台是否支持在独立虚拟网卡上建立不切主网的 Autonomous Group Owner（如 Windows Wi-Fi Direct Virtual Adapter）。
    pub host_autonomous_go: bool,
}

/// 本地建立 Autonomous GO 组时的可选偏好参数；留空时由平台驱动自动生成合法凭据。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct P2pHostConfig {
    pub preferred_ssid: String,
    pub preferred_passphrase: String,
    pub preferred_frequency_mhz: u32,
    /// 可选覆盖虚拟接口等待有效 IPv4 的超时预算；为 `None` 时由平台驱动使用默认值。
    pub readiness_timeout: Option<Duration>,
}

/// 成功建立本地 Autonomous GO 组后返回的虚拟接口地址、凭据与生命周期守卫。
pub struct P2pHostedGroup {
    pub ssid: String,
    pub passphrase: String,
    pub local_addr: Ipv4Addr,
    pub interface: NetworkInterfaceId,
    /// 仅存系统实际观测到的工作频率或信道；未观测到时必须填 `0`，严禁伪填期望频率。
    pub channel_or_freq: u32,
    pub mac_addr: String,
    pub guard: Box<dyn P2pJoinGuard>,
}

/// 驱动观测到的无线网卡基础设施连接状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WifiConnectionState {
    Connected,
    Disconnected,
    /// 驱动无法观察物理网络状态；不能视为已证实断网。
    #[default]
    Unknown,
}

/// 由驱动定义、在相应物理接口有效期间稳定的标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NetworkInterfaceId(pub String);

/// 本机无线接口状态、MAC 与工作频段快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiInterfaceInfo {
    pub state: WifiConnectionState,
    /// 无法获取时为空。格式为高位在前的大写冒号分隔 MAC。
    pub mac_addr: String,
    /// 当前频率（MHz），零表示未知；驱动可按已有兼容策略提供回退值。
    pub frequency_mhz: u32,
    pub interface: Option<NetworkInterfaceId>,
}

/// 绕过短期缓存实时采样的本机无线网卡关联快照，用于入组各阶段区分「网卡空闲」「已关联本次目标 GO」与「用户刚连上其他 Wi-Fi」。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveWifiAssociation {
    pub state: WifiConnectionState,
    /// 当前已关联网络的 SSID（平台或权限不可读时为 `None`）。
    pub connected_ssid: Option<String>,
    pub interface: Option<NetworkInterfaceId>,
}

/// 独占关联所需资源并在释放时恢复网络。守卫仅由取得它的工作线程持有，
/// 以兼容具有线程约束的原生 API 句柄。驱动不得将恢复责任转移给业务。
pub trait P2pJoinGuard {
    /// 读取本次入组实际使用的接口，用于构造 ClientIntroduction。对端已指定信道时
    /// `include_frequency` 为 false，驱动可跳过频率查询。仅不支持按关联读取的守卫
    /// 返回 `None`；支持的守卫在字段读取失败时保留空地址或零频率，避免误用其他网卡。
    fn associated_wifi_info(&self, _include_frequency: bool) -> Option<WifiInterfaceInfo> {
        None
    }
}

/// 成功加入对端 Wi-Fi Direct 组后返回的已建立关联及其生命周期守卫。
pub struct P2pAssociation {
    /// 本机在 P2P 网段内获得的可用 IP 地址。
    pub local_addr: IpAddr,
    pub interface: NetworkInterfaceId,
    /// 持有至 P2P 传输结束；Drop 时清理临时配置并恢复原网络。
    pub guard: Box<dyn P2pJoinGuard>,
}

/// 关联成功不等于对端认证通过。取消和失败均应释放临时资源并尽力恢复原网络。
pub trait WifiP2pDriver: Send + Sync + 'static {
    /// 返回驱动静态/运行时探测的 P2P 能力。
    fn capabilities(&self) -> P2pCapabilities;

    /// 判断驱动是否能按指定 `role_pair_type` 完成客户端入组。
    ///
    /// 角色 1 是传统 GC:GO 入组。角色 4 是接入手机 SoftAP，除了关联热点外还要求
    /// 驱动能取得并确认 DHCP 地址。默认实现只承诺角色 1，平台驱动必须为确实支持
    /// SoftAP 入组的实现显式返回角色 4。
    fn supports_role_pair_type(&self, role_pair_type: i32) -> bool {
        role_pair_type == ROLE_PAIR_GC_GO
            && (self.capabilities().join_legacy_ap
                || self
                    .concurrency_capabilities()
                    .sta_gc
                    .is_usable_for_concurrent())
    }
    /// 直连协商或自检时查询本机无线接口与工作频率，可能触发系统位置权限；不可用时返回 `None`。
    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo>;

    /// 供设备发现、蓝牙广播与诊断快照使用。若查询频率需要位置权限，驱动必须覆盖此方法，
    /// 仅复用未过期的观测值，缺失时频率填 `0`。接口不可用时返回 `None`。
    fn passive_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        self.local_wifi_info()
    }

    /// 绕过驱动内部短期状态缓存（如 Windows 的 5 秒选卡缓存）实时读取无线网卡关联状态与当前 SSID。
    /// 默认从 `local_wifi_info()` 派生；具备缓存或可读取实时关联 SSID 的平台驱动必须覆盖本方法。
    fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
        self.local_wifi_info().map(|info| LiveWifiAssociation {
            state: info.state,
            connected_ssid: None,
            interface: info.interface,
        })
    }

    /// 按给定参数加入对端 GO 组；在 `stop` 触发时须尽快中止并返回错误。
    fn join_group(&self, config: &P2pJoinConfig, stop: StopToken)
        -> anyhow::Result<P2pAssociation>;

    /// 准入可在扫描或重试期间撤回。支持分步关联的驱动须在每次实际变更网络前复查。
    fn join_group_while(
        &self, config: &P2pJoinConfig, stop: StopToken, active: &dyn Fn() -> bool,
    ) -> anyhow::Result<P2pAssociation> {
        stop.check()?;
        anyhow::ensure!(active(), "Wi-Fi 入组许可已撤销");
        self.join_group(config, stop)
    }

    /// 带关联提交临界点复核的客户端入组入口：
    /// - 扫描探测阶段调用 `active()` 复核最新状态；
    /// - 驱动完成扫描、即将向操作系统写入/激活 `config.ssid` 关联前调用 `will_associate()`，
    ///   执行最后一次关联前实时网卡校验（拦截扫描期用户刚连接其他 Wi-Fi 的竞态），
    ///   通过后将入组状态切换至「目标网络关联中」。
    /// 默认转发至 `join_group_while`（保持全程处于关联前校验模式，直到 `join_group_while` 返回）。
    fn join_group_staged(
        &self,
        config: &P2pJoinConfig,
        stop: StopToken,
        active: &dyn Fn() -> bool,
        _will_associate: &dyn Fn() -> bool,
    ) -> anyhow::Result<P2pAssociation> {
        self.join_group_while(config, stop, active)
    }

    /// 返回无线网卡的五态并发能力画像；默认由旧 `capabilities()` 保守派生。
    fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        let caps = self.capabilities();
        WifiConcurrencyCapabilities {
            sta_go: if caps.host_autonomous_go {
                CapabilityState::Advertised
            } else {
                CapabilityState::Unsupported
            },
            sta_gc: CapabilityState::Unsupported,
            dual_sta: CapabilityState::Unknown,
            same_channel: if caps.host_autonomous_go {
                CapabilityState::Advertised
            } else {
                CapabilityState::Unsupported
            },
            multi_channel: CapabilityState::Unknown,
            ..Default::default()
        }
    }

    /// 按具体物理动作判断是否会打断当前主 Wi-Fi 连接。
    /// - `HostAutonomousGo` / `JoinConcurrentGc`：仅在对应并发能力处于可用状态时返回 `false`；
    /// - `JoinLegacySwitchSta`：除非主无线网卡已明确处于 `Disconnected`，否则恒返回 `true`。
    fn switches_primary_wifi_for(&self, action: P2pAction) -> bool {
        match action {
            P2pAction::HostAutonomousGo => {
                !self.concurrency_capabilities().sta_go.is_usable_for_concurrent()
            }
            P2pAction::JoinConcurrentGc => {
                !self.concurrency_capabilities().sta_gc.is_usable_for_concurrent()
            }
            P2pAction::JoinLegacySwitchSta => self
                .local_wifi_info()
                .is_none_or(|info| info.state != WifiConnectionState::Disconnected),
        }
    }

    /// 兼容旧调用的驱动级切网判定；优先按动作级语义转发。
    fn switches_primary_wifi(&self) -> bool {
        if self.capabilities().host_autonomous_go
            && !self.switches_primary_wifi_for(P2pAction::HostAutonomousGo)
        {
            return false;
        }
        self.switches_primary_wifi_for(P2pAction::JoinLegacySwitchSta)
    }

    /// 采集当前主网络状态快照，供 `NetworkProtectionGuard` 建组前后比对；不支持时返回 `None`。
    fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
        None
    }

    /// 抑制或恢复本进程主动发起的后台无线扫描（投屏播放期设为 `true` 以消除离信道卡顿）。
    fn set_background_scan_suppressed(&self, _suppressed: bool) {}

    /// 查询当前是否处于后台无线扫描抑制状态。
    fn is_background_scan_suppressed(&self) -> bool {
        false
    }

    /// 主动失效驱动内部的能力探测与接口缓存（网络变更、休眠唤醒或自检前调用）。
    fn invalidate_probe_cache(&self) {}

    /// 需要系统交互授权的独立客户端仅可由用户发起的出站任务使用，后台协商不得触发弹窗。
    fn concurrent_join_requires_prompt(&self) -> bool {
        false
    }

    /// 通过独立虚拟 P2P 客户端接口以不切主网方式加入对端 GO 组；默认不支持。
    fn join_concurrent_group(
        &self,
        _config: &P2pJoinConfig,
        _stop: StopToken,
        _active: &dyn Fn() -> bool,
    ) -> anyhow::Result<P2pAssociation> {
        anyhow::bail!("当前平台 Wi-Fi Direct 驱动不支持独立并发 P2P GC 入组")
    }

    /// 在本机独立虚拟网卡上建立 Autonomous GO 组；默认不支持，由具备虚拟网卡能力的平台驱动覆盖实现。
    fn host_group(
        &self,
        _config: &P2pHostConfig,
        _stop: StopToken,
    ) -> anyhow::Result<P2pHostedGroup> {
        anyhow::bail!("当前平台 Wi-Fi Direct 驱动不支持本地 Autonomous GO 建组")
    }

    /// 使用本次授权后的主网基线建组，返回建组后的观测值供策略复核。
    /// 驱动已执行主网检查时可直接返回该次观测，避免再次查询系统。
    fn host_group_with_baseline(
        &self,
        config: &P2pHostConfig,
        stop: StopToken,
        _baseline: Option<&PrimaryNetworkSnapshot>,
    ) -> anyhow::Result<(P2pHostedGroup, Option<PrimaryNetworkSnapshot>)> {
        let hosted = self.host_group(config, stop)?;
        Ok((hosted, self.snapshot_primary_network()))
    }
}

/// 无无线网卡或未装配驱动时使用，保持 WLAN 等其他介质仍可用。
#[derive(Default)]
pub struct NoWifiP2pDriver;

impl WifiP2pDriver for NoWifiP2pDriver {
    fn capabilities(&self) -> P2pCapabilities {
        P2pCapabilities::default()
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        None
    }

    fn join_group(&self, _: &P2pJoinConfig, stop: StopToken) -> anyhow::Result<P2pAssociation> {
        stop.check()?;
        anyhow::bail!("未装配 Wi-Fi P2P 驱动")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_driver_reports_no_capability_or_association() {
        let driver: &dyn WifiP2pDriver = &NoWifiP2pDriver;
        assert!(!driver.capabilities().join_legacy_ap);
        assert!(!driver.capabilities().host_autonomous_go);
        assert!(driver.switches_primary_wifi());
        assert!(driver.local_wifi_info().is_none());
        assert!(driver
            .join_group(&P2pJoinConfig::default(), StopToken::default())
            .is_err());
        assert!(driver
            .host_group(&P2pHostConfig::default(), StopToken::default())
            .is_err());
        assert!(driver.switches_primary_wifi_for(P2pAction::HostAutonomousGo));
        assert!(driver.switches_primary_wifi_for(P2pAction::JoinConcurrentGc));
        assert!(driver.switches_primary_wifi_for(P2pAction::JoinLegacySwitchSta));
    }

    #[test]
    fn action_level_switch_detection_distinguishes_concurrent_and_legacy_actions() {
        struct ConcurrentDriver {
            wifi_state: WifiConnectionState,
            sta_go: CapabilityState,
            sta_gc: CapabilityState,
        }

        impl WifiP2pDriver for ConcurrentDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: true,
                    host_autonomous_go: true,
                }
            }
            fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
                WifiConcurrencyCapabilities {
                    sta_go: self.sta_go,
                    sta_gc: self.sta_gc,
                    ..Default::default()
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: self.wifi_state,
                    ..Default::default()
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
        }

        let connected_go = ConcurrentDriver {
            wifi_state: WifiConnectionState::Connected,
            sta_go: CapabilityState::Advertised,
            sta_gc: CapabilityState::Unsupported,
        };
        assert!(!connected_go.switches_primary_wifi_for(P2pAction::HostAutonomousGo));
        assert!(connected_go.switches_primary_wifi_for(P2pAction::JoinConcurrentGc));
        // 即便支持虚拟 GO，回退到 Legacy STA 入组仍会切主网。
        assert!(connected_go.switches_primary_wifi_for(P2pAction::JoinLegacySwitchSta));

        let unstable_go = ConcurrentDriver {
            wifi_state: WifiConnectionState::Connected,
            sta_go: CapabilityState::Unstable,
            sta_gc: CapabilityState::Verified,
        };
        assert!(unstable_go.switches_primary_wifi_for(P2pAction::HostAutonomousGo));
        assert!(!unstable_go.switches_primary_wifi_for(P2pAction::JoinConcurrentGc));

        let idle_wifi = ConcurrentDriver {
            wifi_state: WifiConnectionState::Disconnected,
            sta_go: CapabilityState::Unsupported,
            sta_gc: CapabilityState::Unsupported,
        };
        assert!(!idle_wifi.switches_primary_wifi_for(P2pAction::JoinLegacySwitchSta));
    }

    #[test]
    fn physical_interface_lease_is_exclusive_and_released() {
        let token = P2pSessionToken::acquire().unwrap();
        assert!(P2pSessionToken::acquire().is_err());
        drop(token);
        assert!(P2pSessionToken::acquire().is_ok());
    }
}
