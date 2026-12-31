//! 将业务归属映射到发现声明、主题和通道准入。共享处理器不共享引擎开关。
//! 互传只有接收者发布发现服务。远程文件只由电脑主动向手机打开通道。

use super::*;
use crate::host::config::AppConfig;
use anyhow::Result;
use interconnect_core::sdk::{host_adapter::LocalDeviceDescriptor, ServiceRegistry, TopicKey};

const SERVICES: &[(Business, &str)] = &[
    (Business::Clipboard, "universalClipboard"),
    (Business::RemoteFile, "DistributedFile"),
    (Business::RemoteFile, "com.milink.service:DistributedFileServer"),
    (Business::Notification, "NotificationTrans"),
    (Business::Ring, "com.milink.service:shared_channel"),
    (Business::Hotspot, "com.xiaomi.hyperConnect:LyraAccountApService"),
    (Business::Mirror, "cast"),
    (Business::Mirror, "miplayService"),
    (Business::Mirror, "miHandoff"),
    (Business::Mirror, "aiAction"),
    (Business::Mirror, "com.xiaomi.mirror:RecentApps"),
    (Business::Mirror, crate::services::trust_service::SERVICE),
];

pub(in crate::runtime) fn filter_advertisement(
    local: &mut LocalDeviceDescriptor, primary: DeviceMode, plan: IdentityPlan, clipboard_enabled: bool,
) {
    let Some(mode) = DeviceMode::from_device_type(local.device_type) else { return };
    let owns = |business| plan.owner(primary, business) == Some(mode);
    local.capabilities.business_services.retain(|s| {
        match s.service_name.as_str() {
            "universalClipboard" | "UniversalClipboard" => clipboard_enabled && owns(Business::Clipboard),
            "cast" | "miplayService" | "RecentApps" => owns(Business::Mirror),
            "mitrustservice" => owns(Business::Mirror) && mode.supports_phone_unlock(),
            "notifi_trans" | "NotificationTrans" => owns(Business::Notification),
            "shared_channel" => owns(Business::Ring),
            "LyraAccountApService" => owns(Business::Hotspot),
            // miLyraShare 是发现标记。副身份只声明已注册的普通 WLAN 收件线路，
            // 不提供固定端口、跨端文件分享或一碰传等电脑兼容入口。
            "miLyraShare" | "milyraShare" | "miLyraShareTransfer" => owns(Business::Receive),
            "miShareBasic" => owns(Business::Receive) && (mode == primary || mode == DeviceMode::XiaomiPc),
            "00270525" | "com.miui.mishare.connectivity.ExpressChannel" | "CrossFileShare"
                | "miOneHopShareBasic" | "miOneHopShareAdvance" => mode == primary && owns(Business::Receive),
            _ => mode == primary,
        }
    });
    if mode != primary || !owns(Business::Receive) {
        local.capabilities.mdns_extensions.clear();
    }
}

fn enabled(config: &AppConfig, business: Business) -> bool {
    config.cross_device_flow_enabled && match business {
        Business::Clipboard => config.clipboard_sync_enabled,
        Business::Mirror => config.mirror_relay_enabled,
        Business::Notification => config.notification_relay_enabled,
        _ => true,
    }
}

