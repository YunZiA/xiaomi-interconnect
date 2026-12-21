//! 剪贴板静态主题的真实业务 Handler。
//!
//! Handler 解释业务正文并将动作交给当前应用代次。SDK 不持有 MIME 表、剪贴板状态或反向拉取规则。

use super::{topic_payload::{MessageDataPayload, MimeCode, TopicMessage}, topic_wire::{universal_clipboard_record, UNIVERSAL_CLIPBOARD_TOPIC_ID}};
use crate::continuity::channel_rpc::{ClipboardFetchTarget, ClipboardFileOffer, ClipboardTopicAction};
use interconnect_core::sdk::{InterconnectEngine, TopicContext, TopicEnvelope, TopicHandler, TopicKey, TopicRegistry, TopicRouteContext};
use interconnect_core::sdk::topic::TopicRecord;
use anyhow::{ensure, Result};
use std::sync::Arc;

type NativeConsumer = dyn Fn(&TopicRouteContext, ClipboardTopicAction) -> Result<()> + Send + Sync;
struct ClipboardTopicHandler(Option<Arc<NativeConsumer>>);

fn key() -> TopicKey { TopicKey::Static(u32::from(UNIVERSAL_CLIPBOARD_TOPIC_ID)) }

fn classify(payload: TopicEnvelope) -> Result<ClipboardTopicAction> {
    ensure!(payload.key == key(), "不是 universalClipboard 静态主题");
    let message = TopicMessage::from_message_data(&MessageDataPayload {
        base_data: payload.base_data,
        extend_data: payload.extend_data,
    })?;
    if let Some(text) = message.get_text() {
        return Ok(ClipboardTopicAction::InlineText { sequence_id: message.base.sequence_id, text: text.into() });
    }
    if let Some((item_id, mime_code)) = message.needs_remote_text_fetch_item() {
        return Ok(ClipboardTopicAction::Fetch(ClipboardFetchTarget::Text {
            sequence_id: message.base.sequence_id, item_id: item_id as i32, mime_code: mime_code as u8,
        }));
    }
    if let Some(file) = message.get_file() {
        return Ok(ClipboardTopicAction::Fetch(ClipboardFetchTarget::File(ClipboardFileOffer {
            sequence_id: file.sequence_id, mime_type: file.mime_code.to_mime_str().into(), file_name: file.file_name,
        })));
    }
    Ok(ClipboardTopicAction::Unsupported {
        diagnostic: if message.base.mime_codes.contains(&MimeCode::Bitmap) { "clipboard_bitmap_unsupported" } else { "clipboard_mime_unsupported" },
    })
}

impl TopicHandler for ClipboardTopicHandler {
    fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()> {
        let action = classify(payload)?;
        if ctx.has_local_result() {
            ctx.complete(action)
        } else if let Some(consumer) = &self.0 {
            consumer(&ctx.route, action)
        } else {
            anyhow::bail!("剪贴板业务接收端尚未绑定")
        }
    }
}

/// 与旧物理会话的本地结果槽配合；注册时没有绑定具体设备、账号或进程级状态。
pub(crate) fn register_native(engine: &InterconnectEngine, enabled: bool, consumer: Arc<NativeConsumer>) -> Result<()> {
    engine.register_topic(key(), Arc::new(ClipboardTopicHandler(Some(consumer))))?;
    set_enabled(engine, enabled)
}

pub(crate) fn set_enabled(engine: &InterconnectEngine, enabled: bool) -> Result<()> {
    engine.set_topic_enabled(&key(), enabled)
}

/// WLAN 兼容入口仍只消费一个同步帧中的首个剪贴板公告，命名主题由独立线路分发。
pub(super) fn dispatch_sync(topics: &TopicRegistry, route: &TopicRouteContext, sync_frame: &[u8],
    active: &dyn Fn() -> bool) -> Result<Option<ClipboardTopicAction>> {
    let record = universal_clipboard_record(sync_frame)?.map(|record| TopicEnvelope::from(TopicRecord::Static(record)));
    let Some(record) = record else { return Ok(None); };
    dispatch_record(topics, route, record, active)
}

