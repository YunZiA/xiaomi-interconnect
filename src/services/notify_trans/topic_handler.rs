//! 通知业务的动态 Topic 处理器；只解释已认证路由交付的业务载荷。

use super::{NotifyTransService, TOPIC};
use interconnect_core::sdk::{InterconnectEngine, TopicContext, TopicEnvelope, TopicHandler, TopicKey};
use std::sync::Arc;

struct NotificationTopicHandler(Arc<NotifyTransService>);

impl TopicHandler for NotificationTopicHandler {
    fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> anyhow::Result<()> {
        if !self.0.is_relay_enabled() {
            return Ok(());
        }
        let peer = ctx.route.peer.short_id.to_string();
        for reply in self.0.handle_named_topic_packets(&peer, &payload.extend_data) {
            let subscription = super::MessageEntity::decode(&reply).is_ok_and(|entity| entity.method_name == super::constants::METHOD_SUB);
            let receipt = ctx.reply_tracked(Vec::new(), reply)?;
            if subscription { self.0.track_subscription(&peer, receipt); }
        }
        Ok(())
    }
}

/// 两个已知线路名称明确注册，不能由包名前缀或其他业务服务名推断 Topic 支持。
pub(crate) fn register(engine: &InterconnectEngine, service: Arc<NotifyTransService>) -> anyhow::Result<()> {
    let handler: Arc<dyn TopicHandler> = Arc::new(NotificationTopicHandler(service));
    for name in [TOPIC, "NotificationTrans"] {
        engine.register_topic(TopicKey::Dynamic(name.into()), handler.clone())?;
    }
    // 保留注销主题的出站能力；禁用业务时由 Handler 拒绝所有入站通知。
    Ok(())
}

