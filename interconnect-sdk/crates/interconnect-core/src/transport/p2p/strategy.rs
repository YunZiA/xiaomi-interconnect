//! 双轨智能连接策略引擎：桌面端主动出站选路（P0～P7）与手机端被动入站协议适配裁决。

use super::compatibility::EffectiveCompatibilityPolicy;
use crate::driver_api::wifi_p2p::{
    NetworkAdvancedSettings, WifiConcurrencyCapabilities, WifiDirectMode,
};
use serde::{Deserialize, Serialize};

/// 连接路径分级（P0～P7，按断网风险与优先级排序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPath {
    /// P0：复用已认证的可用局域网或共享物理连接。
    ReuseAuthenticated,
    /// P1：同一局域网 KCP / Express TCP。
    SameSubnetLan,
    /// P2：已验证或受控探测的 `STA + GO` 同信道并发。
    ConcurrentStaGoScc,
    /// P3：已验证或受控探测的 `STA + 独立 P2P GC` 并发。
    ConcurrentStaGc,
    /// P4：跨信道（MCC）并发直连。
    ConcurrentMultiChannel,
    /// P5：BLE GATT 数据传输（仅限支持的业务且非 `LanOnly` 模式）。
    BleGatt,
    /// P6：临时切离路由器，主网卡加入手机 GO（仅 `AllowSwitch` 授权启用）。
    LegacySwitchToPhoneGo,
    /// P7：连接手机个人热点（仅用户显式触发）。
    PersonalHotspot,
}

impl ConnectionPath {
    /// 返回供日志与诊断展示的小写路径标识符。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReuseAuthenticated => "reuse_authenticated",
            Self::SameSubnetLan => "same_subnet_lan",
            Self::ConcurrentStaGoScc => "concurrent_sta_go_scc",
            Self::ConcurrentStaGc => "concurrent_sta_gc",
            Self::ConcurrentMultiChannel => "concurrent_multi_channel",
            Self::BleGatt => "ble_gatt",
            Self::LegacySwitchToPhoneGo => "legacy_switch_to_phone_go",
            Self::PersonalHotspot => "personal_hotspot",
        }
    }
}

/// 桌面端主动出站（Outbound）选路输入上下文。
#[derive(Debug, Clone, Default)]
pub struct OutboundRouteContext {
    pub mode: WifiDirectMode,
    pub advanced: NetworkAdvancedSettings,
    pub has_authenticated_link: bool,
    pub peer_on_lan: bool,
    pub lan_allowed_by_protocol: bool,
    pub ble_supported_by_service: bool,
    pub capabilities: WifiConcurrencyCapabilities,
    pub compatibility: EffectiveCompatibilityPolicy,
    pub legacy_switch_available: bool,
    /// 当前物理 Wi-Fi 网卡处于空闲未连接态（例如电脑有线上网），使用空闲网卡入组不会打断主网。
    pub idle_wifi_non_disruptive_join: bool,
    pub personal_hotspot_explicitly_requested: bool,
}

