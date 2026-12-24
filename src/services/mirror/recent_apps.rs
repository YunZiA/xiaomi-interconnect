//! 手机最近任务应用（`com.xiaomi.mirror:RecentApps`）独立 RPC 逻辑通道处理器。
//!
//! 对照官方 `HyperConnectSDK` `HCRecentApps`：
//! - 逻辑服务名为 `com.xiaomi.mirror:RecentApps`（非 `com.xiaomi.mirror:cast`）；
//! - 请求发送 5 字节帧头 `[0x48, len_le32]` + `ProtoRecentApps { action: 1 }`；
//! - 收到手机返回的 `ProtoRecentApps { action: 2 }` 后解析包名、应用名与图标字节并优雅关闭该短生命周期通道。

use super::protocol::{
    MirrorCastChannelService, MirrorCastMessage, MIRROR_RECENT_APPS_FULL_SERVICE_NAME,
    MIRROR_RECENT_APPS_SERVICE_ID,
};
use interconnect_core::sdk::{
    ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceRegistry, ServiceSpec,
    TrustPolicy,
};
use std::{sync::Arc, time::Duration};
use tracing::debug;

struct RecentAppsChannelHandler(Arc<MirrorCastChannelService>);

impl RpcChannelHandler for RecentAppsChannelHandler {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        if !ctx.sender.is_open() {
            return Ok(Vec::new());
        }
        let peer = ctx.peer.short_id.to_string();
        let messages = MirrorCastMessage::decode_all(payload)?;
        let mut received_response = false;
        for msg in messages {
            match msg {
                MirrorCastMessage::RecentApps(recent) => {
                    if self.0.apply_recent_apps_response(&peer, &recent).is_some() {
                        received_response = true;
                    }
                }
                other => {
                    debug!(
                        msg_type = other.msg_type(),
                        "RecentApps 通道收到非 ProtoRecentApps 帧，已忽略"
                    );
                }
            }
        }
        if received_response {
            // 与官方 HCRecentApps 一致，收到最近应用响应后主动关闭短生命周期通道。
            ctx.sender.close();
        }
        Ok(Vec::new())
    }
}

/// 在 SDK 服务注册表中注册 `com.xiaomi.mirror:RecentApps` RPC 逻辑服务。
pub(crate) fn register_native(
    registry: &ServiceRegistry,
    service: Arc<MirrorCastChannelService>,
) -> anyhow::Result<()> {
    registry.register_rpc(
        ServiceSpec {
            canonical_name: MIRROR_RECENT_APPS_FULL_SERVICE_NAME.into(),
            aliases: vec![MIRROR_RECENT_APPS_SERVICE_ID.into()],
            capability_mask: 0,
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(60),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(RecentAppsChannelHandler(service)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::mirror::protocol::{
        ProtoAppInfo, ProtoClipData, ProtoClipDataFile, ProtoClipDataItem, ProtoRecentApps,
        RECENT_APPS_ACTION_RESPONSE,
    };
    use interconnect_core::sdk::{
        protocol::session_registry::PluginRoutes, AuthenticatedTrust, ChannelDirection, MediumKind,
        PeerIdentity,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn recent_apps_handler_applies_action2_response_notifies_observer_and_closes_channel() {
        let svc = Arc::new(MirrorCastChannelService::new("AABBCCDD", "Example-PC"));
        let observed = Arc::new(AtomicUsize::new(0));
        let observed_cb = observed.clone();
        svc.observe_recent_apps(move |_peer, entries| {
            observed_cb.fetch_add(entries.len(), Ordering::AcqRel);
        });
        svc.bind_recent_apps_alias("F1F2F3F4", "UI_ALIAS_1");

        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-phone", None).unwrap();
        let route = routes.register(&peer.short_id.to_string(), MIRROR_RECENT_APPS_FULL_SERVICE_NAME);
        let ctx = ChannelContext {
            peer,
            service_name: MIRROR_RECENT_APPS_FULL_SERVICE_NAME.into(),
            channel_id: 1,
            direction: ChannelDirection::Outbound,
            medium: MediumKind::Wlan,
            trust: AuthenticatedTrust::SameAccount,
            sender: route.sender(),
        };
        let handler = RecentAppsChannelHandler(svc.clone());

        // 入站 action=1 请求不应更新缓存也不应关闭通道。
        let req_bytes = MirrorCastMessage::RecentApps(ProtoRecentApps::request()).encode();
        handler.on_message(&ctx, &req_bytes).unwrap();
        assert!(ctx.sender.is_open());
        assert_eq!(observed.load(Ordering::Acquire), 0);

        // 入站 action=2 响应应更新缓存、按 UI 别名可查、触发回调并关闭通道。
        let resp = MirrorCastMessage::RecentApps(ProtoRecentApps {
            data: Some(ProtoClipData {
                files: vec![ProtoClipDataFile {
                    url: String::new(),
                    name: "com.example.notes".into(),
                    size: 4,
                    icon_bytes: vec![0x89, b'P', b'N', b'G'],
                }],
                datas: vec![ProtoClipDataItem {
                    format: 0,
                    content: "示例笔记".into(),
                    text_type: String::new(),
                    flags: 0,
                    url: String::new(),
                }],
            }),
            action: RECENT_APPS_ACTION_RESPONSE,
            app_info: vec![ProtoAppInfo {
                package_name: "com.example.notes".into(),
                sub_screen_enabled: true,
                phone_type: 1,
                fold_screen_state: 0,
                support_out_screen: true,
            }],
        })
        .encode();
        handler.on_message(&ctx, &resp).unwrap();
        assert!(!ctx.sender.is_open());
        assert_eq!(observed.load(Ordering::Acquire), 1);

        let apps = svc.recent_apps("UI_ALIAS_1");
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].package_name, "com.example.notes");
        assert_eq!(apps[0].app_name, "示例笔记");
        assert!(apps[0].support_out_screen);
    }
}
