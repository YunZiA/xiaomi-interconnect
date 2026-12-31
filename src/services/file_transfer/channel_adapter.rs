//! 已认证互传数据通道登记。控制、ExpressDataSocket 和落盘仍由文件传输业务处理。

use super::FileTransferEngine;
use crate::host::device_profile::DeviceMode;
use interconnect_core::sdk::{
    ChannelProfile, EncryptedChannelStream, InlineBusinessHandler, InlineBusinessRegistry,
    InlineRouteContext, InlineTrustPolicy, LanFallbackProbeStatus, MediumPolicy, ServiceRegistry,
    ServiceSpec, StreamChannelHandler, StreamContext, TrustPolicy, WlanChannelProfile,
};
use std::sync::Arc;

mod secondary;
pub(crate) use secondary::register_secondary;

struct MiShareStreamHandler(Arc<FileTransferEngine>);

pub(super) const MISHARE_SERVICE_NAME: &str = "com.miui.mishare.connectivity:miShareBasic";
const PCMANAGER_TRANSFER: &str = "pcmanager:miLyraShareTransfer";
const MOBILE_TRANSFER: &str = "com.miui.mishare.connectivity:miLyraShareTransfer";
const MAC_TRANSFER: &str = "com.xiaomi.hyperConnect:miLyraShareTransfer";
const PCMANAGER_NFC_SHARE: &str = "pcmanager:miNfcShare";
const MISHARE_ALIASES: &[&str] = &[
    "miShareBasic",
    "miShare",
    "mishare",
    "miLyraShare",
    "milyraShare",
    "miLyraShareTransfer",
    "ExpressChannel",
    "com.miui.mishare.connectivity.ExpressChannel",
    "miOneHopShare",
    "miOneHopShareBasic",
    "miOneHopShareAdvance",
    "miNfcShare",
    "00270525",
    "00370E2E",
];
const CROSS_FILE_SERVICE_NAME: &str = "com.xiaomi.mirror:CrossFileShare";

/// 独立接收端只注册两个完整线路名。协商端口的生命周期隶属本次认证流，
/// 不改动主身份共享的 Express 监听、收件确认或出站任务。
struct LanReceiverHandler(Arc<FileTransferEngine>);

impl StreamChannelHandler for LanReceiverHandler {
    fn on_stream(&self, ctx: StreamContext, stream: EncryptedChannelStream<'_>) -> anyhow::Result<()> {
        use interconnect_core::sdk::{AuthenticatedTrust, ChannelDirection, MediumKind};
        anyhow::ensure!(
            ctx.direction == ChannelDirection::Inbound && ctx.medium == MediumKind::Wlan
                && ctx.trust == AuthenticatedTrust::SameAccount && ctx.authenticated_account.is_some(),
            "局域网接收只允许同账号 WLAN 入站通道"
        );
        super::channel_socket::serve_mishare_stream(
            stream, ctx.channel_id, self.0.clone(), ctx.authenticated_account.as_deref(), true,
        )
    }
}

pub(crate) fn register_lan_receiver(
    registry: &ServiceRegistry,
    transfer: Arc<FileTransferEngine>,
) -> anyhow::Result<()> {
    registry.register_stream(ServiceSpec {
        canonical_name: MOBILE_TRANSFER.into(),
        aliases: vec![PCMANAGER_TRANSFER.into()],
        capability_mask: 0,
        profile: ChannelProfile {
            trust_policy: TrustPolicy::SameAccount,
            medium_policy: MediumPolicy::WlanOnly,
            idle_timeout: crate::continuity::channel_rpc::BUSINESS_PACKET_TIMEOUT,
        },
        mdns_extensions: Vec::new(),
    }, Arc::new(LanReceiverHandler(transfer)))?;
    registry.set_wlan_profile(MOBILE_TRANSFER, other_pc_wlan_profile())
}

