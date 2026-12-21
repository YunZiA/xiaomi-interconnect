//! 已认证互传数据通道登记。控制、ExpressDataSocket 和落盘仍由文件传输业务处理。

use super::FileTransferEngine;
use crate::continuity::session::inline_business::{
    InlineBusinessHandler, InlineBusinessRegistry, InlineRouteContext, InlineTrustPolicy,
};
use interconnect_core::sdk::{
    ChannelProfile, EncryptedChannelStream, MediumPolicy, ServiceRegistry, ServiceSpec,
    StreamChannelHandler, StreamContext, TrustPolicy, WlanChannelProfile,
};
use std::sync::Arc;

struct MiShareStreamHandler(Arc<FileTransferEngine>);

const MISHARE_SERVICE_NAME: &str = "com.miui.mishare.connectivity:miShareBasic";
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
    "00270525",
    "00370E2E",
];
const CROSS_FILE_SERVICE_NAME: &str = "com.xiaomi.mirror:CrossFileShare";

impl InlineBusinessHandler for MiShareStreamHandler {
    fn on_payload(
        &self,
        ctx: &InlineRouteContext<'_>,
        payload: &[u8],
        alive: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<u8>> {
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
        if ctx.direction == interconnect_core::sdk::ChannelDirection::Outbound {
            return self.0.serve_native_mishare(ctx, stream);
        }
        // 自动接收只使用上游已验证证书提供的账号主体；D2D/旧通道不足以推断同账号。
        let account = if ctx.trust == interconnect_core::sdk::AuthenticatedTrust::SameAccount {
            ctx.authenticated_account.as_deref()
        } else {
            None
        };
        super::channel_socket::serve_mishare_stream(stream, ctx.channel_id, self.0.clone(), account)
    }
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
    registry.set_wlan_profile(MISHARE_SERVICE_NAME, WlanChannelProfile {
        platform_type: 2,
        allowed_wire_trust_levels: vec![0x10, 0x30],
        default_wire_trust: 0x30,
        wire_timeout_ms: 15_000,
        further_confirm: false,
        compatible_socket_response: true,
        ..Default::default()
    })?;
    registry.register_stream(
        ServiceSpec {
            canonical_name: CROSS_FILE_SERVICE_NAME.into(),
            aliases: vec!["CrossFileShare".into()],
            capability_mask: 0,
            profile,
            mdns_extensions: Vec::new(),
        },
        handler,
    )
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
}