pub(super) fn register(
    runtime: &Runtime, registry: &ServiceRegistry, config: &AppConfig, mode: DeviceMode,
) -> Result<()> {
    let owns = |business| runtime.business_mode(business) == Some(mode);
    for &(business, name) in SERVICES {
        if owns(business) {
            let service_enabled = if name == crate::services::trust_service::SERVICE {
                enabled(config, business) && mode.supports_phone_unlock()
            } else {
                enabled(config, business)
            };
            registry.register_shared_handler(&runtime.plugin_host.registry, name, service_enabled)?;
        }
    }
    if owns(Business::Mirror) {
        // 类型 4 的同网试探需要 52020 和反向 WLAN 接管。允许识别试探不代表允许实际升级。
        // 必须按副身份配置，不能沿用主身份的直连或回退策略。
        use crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME;
        let mut profile = registry.wlan_profile(MIRROR_CAST_FULL_SERVICE_NAME)
            .ok_or_else(|| anyhow::anyhow!("副身份投屏缺少 WLAN 线路配置"))?;
        profile.allow_p2p_upgrade = false;
        profile.accept_p2p_upgrade_fallback = mode == DeviceMode::XiaomiPc;
        profile.lan_fallback_wire_service = (mode == DeviceMode::XiaomiPc)
            .then(|| MIRROR_CAST_FULL_SERVICE_NAME.to_owned());
        registry.set_wlan_profile(MIRROR_CAST_FULL_SERVICE_NAME, profile)?;
    }
    if owns(Business::Send) || owns(Business::Receive) {
        crate::services::file_transfer::channel_adapter::register_secondary(
            registry, runtime.file_transfer.clone(), mode, owns(Business::Send), owns(Business::Receive),
        )?;
    }
    Ok(())
}

impl Runtime {
    /// 身份变更发生在两代服务之间。先恢复主身份默认配置，再应用用户的归属表。
    pub(in crate::runtime) fn configure_business_owners(&self) -> Result<()> {
        let config = self.settings.read()?.clone();
        crate::runtime::service_registration::configure_identity(&self.plugin_host, &config)?;
        self.configure_transfer_channels()?;
        self.sync_business_owners(&config)
    }

    pub(in crate::runtime) fn sync_business_owners(&self, config: &AppConfig) -> Result<()> {
        let primary = config.device_mode;
        let plan = self.identity_plan();
        let owns = |business| plan.owner(primary, business) == Some(primary);
        let send = owns(Business::Send);
        let receive = owns(Business::Receive);
        self.file_transfer.set_primary_routing(send, receive);
        let host = &self.plugin_host;
        let relay = |b| enabled(config, b) && plan.owner(primary, b).is_some();
        host.notify_trans.set_relay_enabled(relay(Business::Notification));
        host.set_mirror_ownership(relay(Business::Mirror), owns(Business::Mirror));
        host.mirror_cast.set_local_device_mode(
            plan.owner(primary, Business::Mirror).unwrap_or(primary),
        );
        let additional = self.identities.active_engines();
        for &(business, name) in SERVICES {
            let active = enabled(config, business);
            // 兼容原单身份开关对辅助服务的行为；OtherPc 身份绝不启用 mitrustservice。
            let primary_active = owns(business) && match business {
                Business::RemoteFile | Business::Hotspot | Business::Ring => true,
                Business::Mirror if name == crate::services::trust_service::SERVICE => {
                    primary.supports_phone_unlock()
                }
                Business::Mirror if name.ends_with(":RecentApps") => true,
                _ => active,
            };
            if host.registry.is_enabled(name) != primary_active {
                self.engine.set_service_enabled(name, primary_active)?;
            }
            for engine in &additional {
                if engine.registry().contains(name) && engine.registry().is_enabled(name) != active {
                    engine.set_service_enabled(name, active)?;
                }
            }
        }
        self.engine.set_service_enabled("miShareBasic", config.cross_device_flow_enabled && (send || receive))?;
        self.engine.set_service_enabled("CrossFileShare", config.cross_device_flow_enabled
            && primary != DeviceMode::OtherPc && receive)?;
        let clipboard = enabled(config, Business::Clipboard);
        crate::services::clipboard::topic_handler::set_enabled(&self.engine, clipboard && owns(Business::Clipboard))?;
        for name in [crate::services::notify_trans::TOPIC, "NotificationTrans"] {
            self.engine.set_topic_enabled(&TopicKey::Dynamic(name.into()), owns(Business::Notification))?;
        }
        if let Some(engine) = self.business_engine(Business::Clipboard).filter(|_| !owns(Business::Clipboard)) {
            crate::services::clipboard::topic_handler::set_enabled(&engine, clipboard)?;
        }
        self.identities.refresh_descriptors(config)?;
        Ok(())
    }
}