/// 计算桌面端主动出站（Outbound）的有序候选路径列表。
///
/// 硬性不变量：
/// - `WifiDirectMode::LanOnly` 严格仅输出 `[P0?, P1?]`，零 P2P 且零 BLE 文件传输回退；
/// - `WifiDirectMode::ConcurrentOnly` 绝不输出 `LegacySwitchToPhoneGo`（P6）；
/// - `PersonalHotspot`（P7）仅在用户显式触发时加入候选。
pub fn select_outbound_paths(ctx: &OutboundRouteContext) -> Vec<ConnectionPath> {
    let mut paths = Vec::new();
    if ctx.has_authenticated_link {
        paths.push(ConnectionPath::ReuseAuthenticated);
    }

    let can_use_lan = ctx.peer_on_lan && ctx.lan_allowed_by_protocol;
    if ctx.mode == WifiDirectMode::LanOnly {
        if can_use_lan {
            paths.push(ConnectionPath::SameSubnetLan);
        }
        return paths;
    }

    let sta_go_usable = ctx.capabilities.sta_go.is_usable_for_concurrent()
        && !ctx.compatibility.disable_concurrent_go;
    let sta_gc_usable = ctx.capabilities.sta_gc.is_usable_for_concurrent()
        && !ctx.compatibility.disable_concurrent_gc;
    let mcc_usable = (sta_go_usable || sta_gc_usable)
        && ctx.capabilities.multi_channel.is_usable_for_concurrent()
        && !ctx.compatibility.disable_mcc;

    if can_use_lan && ctx.advanced.prefer_lan_when_concurrent {
        paths.push(ConnectionPath::SameSubnetLan);
    }

    if sta_go_usable {
        paths.push(ConnectionPath::ConcurrentStaGoScc);
    }
    if sta_gc_usable {
        paths.push(ConnectionPath::ConcurrentStaGc);
    }
    if mcc_usable {
        paths.push(ConnectionPath::ConcurrentMultiChannel);
    }

    if can_use_lan && !ctx.advanced.prefer_lan_when_concurrent {
        paths.push(ConnectionPath::SameSubnetLan);
    }

    if ctx.ble_supported_by_service {
        paths.push(ConnectionPath::BleGatt);
    }
    let legacy_permitted = ctx.mode == WifiDirectMode::AllowSwitch
        || (ctx.mode == WifiDirectMode::ConcurrentOnly && ctx.idle_wifi_non_disruptive_join);
    if legacy_permitted && ctx.legacy_switch_available {
        paths.push(ConnectionPath::LegacySwitchToPhoneGo);
    }
    if ctx.personal_hotspot_explicitly_requested {
        paths.push(ConnectionPath::PersonalHotspot);
    }

    paths
}

/// 手机端被动入站（Inbound Upgrade）协议适配裁决结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InboundProtocolVerdict {
    /// 直接走现有局域网 WLAN (128) 受理（如类型 21 纯局域网接收或 MacBook 同网）。
    AcceptWlan,
    /// 回复错误码 `52020`，促使手机端回落同网 `WLAN (128)`。
    FallbackWlan52020,
    /// 回复 `52020` 并由桌面端反向发起 `WLAN (128)` 投屏接管（`com.xiaomi.mirror:cast`）。
    FallbackWlan52020WithReverseTakeover,
    /// 拉起本机独立虚拟网卡 Autonomous GO（不切换主 Wi-Fi）。
    PrepareLocalGo,
    /// 通过独立虚拟 P2P GC 接口加入对端 GO（不切换主 Wi-Fi）。
    JoinConcurrentGc,
    /// 允许回复 `can_be_client = true` 走物理切网入组（仅 `AllowSwitch` 授权下允许）。
    AllowLegacyClientReply,
    /// 拒绝升级并引导用户启用小米电脑「纯局域网接收（类型 21）」副身份。
    RejectGuideLanReceiver,
    /// 拒绝升级并提示用户将手机与电脑接入同一局域网。
    RejectPromptSameLan,
}

const DEVICE_TYPE_MACBOOK: u32 = 14;
const DEVICE_TYPE_LAN_RECEIVER: u32 = 21;
const SERVICE_PCMANAGER_MISHARE: &str = "pcmanager:miLyraShareTransfer";
const SERVICE_MIRROR_CAST: &str = "com.xiaomi.mirror:cast";

/// 按「设备身份 + 入站线路名 + 网络模式 + 本机并发能力」执行被动入站协议适配裁决。
#[allow(clippy::too_many_arguments)]
pub fn decide_inbound_protocol_strategy(
    local_device_type: u32,
    service_name: &str,
    peer_on_lan: bool,
    mode: WifiDirectMode,
    advanced: NetworkAdvancedSettings,
    can_host_concurrent_go: bool,
    can_join_concurrent_gc: bool,
    can_legacy_client_join: bool,
) -> InboundProtocolVerdict {
    decide_inbound_protocol_strategy_with_idle_wifi(
        local_device_type,
        service_name,
        peer_on_lan,
        mode,
        advanced,
        can_host_concurrent_go,
        can_join_concurrent_gc,
        can_legacy_client_join,
        false,
    )
}

