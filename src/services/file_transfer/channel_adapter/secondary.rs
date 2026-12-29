//! 自定义副身份使用独立的 SDK 注册表。只共享文件任务、确认和历史，不复用主身份的兼容入口。

use super::*;
use interconnect_core::sdk::{AuthenticatedTrust, ChannelDirection, MediumKind};

const MAC_TRANSFER: &str = "com.xiaomi.hyperConnect:miLyraShareTransfer";
const PCMANAGER_BASIC: &str = "pcmanager:miShareBasic";

struct SecondaryHandler {
    transfer: Arc<FileTransferEngine>,
    send: bool,
    receive: bool,
}

impl StreamChannelHandler for SecondaryHandler {
    fn on_stream(
        &self,
        ctx: StreamContext,
        mut stream: EncryptedChannelStream<'_>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            ctx.medium == MediumKind::Wlan
                && ctx.trust == AuthenticatedTrust::SameAccount
                && ctx.authenticated_account.as_deref().is_some_and(|uid| !uid.is_empty()),
            "副身份互传只允许同账号 WLAN 通道"
        );
        let _heavy = crate::host::memory::begin_heavy_work("mishare_file_stream");
        if stream.rate_coordinator().is_none() {
            stream.set_rate_coordinator(self.transfer.rate_coordinator());
        }
        match ctx.direction {
            ChannelDirection::Outbound => {
                anyhow::ensure!(self.send, "副身份未分配互传发送权限");
                self.transfer.serve_native_mishare(ctx, stream, true)
            }
            ChannelDirection::Inbound => {
                anyhow::ensure!(self.receive, "副身份未分配互传接收权限");
                super::super::channel_socket::serve_mishare_stream(
                    stream,
                    ctx.channel_id,
                    self.transfer.clone(),
                    ctx.authenticated_account.as_deref(),
                    true,
                )
            }
        }
    }
}

/// 收发共用 SDK 的规范服务名和租约。线路白名单单独限制对端可使用的完整名称，
/// 不能把规范服务名或裸别名当成对所有身份通用的线路。
pub(crate) fn register_secondary(
    registry: &ServiceRegistry,
    transfer: Arc<FileTransferEngine>,
    mode: DeviceMode,
    send: bool,
    receive: bool,
) -> anyhow::Result<()> {
    if !send && !receive {
        return Ok(());
    }
    let mut profile = same_account_wlan_profile();
    profile.allowed_wire_services = match mode {
        DeviceMode::OtherPc => vec![MOBILE_TRANSFER.into(), PCMANAGER_TRANSFER.into()],
        DeviceMode::MacBook => {
            let wire = mode.mishare();
            profile.app_id = Some(wire.app_id.into());
            profile.platform_type = wire.platform_type;
            vec![MOBILE_TRANSFER.into(), MAC_TRANSFER.into()]
        }
        DeviceMode::XiaomiPc => {
            // 模块 02 的普通互传回退只适用于手机包完整线路。允许解析探询，
            // 由 SDK 核对同网后回复 52020，是否再申请 WLAN 由对端决定。
            if receive {
                profile.accept_p2p_upgrade_fallback = true;
                profile.lan_fallback_wire_service = Some(MOBILE_TRANSFER.into());
            }
            vec![
                MOBILE_TRANSFER.into(),
                PCMANAGER_TRANSFER.into(),
                MISHARE_SERVICE_NAME.into(),
                PCMANAGER_BASIC.into(),
            ]
        }
        DeviceMode::XiaomiPad => anyhow::bail!("平板与小米电脑共用档案，不支持副身份互传"),
    };
    profile.outbound_open_timeout = std::time::Duration::from_millis(profile.wire_timeout_ms.into());
    registry.register_stream(
        ServiceSpec {
            canonical_name: MISHARE_SERVICE_NAME.into(),
            aliases: profile.allowed_wire_services.iter()
                .filter(|name| name.as_str() != MISHARE_SERVICE_NAME)
                .cloned()
                .collect(),
            capability_mask: 0,
            profile: ChannelProfile {
                trust_policy: TrustPolicy::SameAccount,
                medium_policy: MediumPolicy::WlanOnly,
                idle_timeout: crate::continuity::channel_rpc::BUSINESS_PACKET_TIMEOUT,
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(SecondaryHandler { transfer, send, receive }),
    )?;
    registry.set_wlan_profile(MISHARE_SERVICE_NAME, profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secondary_profiles_are_bound_to_their_own_wlan_wire_names() {
        let root = std::env::temp_dir().join(format!("secondary-share-{}", uuid::Uuid::new_v4()));
        let transfer = Arc::new(FileTransferEngine::new(&root, &root));
        for (mode, inbound) in [
            (DeviceMode::MacBook, MAC_TRANSFER),
            (DeviceMode::OtherPc, PCMANAGER_TRANSFER),
            (DeviceMode::XiaomiPc, PCMANAGER_BASIC),
        ] {
            let registry = ServiceRegistry::default();
            register_secondary(&registry, transfer.clone(), mode, false, false).unwrap();
            assert!(!registry.contains(MISHARE_SERVICE_NAME));
            register_secondary(&registry, transfer.clone(), mode, true, true).unwrap();
            let wire = mode.mishare();
            let profile = registry.wlan_profile(wire.target).unwrap();
            assert_eq!(profile.allowed_wire_services.len(), if mode == DeviceMode::XiaomiPc { 4 } else { 2 });
            assert_eq!(profile.platform_type, wire.platform_type);
            assert_eq!(profile.allowed_wire_trust_levels, [0x30]);
            assert!(!profile.allow_p2p_upgrade);
            assert_eq!(profile.accept_p2p_upgrade_fallback, mode == DeviceMode::XiaomiPc);
            assert_eq!(profile.lan_fallback_wire_service.as_deref(),
                (mode == DeviceMode::XiaomiPc).then_some(MOBILE_TRANSFER));
            assert!(profile.lan_fallback_probe_wire_service.is_none());
            for name in [inbound, wire.target] {
                assert!(profile.allowed_wire_services.iter().any(|allowed| allowed == name));
                let channel = registry.profile(name).unwrap();
                assert_eq!(channel.trust_policy, TrustPolicy::SameAccount);
                assert_eq!(channel.medium_policy, MediumPolicy::WlanOnly);
            }
            for name in ["miLyraShareTransfer", "fixture:miLyraShareTransfer", "pcmanager:miNfcShare", CROSS_FILE_SERVICE_NAME] {
                assert!(!registry.contains(name));
            }
        }
        let sender = ServiceRegistry::default();
        register_secondary(&sender, transfer, DeviceMode::XiaomiPc, true, false).unwrap();
        let profile = sender.wlan_profile(MOBILE_TRANSFER).unwrap();
        assert!(!profile.accept_p2p_upgrade_fallback && !profile.allow_p2p_upgrade);
        assert!(profile.lan_fallback_wire_service.is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}