/// 类型 21 接收端只接受已登记的普通互传线路。NFC 线路属于主小米电脑协议，不能被副接收端借用。
fn other_pc_wlan_profile() -> WlanChannelProfile {
    WlanChannelProfile {
        allowed_wire_services: vec![
            MOBILE_TRANSFER.into(),
            PCMANAGER_TRANSFER.into(),
        ],
        ..same_account_wlan_profile()
    }
}

/// 只共享同账号 WLAN 传输参数。各入口分别声明服务名，副身份不能继承主身份的直连要求。
fn same_account_wlan_profile() -> WlanChannelProfile {
    WlanChannelProfile {
        platform_type: 2,
        allowed_wire_trust_levels: vec![0x30],
        default_wire_trust: 0x30,
        wire_timeout_ms: 15_000,
        compatible_socket_response: true,
        further_confirm: false,
        ..Default::default()
    }
}

impl InlineBusinessHandler for MiShareStreamHandler {
    fn on_payload(
        &self,
        ctx: &InlineRouteContext<'_>,
        payload: &[u8],
        alive: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<u8>> {
        if !self.0.primary_receive_enabled() || self.0.same_account_wlan_only() {
            return None;
        }
        super::channel_inbound::handle_mishare_business_payload(
            &self.0,
            payload,
            ctx.authenticated_account,
            alive,
        )
    }
}

/// 已协商的旧逻辑代理在没有独立 Socket 时承载控制帧；业务解析与人工确认仍属同一互传引擎。
pub(crate) fn register_inline(
    registry: &mut InlineBusinessRegistry,
    transfer: Arc<FileTransferEngine>,
) -> anyhow::Result<()> {
    let handler = Arc::new(MiShareStreamHandler(transfer));
    registry.register(
        MISHARE_SERVICE_NAME,
        MISHARE_ALIASES,
        &["Transfer", "Share"],
        InlineTrustPolicy::LegacyInteractive,
        MediumPolicy::Any,
        handler.clone(),
    )?;
    registry.register(
        CROSS_FILE_SERVICE_NAME,
        &["CrossFileShare"],
        &[],
        InlineTrustPolicy::LegacyInteractive,
        MediumPolicy::Any,
        handler,
    )
}

impl StreamChannelHandler for MiShareStreamHandler {
    fn on_stream(
        &self,
        ctx: StreamContext,
        stream: EncryptedChannelStream<'_>,
    ) -> anyhow::Result<()> {
        let _heavy = crate::host::memory::begin_heavy_work("mishare_file_stream");
        if self.0.same_account_wlan_only() {
            anyhow::ensure!(
                ctx.service_name == MISHARE_SERVICE_NAME
                    && ctx.medium == interconnect_core::sdk::MediumKind::Wlan
                    && ctx.trust == interconnect_core::sdk::AuthenticatedTrust::SameAccount
                    && ctx.authenticated_account.as_deref().is_some_and(|uid| !uid.is_empty()),
                "其他电脑互传只允许同账号 WLAN 通道"
            );
        }
        let stream = if stream.rate_coordinator().is_none() {
            stream.with_rate_coordinator(self.0.rate_coordinator())
        } else {
            stream
        };
        if ctx.direction == interconnect_core::sdk::ChannelDirection::Outbound {
            anyhow::ensure!(self.0.primary_send_enabled(), "主身份未分配互传发送权限");
            // 所有主身份都先等待手机在控制通道给出的 MiExpress TCP 数据连接邀请（含多通道并行），
            // 超时未提供时才回退原生 KCP 单流。此前以 `!express_enabled()` 限定只对 MacBook/OtherPc
            // 开放协商，导致 XiaomiPc 身份固定走 KCP 单流，实测只有约 13 MB/s。
            return self.0.serve_native_mishare(ctx, stream, true);
        }
        anyhow::ensure!(self.0.primary_receive_enabled(), "主身份未分配互传接收权限");
        // 自动接收只使用上游已验证证书提供的账号主体；D2D/旧通道不足以推断同账号。
        let account = if ctx.trust == interconnect_core::sdk::AuthenticatedTrust::SameAccount {
            ctx.authenticated_account.as_deref()
        } else {
            None
        };
        let negotiated = ctx.medium == interconnect_core::sdk::MediumKind::Wlan
            && ctx.service_name == MISHARE_SERVICE_NAME && account.is_some()
            && !self.0.express_enabled();
        super::channel_socket::serve_mishare_stream(stream, ctx.channel_id, self.0.clone(), account, negotiated)
    }
}

/// 互传与跨端文件分享共用同一套 WLAN 线路兼容配置：
/// - 允许原生互传服务在同网回复 `52020` 快速回退 WLAN；
/// - 电脑模式默认按平台能力升级 P2P，只有互传注册项可显式开启同网回退试探。
fn mishare_wlan_profile() -> WlanChannelProfile {
    WlanChannelProfile {
        platform_type: 2,
        allowed_wire_trust_levels: vec![0x10, 0x28, 0x30],
        default_wire_trust: 0x30,
        wire_timeout_ms: 15_000,
        further_confirm: false,
        compatible_socket_response: true,
        accept_p2p_upgrade_fallback: true,
        allow_p2p_upgrade: true,
        lan_fallback_wire_service: Some(
            "com.miui.mishare.connectivity:miLyraShareTransfer".into(),
        ),
        ..Default::default()
    }
}

/// 小米电脑同网试探的默认失败状态。手机互传 5.5.1 会用该状态进入 WLAN 重试分支。
pub(crate) const DEFAULT_PCMANAGER_PROBE_STATUS: LanFallbackProbeStatus =
    LanFallbackProbeStatus::P2pInUse;

/// 兼容原有的 1 开关。仅接受已核对的试探状态，避免把任意值写入建连应答。
pub(crate) fn pcmanager_probe_status(value: &str) -> Option<LanFallbackProbeStatus> {
    match value {
        "1" | "52020" => Some(LanFallbackProbeStatus::ChannelNotSupported),
        "26009" => Some(LanFallbackProbeStatus::P2pInUse),
        "15035" => Some(LanFallbackProbeStatus::P2pCreatedByOther),
        "26013" => Some(LanFallbackProbeStatus::LocalApInUse),
        _ => None,
    }
}

/// 解析电脑模式回退开关。未设置时启用默认的 `26009`，显式填写未知值可关闭试探。
pub(crate) fn pcmanager_probe_from_env(value: Option<&str>) -> Option<LanFallbackProbeStatus> {
    value.map_or(Some(DEFAULT_PCMANAGER_PROBE_STATUS), pcmanager_probe_status)
}

/// 注册表按裸服务名归并别名，处理器和租约一直归属 miShareBasic。线路目标由当前身份独立选择。
///
/// `WlanChannelProfile.allow_p2p_upgrade` 仅表达业务协议契约能力，
/// 运行时是否准许并发或切网由 `P2pPolicy` 与 `HostAdapter` 单源动态裁决。
pub(crate) fn configure(
    registry: &ServiceRegistry,
    mode: DeviceMode,
    pcmanager_lan_probe: Option<LanFallbackProbeStatus>,
) -> anyhow::Result<()> {
    configure_primary(registry, mode, pcmanager_lan_probe, true)
}

/// 主身份仅负责发送时仍需保持服务可用，但手机的入站请求不得在交付流之前触发建组。
pub(crate) fn configure_primary(
    registry: &ServiceRegistry,
    mode: DeviceMode,
    pcmanager_lan_probe: Option<LanFallbackProbeStatus>,
    receive: bool,
) -> anyhow::Result<()> {
    let mut share = mishare_wlan_profile();
    let cross_file = mishare_wlan_profile();
    share.allowed_wire_services = vec![
        MISHARE_SERVICE_NAME.into(),
        MOBILE_TRANSFER.into(),
        MAC_TRANSFER.into(),
        PCMANAGER_TRANSFER.into(),
        PCMANAGER_NFC_SHARE.into(),
    ];
    // 电脑端互传和 NFC 线路都没有可靠 WLAN 回退，只对互传注册项启用同网必需 P2P。
    share.p2p_required_wire_services.extend([
        PCMANAGER_TRANSFER.into(),
        PCMANAGER_NFC_SHARE.into(),
    ]);
    if mode == DeviceMode::OtherPc {
        share = other_pc_wlan_profile();
        share.outbound_open_timeout = std::time::Duration::from_millis(share.wire_timeout_ms.into());
    } else if mode == DeviceMode::MacBook {
        let wire = mode.mishare();
        share.app_id = Some(wire.app_id.into());
        share.platform_type = wire.platform_type;
        // MacBook 普通互传仍严格走局域网；仅对手机侧无 52020 回退的 NFC 线路放行同网 P2P 升级。
        share.allowed_wire_services = vec![
            MISHARE_SERVICE_NAME.into(),
            MOBILE_TRANSFER.into(),
            MAC_TRANSFER.into(),
            PCMANAGER_NFC_SHARE.into(),
        ];
        share.p2p_required_wire_services = vec![PCMANAGER_NFC_SHARE.into()];
        share.outbound_open_timeout = std::time::Duration::from_millis(share.wire_timeout_ms.into());
        share.accept_p2p_upgrade_fallback = false;
        share.lan_fallback_wire_service = None;
    } else if mode == DeviceMode::XiaomiPc && receive {
        // 电脑模式默认试探 26009；环境变量可切换到其他已核对状态。
        if let Some(status) = pcmanager_lan_probe {
            share.lan_fallback_probe_wire_service = Some(PCMANAGER_TRANSFER.into());
            share.lan_fallback_probe_status = status;
            tracing::info!(status = status as u32, "已开启小米电脑互传同网回退试探");
        }
    }
    if !receive {
        share.allow_p2p_upgrade = false;
        share.accept_p2p_upgrade_fallback = false;
        share.lan_fallback_wire_service = None;
        share.p2p_required_wire_services.clear();
    }
    registry.set_wlan_profile(MISHARE_SERVICE_NAME, share)?;
    registry.set_wlan_profile(CROSS_FILE_SERVICE_NAME, cross_file)
}

pub(crate) fn register(
    registry: &ServiceRegistry,
    transfer: Arc<FileTransferEngine>,
) -> anyhow::Result<()> {
    let handler = Arc::new(MiShareStreamHandler(transfer));
    let profile = ChannelProfile {
        trust_policy: TrustPolicy::Authenticated,
        medium_policy: MediumPolicy::Any,
        idle_timeout: crate::continuity::channel_rpc::BUSINESS_PACKET_TIMEOUT,
    };
    registry.register_stream(
        ServiceSpec {
            canonical_name: MISHARE_SERVICE_NAME.into(),
            aliases: MISHARE_ALIASES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            capability_mask: 0,
            profile: profile.clone(),
            mdns_extensions: Vec::new(),
        },
        handler.clone(),
    )?;
    registry.register_stream(
        ServiceSpec {
            canonical_name: CROSS_FILE_SERVICE_NAME.into(),
            aliases: vec!["CrossFileShare".into()],
            capability_mask: 0,
            profile,
            mdns_extensions: Vec::new(),
        },
        handler,
    )?;
    configure(registry, DeviceMode::XiaomiPc, None)
}

#[cfg(test)]
mod inline_tests {
    use super::super::{confirmation::SameAccountReceivePolicy, protocol::*};
    use super::*;
    use crate::continuity::netbus::peer::PeerIdentity;
    use prost::Message;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn fixture_request() -> Vec<u8> {
        MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST,
            version: 1,
            body: MiShareFileSendRequest {
                request_id: 1,
                job_id: "fixture-job".into(),
                file_info: vec![MiShareFileInfo {
                    name: "fixture.bin".into(),
                    size: 1,
                    id: "fixture-item".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .encode_to_vec(),
        }
        .encode_to_vec()
    }

    #[test]
    fn inline_mishare_legacy_alias_is_manual_and_known_service_revocation_rejects_late_yes() {
        let services = Arc::new(ServiceRegistry::default());
        let root =
            std::env::temp_dir().join(format!("inline-mishare-fixture-{}", uuid::Uuid::new_v4()));
        let transfer = Arc::new(FileTransferEngine::new(&root, &root));
        register(&services, transfer.clone()).unwrap();
        let mut inline = InlineBusinessRegistry::new(services.clone());
        register_inline(&mut inline, transfer.clone()).unwrap();
        let manual = Arc::new(AtomicUsize::new(0));
        let automatic = Arc::new(AtomicUsize::new(0));
        let m = manual.clone();
        let a = automatic.clone();
        transfer
            .install_same_account_receive_policy(Arc::new(|_| SameAccountReceivePolicy::Accept));
        transfer.install_confirmation_handler(Arc::new(move |request| {
            if let Some(reply) = request.reply {
                m.fetch_add(1, Ordering::Relaxed);
                reply.decide(false);
            } else {
                a.fetch_add(1, Ordering::Relaxed);
            }
        }));
        let payload = fixture_request();
        assert!(!inline.contains("fixture.pkg:Transfer"));
        let response = inline
            .dispatch(
                InlineRouteContext {
                    service_name: "Transfer",
                    peer: None,
                    authenticated_account: Some("fixture-account"),
                    channel_id: 7,
                    medium: interconnect_core::sdk::MediumKind::WifiP2p,
                },
                &payload,
                || true,
            )
            .unwrap();
        let proto = MiShareFileSendProtocol::decode(response.as_slice()).unwrap();
        let reply = MiShareFileSendRequestResponse::decode(proto.body.as_slice()).unwrap();
        assert_eq!(reply.reject_reason, 1);
        assert_eq!(manual.load(Ordering::Relaxed), 1);
        assert_eq!(automatic.load(Ordering::Relaxed), 0);
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-certificate", None)
            .unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let signal = alive.clone();
        transfer
            .install_same_account_receive_policy(Arc::new(|_| SameAccountReceivePolicy::Prompt));
        transfer.install_confirmation_handler(Arc::new(move |request| {
            request.reply.unwrap().decide(true);
            signal.store(false, Ordering::Release);
        }));
        assert!(inline
            .dispatch(
                InlineRouteContext {
                    service_name: "pcmanager:miLyraShareTransfer",
                    peer: Some(&peer),
                    authenticated_account: Some("fixture-account"),
                    channel_id: 8,
                    medium: interconnect_core::sdk::MediumKind::Wlan,
                },
                &payload,
                || alive.load(Ordering::Acquire)
            )
            .is_none());
        assert!(transfer.get_progress("inbound-fixture-job").is_none());
        services.set_enabled("miShareBasic", false).unwrap();
        assert!(inline.contains("pcmanager:miLyraShareTransfer"));
        assert!(inline
            .dispatch(
                InlineRouteContext {
                    service_name: "pcmanager:miLyraShareTransfer",
                    peer: Some(&peer),
                    authenticated_account: Some("fixture-account"),
                    channel_id: 9,
                    medium: interconnect_core::sdk::MediumKind::Wlan,
                },
                &payload,
                || true
            )
            .is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn other_pc_disables_legacy_inline_admission_until_switching_back() {
        let services = Arc::new(ServiceRegistry::default());
        let root = std::env::temp_dir().join(format!("other-pc-inline-{}", uuid::Uuid::new_v4()));
        let transfer = Arc::new(FileTransferEngine::new(&root, &root));
        register(&services, transfer.clone()).unwrap();
        let mut inline = InlineBusinessRegistry::new(services);
        register_inline(&mut inline, transfer.clone()).unwrap();
        let manual = Arc::new(AtomicUsize::new(0));
        let seen = manual.clone();
        transfer.install_confirmation_handler(Arc::new(move |request| {
            seen.fetch_add(1, Ordering::Relaxed);
            request.reply.unwrap().decide(false);
        }));
        let payload = fixture_request();
        let legacy = || inline.dispatch(
            InlineRouteContext {
                service_name: PCMANAGER_TRANSFER,
                peer: None,
                authenticated_account: None,
                channel_id: 7,
                medium: interconnect_core::sdk::MediumKind::Wlan,
            },
            &payload,
            || true,
        );
        transfer.set_device_mode(DeviceMode::OtherPc);
        assert!(legacy().is_none());
        assert_eq!(manual.load(Ordering::Relaxed), 0);
        transfer.set_device_mode(DeviceMode::XiaomiPc);
        transfer.set_primary_routing(true, false);
        assert!(legacy().is_none());
        assert_eq!(manual.load(Ordering::Relaxed), 0);
        transfer.set_primary_routing(false, true);
        assert!(legacy().is_some());
        assert_eq!(manual.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn lan_receiver_requires_full_transfer_name_and_same_account_wlan_only() {
        let services = ServiceRegistry::default();
        let root = std::env::temp_dir().join(format!("mishare-lan-{}", uuid::Uuid::new_v4()));
        let transfer = Arc::new(FileTransferEngine::new(&root, &root));
        register_lan_receiver(&services, transfer).unwrap();
        for name in [PCMANAGER_TRANSFER, "com.miui.mishare.connectivity:miLyraShareTransfer"] {
            let profile = services.profile(name).unwrap();
            assert_eq!(profile.trust_policy, TrustPolicy::SameAccount);
            assert_eq!(profile.medium_policy, MediumPolicy::WlanOnly);
            let wlan = services.wlan_profile(name).unwrap();
            assert_eq!(wlan.allowed_wire_trust_levels, [0x30]);
            assert!(!wlan.accept_p2p_upgrade_fallback && !wlan.allow_p2p_upgrade);
        }
        for name in [
            "miLyraShareTransfer", "fixture:miLyraShareTransfer", "miLyraShare",
            MISHARE_SERVICE_NAME, CROSS_FILE_SERVICE_NAME, "com.milink.service:universalClipboard",
        ] {
            assert!(!services.contains(name), "接收端不应注册 {name}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mishare_and_cross_file_share_enable_wlan_p2p_upgrade_fallback() {
        let services = Arc::new(ServiceRegistry::default());
        let root = std::env::temp_dir().join(format!("mishare-profile-fixture-{}", uuid::Uuid::new_v4()));
        let transfer = Arc::new(FileTransferEngine::new(&root, &root));
        register(&services, transfer.clone()).unwrap();
        for name in [
            "com.miui.mishare.connectivity:miShareBasic",
            "com.miui.mishare.connectivity:miLyraShareTransfer",
            "com.xiaomi.mirror:CrossFileShare",
        ] {
            let profile = services.wlan_profile(name).expect("应已登记互传 WLAN 线路配置");
            assert!(profile.accept_p2p_upgrade_fallback, "{name} 应允许同网 P2P 试探回落 WLAN");
            assert!(profile.allow_p2p_upgrade, "{name} 应允许在支持 P2P 时应答 ServerQuery 并升级");
            assert!(profile.lan_fallback_probe_wire_service.is_none());
            assert_eq!(
                profile.lan_fallback_wire_service.as_deref(),
                Some("com.miui.mishare.connectivity:miLyraShareTransfer")
            );
            assert_eq!(profile.allowed_wire_trust_levels, vec![0x10, 0x28, 0x30]);
        }
        let nfc = services
            .wlan_profile(PCMANAGER_NFC_SHARE)
            .expect("NFC 完整线路必须登记 WLAN 配置");
        assert!(nfc
            .allowed_wire_services
            .iter()
            .any(|wire| wire == PCMANAGER_NFC_SHARE));
        assert!(nfc
            .p2p_required_wire_services
            .iter()
            .any(|wire| wire == PCMANAGER_NFC_SHARE));
        let experimental = ServiceRegistry::default();
        register(&experimental, transfer).unwrap();
        let mut expected = services.wlan_profile(PCMANAGER_TRANSFER).unwrap();
        expected.lan_fallback_probe_wire_service = Some(PCMANAGER_TRANSFER.into());
        for (value, code) in [
            ("1", 52020),
            ("52020", 52020),
            ("26009", 26009),
            ("15035", 15035),
            ("26013", 26013),
        ] {
            let status = pcmanager_probe_status(value).unwrap();
            assert_eq!(status as u32, code);
            configure(&experimental, DeviceMode::XiaomiPc, Some(status)).unwrap();
            expected.lan_fallback_probe_status = status;
            assert_eq!(
                experimental.wlan_profile(PCMANAGER_TRANSFER),
                Some(expected.clone())
            );
        }
        for value in ["", "0", "2", "26015", "36018", "invalid"] {
            assert!(pcmanager_probe_status(value).is_none());
        }
        assert_eq!(
            pcmanager_probe_from_env(None),
            Some(DEFAULT_PCMANAGER_PROBE_STATUS)
        );
        assert_eq!(
            pcmanager_probe_from_env(Some("15035")),
            Some(LanFallbackProbeStatus::P2pCreatedByOther)
        );
        assert_eq!(
            pcmanager_probe_from_env(Some("26013")),
            Some(LanFallbackProbeStatus::LocalApInUse)
        );
        assert_eq!(pcmanager_probe_from_env(Some("0")), None);
        assert_eq!(
            experimental.wlan_profile(CROSS_FILE_SERVICE_NAME),
            services.wlan_profile(CROSS_FILE_SERVICE_NAME)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn configure_preserves_protocol_p2p_contract_and_identity_profile_separation() {
        let services = Arc::new(ServiceRegistry::default());
        let root = std::env::temp_dir().join(format!(
            "mishare-protocol-contract-{}",
            uuid::Uuid::new_v4()
        ));
        let transfer = Arc::new(FileTransferEngine::new(&root, &root));
        register(&services, transfer).unwrap();

        configure(&services, DeviceMode::XiaomiPc, None).unwrap();
        let pc_profile = services
            .wlan_profile(MISHARE_SERVICE_NAME)
            .expect("应登记电脑互传 WLAN 线路");
        assert!(pc_profile.allow_p2p_upgrade);
        assert!(pc_profile.accept_p2p_upgrade_fallback);
        assert_eq!(
            pc_profile.lan_fallback_wire_service.as_deref(),
            Some("com.miui.mishare.connectivity:miLyraShareTransfer")
        );
        assert!(pc_profile.lan_fallback_probe_wire_service.is_none());

        let probe = pcmanager_probe_status("26009");
        configure(&services, DeviceMode::XiaomiPc, probe).unwrap();
        configure(&services, DeviceMode::XiaomiPad, probe).unwrap();
        assert_eq!(services.wlan_profile(PCMANAGER_TRANSFER), Some(pc_profile));

        configure(&services, DeviceMode::XiaomiPc, probe).unwrap();
        configure(&services, DeviceMode::MacBook, probe).unwrap();
        let mac_profile = services
            .wlan_profile(MISHARE_SERVICE_NAME)
            .expect("应登记 MacBook 互传 WLAN 线路");
        assert!(mac_profile.allow_p2p_upgrade);
        assert!(!mac_profile.accept_p2p_upgrade_fallback);
        assert!(mac_profile.lan_fallback_wire_service.is_none());
        assert!(mac_profile.lan_fallback_probe_wire_service.is_none());
        assert!(mac_profile
            .allowed_wire_services
            .iter()
            .any(|wire| wire == PCMANAGER_NFC_SHARE));
        assert_eq!(
            mac_profile.p2p_required_wire_services,
            vec![PCMANAGER_NFC_SHARE.to_owned()]
        );

        configure_primary(&services, DeviceMode::MacBook, probe, false).unwrap();
        let mac_send_only = services
            .wlan_profile(MISHARE_SERVICE_NAME)
            .expect("应登记 MacBook 仅发件 WLAN 线路");
        assert!(!mac_send_only.allow_p2p_upgrade);
        assert!(mac_send_only.p2p_required_wire_services.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