/// 在 `decide_inbound_protocol_strategy` 基础上显式传入“空闲 Wi-Fi 非破坏性入组”基线标记。
#[allow(clippy::too_many_arguments)]
pub fn decide_inbound_protocol_strategy_with_idle_wifi(
    local_device_type: u32,
    service_name: &str,
    peer_on_lan: bool,
    mode: WifiDirectMode,
    advanced: NetworkAdvancedSettings,
    can_host_concurrent_go: bool,
    can_join_concurrent_gc: bool,
    can_legacy_client_join: bool,
    idle_wifi_non_disruptive: bool,
) -> InboundProtocolVerdict {
    let concurrent_allows_idle_legacy = idle_wifi_non_disruptive && can_legacy_client_join;
    // 1. 小米电脑副身份（类型 21）：纯同账号 WLAN (128) 入站，零切网风险。
    if local_device_type == DEVICE_TYPE_LAN_RECEIVER {
        return InboundProtocolVerdict::AcceptWlan;
    }

    // 2. MacBook（类型 14）：同网原生走 WLAN (128)，异网仅在允许的路径下继续。
    if local_device_type == DEVICE_TYPE_MACBOOK {
        if peer_on_lan {
            return InboundProtocolVerdict::AcceptWlan;
        }
        return match mode {
            WifiDirectMode::LanOnly => InboundProtocolVerdict::RejectPromptSameLan,
            WifiDirectMode::ConcurrentOnly => {
                if can_host_concurrent_go {
                    InboundProtocolVerdict::PrepareLocalGo
                } else if can_join_concurrent_gc {
                    InboundProtocolVerdict::JoinConcurrentGc
                } else if concurrent_allows_idle_legacy {
                    InboundProtocolVerdict::AllowLegacyClientReply
                } else {
                    InboundProtocolVerdict::RejectPromptSameLan
                }
            }
            WifiDirectMode::AllowSwitch => {
                if can_host_concurrent_go {
                    InboundProtocolVerdict::PrepareLocalGo
                } else if can_join_concurrent_gc {
                    InboundProtocolVerdict::JoinConcurrentGc
                } else if can_legacy_client_join {
                    InboundProtocolVerdict::AllowLegacyClientReply
                } else {
                    InboundProtocolVerdict::RejectPromptSameLan
                }
            }
        };
    }

    // 3. 小米电脑（类型 4）`pcmanager:miLyraShareTransfer`：
    // 手机侧收到 52020 无 WLAN 回退，且剥离 P2P 位报 36018；ConcurrentOnly 下绝不回发破坏主网的 can_be_client=true。
    if service_name == SERVICE_PCMANAGER_MISHARE {
        return match mode {
            WifiDirectMode::LanOnly => InboundProtocolVerdict::RejectGuideLanReceiver,
            WifiDirectMode::ConcurrentOnly => {
                if can_host_concurrent_go {
                    InboundProtocolVerdict::PrepareLocalGo
                } else if can_join_concurrent_gc {
                    InboundProtocolVerdict::JoinConcurrentGc
                } else if concurrent_allows_idle_legacy {
                    InboundProtocolVerdict::AllowLegacyClientReply
                } else {
                    InboundProtocolVerdict::RejectGuideLanReceiver
                }
            }
            WifiDirectMode::AllowSwitch => {
                if can_host_concurrent_go {
                    InboundProtocolVerdict::PrepareLocalGo
                } else if can_join_concurrent_gc {
                    InboundProtocolVerdict::JoinConcurrentGc
                } else if can_legacy_client_join {
                    InboundProtocolVerdict::AllowLegacyClientReply
                } else {
                    InboundProtocolVerdict::RejectGuideLanReceiver
                }
            }
        };
    }

    // 4. 小米电脑（类型 4）`com.xiaomi.mirror:cast`：同网优先 52020 + 桌面反向 WLAN (128) 接管。
    if service_name == SERVICE_MIRROR_CAST {
        if peer_on_lan && (mode == WifiDirectMode::LanOnly || advanced.prefer_lan_when_concurrent) {
            return InboundProtocolVerdict::FallbackWlan52020WithReverseTakeover;
        }
        return match mode {
            WifiDirectMode::LanOnly => InboundProtocolVerdict::RejectPromptSameLan,
            WifiDirectMode::ConcurrentOnly => {
                if can_host_concurrent_go {
                    InboundProtocolVerdict::PrepareLocalGo
                } else if can_join_concurrent_gc {
                    InboundProtocolVerdict::JoinConcurrentGc
                } else if concurrent_allows_idle_legacy {
                    InboundProtocolVerdict::AllowLegacyClientReply
                } else if peer_on_lan {
                    InboundProtocolVerdict::FallbackWlan52020WithReverseTakeover
                } else {
                    InboundProtocolVerdict::RejectPromptSameLan
                }
            }
            WifiDirectMode::AllowSwitch => {
                if can_host_concurrent_go {
                    InboundProtocolVerdict::PrepareLocalGo
                } else if can_join_concurrent_gc {
                    InboundProtocolVerdict::JoinConcurrentGc
                } else if can_legacy_client_join {
                    InboundProtocolVerdict::AllowLegacyClientReply
                } else if peer_on_lan {
                    InboundProtocolVerdict::FallbackWlan52020WithReverseTakeover
                } else {
                    InboundProtocolVerdict::RejectPromptSameLan
                }
            }
        };
    }

    // 5. `com.miui.mishare.connectivity:miLyraShareTransfer` 及其他支持 52020 回退的线路。
    if peer_on_lan && (mode == WifiDirectMode::LanOnly || advanced.prefer_lan_when_concurrent) {
        return InboundProtocolVerdict::FallbackWlan52020;
    }
    match mode {
        WifiDirectMode::LanOnly => InboundProtocolVerdict::RejectPromptSameLan,
        WifiDirectMode::ConcurrentOnly => {
            if can_host_concurrent_go {
                InboundProtocolVerdict::PrepareLocalGo
            } else if can_join_concurrent_gc {
                InboundProtocolVerdict::JoinConcurrentGc
            } else if concurrent_allows_idle_legacy {
                InboundProtocolVerdict::AllowLegacyClientReply
            } else if peer_on_lan {
                InboundProtocolVerdict::FallbackWlan52020
            } else {
                InboundProtocolVerdict::RejectPromptSameLan
            }
        }
        WifiDirectMode::AllowSwitch => {
            if can_host_concurrent_go {
                InboundProtocolVerdict::PrepareLocalGo
            } else if can_join_concurrent_gc {
                InboundProtocolVerdict::JoinConcurrentGc
            } else if can_legacy_client_join {
                InboundProtocolVerdict::AllowLegacyClientReply
            } else if peer_on_lan {
                InboundProtocolVerdict::FallbackWlan52020
            } else {
                InboundProtocolVerdict::RejectPromptSameLan
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::wifi_p2p::CapabilityState;

    #[test]
    fn lan_only_strictly_returns_only_p0_and_p1_with_zero_p2p_or_ble() {
        let ctx = OutboundRouteContext {
            mode: WifiDirectMode::LanOnly,
            advanced: NetworkAdvancedSettings::default(),
            has_authenticated_link: true,
            peer_on_lan: true,
            lan_allowed_by_protocol: true,
            ble_supported_by_service: true,
            capabilities: WifiConcurrencyCapabilities {
                sta_go: CapabilityState::Verified,
                sta_gc: CapabilityState::Verified,
                multi_channel: CapabilityState::Verified,
                ..Default::default()
            },
            compatibility: EffectiveCompatibilityPolicy::default(),
            legacy_switch_available: true,
            idle_wifi_non_disruptive_join: false,
            personal_hotspot_explicitly_requested: true,
        };
        assert_eq!(
            select_outbound_paths(&ctx),
            vec![
                ConnectionPath::ReuseAuthenticated,
                ConnectionPath::SameSubnetLan
            ]
        );

        let no_lan = OutboundRouteContext {
            has_authenticated_link: false,
            peer_on_lan: false,
            ..ctx
        };
        assert!(select_outbound_paths(&no_lan).is_empty());
    }

    #[test]
    fn concurrent_only_never_includes_legacy_switch() {
        let ctx = OutboundRouteContext {
            mode: WifiDirectMode::ConcurrentOnly,
            advanced: NetworkAdvancedSettings::default(),
            has_authenticated_link: false,
            peer_on_lan: false,
            lan_allowed_by_protocol: true,
            ble_supported_by_service: true,
            capabilities: WifiConcurrencyCapabilities {
                sta_go: CapabilityState::Advertised,
                sta_gc: CapabilityState::Unsupported,
                multi_channel: CapabilityState::Unsupported,
                ..Default::default()
            },
            compatibility: EffectiveCompatibilityPolicy::default(),
            legacy_switch_available: true,
            idle_wifi_non_disruptive_join: false,
            personal_hotspot_explicitly_requested: false,
        };
        let paths = select_outbound_paths(&ctx);
        assert_eq!(
            paths,
            vec![ConnectionPath::ConcurrentStaGoScc, ConnectionPath::BleGatt]
        );
        assert!(!paths.contains(&ConnectionPath::LegacySwitchToPhoneGo));
    }

    #[test]
    fn inbound_protocol_matrix_matches_specification() {
        let adv = NetworkAdvancedSettings::default();
        // 类型 21 副身份始终走 WLAN。
        assert_eq!(
            decide_inbound_protocol_strategy(
                21,
                "pcmanager:miLyraShareTransfer",
                true,
                WifiDirectMode::LanOnly,
                adv,
                false,
                false,
                false,
            ),
            InboundProtocolVerdict::AcceptWlan
        );

        // 类型 4 pcmanager:miLyraShareTransfer：ConcurrentOnly 下无并发 GO 时绝不返回 AllowLegacyClientReply。
        assert_eq!(
            decide_inbound_protocol_strategy(
                4,
                "pcmanager:miLyraShareTransfer",
                true,
                WifiDirectMode::ConcurrentOnly,
                adv,
                false,
                false,
                true,
            ),
            InboundProtocolVerdict::RejectGuideLanReceiver
        );
        assert_eq!(
            decide_inbound_protocol_strategy(
                4,
                "pcmanager:miLyraShareTransfer",
                true,
                WifiDirectMode::ConcurrentOnly,
                adv,
                true,
                false,
                true,
            ),
            InboundProtocolVerdict::PrepareLocalGo
        );
        assert_eq!(
            decide_inbound_protocol_strategy(
                4,
                "pcmanager:miLyraShareTransfer",
                true,
                WifiDirectMode::AllowSwitch,
                adv,
                false,
                false,
                true,
            ),
            InboundProtocolVerdict::AllowLegacyClientReply
        );

        // 类型 4 com.xiaomi.mirror:cast 同网走 52020 + 反向 WLAN 接管。
        assert_eq!(
            decide_inbound_protocol_strategy(
                4,
                "com.xiaomi.mirror:cast",
                true,
                WifiDirectMode::ConcurrentOnly,
                adv,
                true,
                false,
                true,
            ),
            InboundProtocolVerdict::FallbackWlan52020WithReverseTakeover
        );

        // 类型 4 com.miui.mishare.connectivity:miLyraShareTransfer 同网走 52020 回落 WLAN。
        assert_eq!(
            decide_inbound_protocol_strategy(
                4,
                "com.miui.mishare.connectivity:miLyraShareTransfer",
                true,
                WifiDirectMode::ConcurrentOnly,
                adv,
                true,
                false,
                true,
            ),
            InboundProtocolVerdict::FallbackWlan52020
        );

        // MacBook 类型 14：同网 AcceptWlan，异网 LanOnly 提示同网。
        assert_eq!(
            decide_inbound_protocol_strategy(
                14,
                "com.miui.mishare.connectivity:miLyraShareTransfer",
                true,
                WifiDirectMode::LanOnly,
                adv,
                false,
                false,
                false,
            ),
            InboundProtocolVerdict::AcceptWlan
        );
        assert_eq!(
            decide_inbound_protocol_strategy(
                14,
                "com.miui.mishare.connectivity:miLyraShareTransfer",
                false,
                WifiDirectMode::LanOnly,
                adv,
                false,
                false,
                true,
            ),
            InboundProtocolVerdict::RejectPromptSameLan
        );
    }
}