/// BLE 解包后可直接传入单条记录；未知静态主题不进入剪贴板业务。
pub(super) fn dispatch_record(topics: &TopicRegistry, route: &TopicRouteContext, record: TopicEnvelope,
    active: &dyn Fn() -> bool) -> Result<Option<ClipboardTopicAction>> {
    if record.key != key() { return Ok(None); }
    let (replies, result) = topics.dispatch_authenticated_with_result::<ClipboardTopicAction>(route, record, active)?;
    ensure!(replies.is_empty(), "剪贴板分类动作不得作为 MessageCenter 线路应答");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{continuity::channel_rpc::ClipboardSessionSink, services::clipboard::{history::OutboundClipboardHistory, topic_payload::INLINE_TEXT_LIMIT_BYTES, topic_wire::build_universal_clipboard_sync_frame}};
    use interconnect_core::sdk::{AuthenticatedTrust, ChannelDirection, MediumKind};
    use crate::continuity::netbus::peer::{PeerIdentity, ShortDeviceId};

    fn route(medium: MediumKind, direction: ChannelDirection) -> TopicRouteContext {
        TopicRouteContext { peer: PeerIdentity { short_id: ShortDeviceId::from_bytes([1, 2, 3, 4]), cert_did: "fixture-cert".into(), endpoint: None },
            medium, direction, trust: AuthenticatedTrust::SameAccount, channel_id: 1 }
    }

    #[test]
    fn native_dispatch_delivers_business_action_without_local_result_slot() {
        use std::sync::Mutex;
        let topics = TopicRegistry::default();
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = received.clone();
        topics.register(key(), Arc::new(ClipboardTopicHandler(Some(Arc::new(move |route, action| {
            if let ClipboardTopicAction::InlineText { text, .. } = action {
                sink.lock().unwrap().push((route.peer.short_id, text));
            }
            Ok(())
        }))))).unwrap();
        let route = route(MediumKind::Wlan, ChannelDirection::Inbound);
        let payload = TopicMessage::new_text(7, "原生主题测试").to_message_data().unwrap();
        let envelope = TopicEnvelope { key: key(), sequence: 1, base_data: payload.base_data, extend_data: payload.extend_data };
        assert!(topics.dispatch_authenticated(&route, envelope.clone(), &|| true).unwrap().is_empty());
        assert_eq!(received.lock().unwrap().as_slice(), &[(route.peer.short_id, "原生主题测试".to_string())]);
        assert!(topics.dispatch_authenticated(&route, envelope, &|| false).is_err());
        assert_eq!(received.lock().unwrap().len(), 1);
    }

    #[test]
    fn registered_handler_preserves_wlan_inline_fetch_and_ble_record_delivery() {
        let topics = TopicRegistry::default();
        topics.register(key(), Arc::new(ClipboardTopicHandler(None))).unwrap();
        let history = OutboundClipboardHistory::default();
        let wlan = route(MediumKind::Wlan, ChannelDirection::Inbound);
        let ble = route(MediumKind::Ble, ChannelDirection::Inbound);
        let text = TopicMessage::new_text(8, "测试文本");
        let payload = text.to_message_data().unwrap();
        let sync = build_universal_clipboard_sync_frame(1, &payload).unwrap();
        let record = TopicEnvelope { key: key(), sequence: 1, base_data: payload.base_data, extend_data: payload.extend_data };
        assert!(matches!(history.dispatch_topic(&topics, &wlan, &sync, &|| true).unwrap(), Some(ClipboardTopicAction::InlineText { sequence_id: 8, text }) if text == "测试文本"));
        assert!(matches!(history.dispatch_topic_record(&topics, &ble, record, &|| true).unwrap(), Some(ClipboardTopicAction::InlineText { sequence_id: 8, text }) if text == "测试文本"));

        let text = TopicMessage::new_text(9, &"a".repeat(INLINE_TEXT_LIMIT_BYTES + 1));
        let sync = build_universal_clipboard_sync_frame(2, &text.to_message_data().unwrap()).unwrap();
        assert!(matches!(history.dispatch_topic(&topics, &wlan, &sync, &|| true).unwrap(), Some(ClipboardTopicAction::Fetch(ClipboardFetchTarget::Text { sequence_id: 9, item_id: 0, mime_code })) if mime_code == MimeCode::Text as u8));

        let file = TopicMessage::new_file(10, "fixture.png", MimeCode::Png).unwrap();
        let sync = build_universal_clipboard_sync_frame(3, &file.to_message_data().unwrap()).unwrap();
        assert!(matches!(history.dispatch_topic(&topics, &wlan, &sync, &|| true).unwrap(), Some(ClipboardTopicAction::Fetch(ClipboardFetchTarget::File(file))) if file.sequence_id == 10 && file.file_name == "fixture.png" && file.mime_type == "image/png"));

        let mut untrusted = wlan.clone();
        untrusted.trust = AuthenticatedTrust::D2d;
        assert!(history.dispatch_topic(&topics, &untrusted, &sync, &|| true).is_err());
        assert!(history.dispatch_topic(&topics, &wlan, &sync, &|| false).is_err());
        topics.set_enabled(&key(), false).unwrap();
        assert!(history.dispatch_topic(&topics, &wlan, &sync, &|| true).unwrap().is_none());
    }
}
