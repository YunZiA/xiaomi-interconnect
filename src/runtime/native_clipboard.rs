//! 原生 Topic 到桌面剪贴板业务事件的代次绑定；反向拉取通过已认证 SDK Stream 开通。

use super::Runtime;
use crate::continuity::channel_rpc::{
    ClipboardFetchTarget, ClipboardTopicAction, persist_received_clipboard_file,
};
use crate::services::clipboard::channel_adapter::ClipboardFetchResult;
use interconnect_core::sdk::{MediumKind, TopicRouteContext};
use std::sync::Arc;

impl Runtime {
    pub(super) fn register_native_clipboard(self: &Arc<Self>) -> anyhow::Result<()> {
        let owner = Arc::downgrade(self);
        crate::services::clipboard::topic_handler::register_native(
            &self.engine,
            self.cross_device_flow_enabled() && self.clipboard_sync_enabled(),
            Arc::new(move |route, action| {
                let runtime = owner
                    .upgrade()
                    .ok_or_else(|| anyhow::anyhow!("剪贴板宿主已释放"))?;
                runtime.consume_native_clipboard(route, action)
            }),
        )
    }

    fn consume_native_clipboard(
        self: &Arc<Self>,
        route: &TopicRouteContext,
        action: ClipboardTopicAction,
    ) -> anyhow::Result<()> {
        if !self.cross_device_flow_enabled() || !self.clipboard_sync_enabled() {
            return Ok(());
        }
        let stop = self
            .engine
            .stop_token()
            .ok_or_else(|| anyhow::anyhow!("剪贴板代次已停止"))?;
        stop.check()?;
        let events = self
            .service_bus
            .active_events()
            .ok_or_else(|| anyhow::anyhow!("剪贴板业务代次未装配"))?;
        let id = route.peer.short_id.to_string();
        let snapshot = self.engine.snapshot();
        let (name, device_type) = snapshot
            .peer_metadata
            .iter()
            .find(|entry| {
                entry.medium == route.medium && entry.peer.cert_did == route.peer.cert_did
            })
            .map(|entry| {
                (
                    entry.metadata.device_name.clone(),
                    crate::continuity::device_type::source_label(entry.metadata.device_type)
                        .to_string(),
                )
            })
            .or_else(|| {
                snapshot
                    .peers
                    .iter()
                    .find(|peer| route.peer.matches(&peer.device_id))
                    .map(|peer| {
                        let kind = (0..=21)
                            .find(|kind| {
                                crate::continuity::device_type::discovery_label(*kind)
                                    == peer.device_type
                            })
                            .unwrap_or(0);
                        (
                            peer.device_name.clone(),
                            crate::continuity::device_type::source_label(kind).into(),
                        )
                    })
            })
            .unwrap_or_default();
        match action {
            ClipboardTopicAction::InlineText { text, sequence_id } => stop.with_running(|| {
                events.emit_sequenced_clipboard_event(&text, &id, &name, &device_type, Some(sequence_id))?;
                if route.medium == MediumKind::Wlan {
                    events.mark_wlan_clipboard_delivery();
                }
                Ok(())
            }),
            ClipboardTopicAction::Fetch(target) => {
                if route.medium == MediumKind::Ble
                    && !self
                        .engine
                        .snapshot()
                        .message_center_peers
                        .iter()
                        .any(|entry| {
                            entry.medium == MediumKind::Wlan
                                && entry.peer.short_id == route.peer.short_id
                        })
                {
                    return self.queue_native_ble_fetch(route, target);
                }
                let sequence = target.sequence_id();
                if !events.claim_remote_clipboard_fetch(&id, sequence) {
                    return Ok(());
                }
                if let ClipboardFetchTarget::File(file) = &target {
                    if let Err(error) = events.emit_xiaomi_clipboard_file_start_event(
                        file.sequence_id,
                        &file.file_name,
                        &file.mime_type,
                        &id,
                        &name,
                        &device_type,
                    ) {
                        events.release_remote_clipboard_fetch(&id, sequence);
                        return Err(error);
                    }
                }
                let routes = self
                    .engine
                    .routing_handle()
                    .ok_or_else(|| anyhow::anyhow!("剪贴板线路已停止"))?;
                let owner = Arc::downgrade(self);
                let failure_events = events.clone();
                let failure_id = id.clone();
                let opened = self.plugin_host.clipboard_stream.request_fetch(
                    &routes,
                    &route.peer,
                    target,
                    Box::new(move |result| {
                        let Some(runtime) = owner.upgrade() else {
                            return;
                        };
                        if !runtime.clipboard_sync_enabled() || !runtime.cross_device_flow_enabled()
                        {
                            return;
                        }
                        let committed = result.and_then(|result| {
                            stop.with_running(|| {
                                match result {
                                    ClipboardFetchResult::Text(text) => {
                                        events.emit_sequenced_clipboard_event(
                                            &text,
                                            &id,
                                            &name,
                                            &device_type,
                                            Some(sequence),
                                        )?;
                                        events.mark_wlan_clipboard_delivery();
                                    }
                                    ClipboardFetchResult::Files(files) => {
                                        for file in files {
                                            let (path, file_name, mime_type) =
                                                persist_received_clipboard_file(
                                                    &runtime.config.data_dir,
                                                    file,
                                                )?;
                                            if let Err(error) = events
                                                .emit_sequenced_clipboard_file_event(
                                                    &path,
                                                    &file_name,
                                                    &mime_type,
                                                    &id,
                                                    &name,
                                                    &device_type,
                                                    Some(sequence),
                                                )
                                            {
                                                let _ = std::fs::remove_file(&path);
                                                return Err(error);
                                            }
                                            events.mark_wlan_clipboard_delivery();
                                        }
                                    }
                                }
                                Ok(())
                            })
                        });
                        if committed.is_err() && !stop.is_stopped() {
                            events.release_remote_clipboard_fetch(&id, sequence);
                            events.emit_xiaomi_service_diagnostic("clipboard_file_receive_failed");
                        }
                    }),
                );
                if let Err(error) = opened {
                    failure_events.release_remote_clipboard_fetch(&failure_id, sequence);
                    return Err(error);
                }
                Ok(())
            }
            ClipboardTopicAction::Unsupported { diagnostic } => {
                events.emit_xiaomi_service_diagnostic(diagnostic);
                Ok(())
            }
        }
    }
}
