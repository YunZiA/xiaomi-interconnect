//! 解密后的通知统一在此过滤、去重和入库，之后才通知展示层。
//!
//! 指纹保留消息序号、通知标识、时间和正文，忽略通道带来的设备名称与路由参数差异。

use super::{client, NotificationHistoryItem, NotificationMessage, NotifyTransService};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const REPLAY_WINDOW: Duration = Duration::from_secs(60);
const MAX_RECENT: usize = 128;

#[derive(Default)]
pub(super) struct ReplayCache {
    entries: VecDeque<(Instant, String, NotificationMessage)>,
}

impl ReplayCache {
    fn remember(&mut self, peer_id: &str, message: &NotificationMessage, now: Instant) -> bool {
        self.entries
            .retain(|(at, _, _)| now.saturating_duration_since(*at) < REPLAY_WINDOW);
        let peer = client::peer_key(peer_id);
        let mut fingerprint = message.clone();
        fingerprint.device_name.clear();
        fingerprint.sender_device_id.clear();
        fingerprint.target_device_id.clear();
        fingerprint.focus_param.clear();
        if let Some(normalized) = super::normalize_wire_timestamp_ms(fingerprint.timestamp) {
            fingerprint.timestamp = normalized;
        }
        if self
            .entries
            .iter()
            .any(|(_, id, previous)| id == &peer && previous == &fingerprint)
        {
            return false;
        }
        self.entries.push_back((now, peer, fingerprint));
        while self.entries.len() > MAX_RECENT {
            self.entries.pop_front();
        }
        true
    }
}

impl NotifyTransService {
    /// 统一接收已解密的通知；通知流转关闭、媒体播放通知或窗口内重放返回 `None`。
    /// 此方法只负责一次历史写入，调用方根据返回值决定是否展示。
    pub(crate) fn accept_notification(
        &self,
        peer_id: &str,
        message: &NotificationMessage,
    ) -> Option<NotificationHistoryItem> {
        if !self.is_relay_enabled()
            || message.is_media_playback()
            || !self
                .recent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remember(peer_id, message, Instant::now())
        {
            return None;
        }
        Some(self.record_notification(peer_id, message))
    }

    /// 局域网与云端解密后的共同入口；重复通知不入库，也不触发展示回调。
    pub(super) fn publish_notification(&self, peer_id: &str, message: &NotificationMessage) {
        if self.accept_notification(peer_id, message).is_none() {
            return;
        }
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(sink) = sink {
            sink.on_notification(peer_id, message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::notify_trans::NotificationSink;
    #[cfg(target_os = "linux")]
    use crate::services::notify_trans::{constants, AesCrypto, MessageEntity};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    };

    #[derive(Default)]
    struct CountingSink(AtomicUsize);

    impl NotificationSink for CountingSink {
        fn on_notification(&self, _peer_id: &str, _message: &NotificationMessage) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn message() -> NotificationMessage {
        NotificationMessage {
            package_name: "org.example.chat".into(),
            title: "示例联系人".into(),
            content: "测试消息".into(),
            notification_key: "example-notification".into(),
            notification_id: 7,
            message_number: 42,
            timestamp: 1_700_000_000_123,
            sender_device_id: "AABBCCDD".into(),
            device_name: "示例手机".into(),
            focus_param: "example-action".into(),
            ..Default::default()
        }
    }

    fn service() -> (Arc<NotifyTransService>, Arc<CountingSink>) {
        let service = Arc::new(NotifyTransService::new());
        let sink = Arc::new(CountingSink::default());
        service.set_notification_sink(sink.clone());
        (service, sink)
    }

    #[test]
    fn lossy_callback_metadata_does_not_create_a_second_history_row() {
        let (service, sink) = service();
        let original = message();
        service.publish_notification("AABBCCDD", &original);
        let mut callback = original.clone();
        callback.sender_device_id.clear();
        callback.focus_param.clear();
        callback.device_name = "另一种设备名称".into();
        assert!(service.accept_notification("aabbccdd", &callback).is_none());
        assert_eq!(service.list_history().len(), 1);
        assert_eq!(sink.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn identical_text_with_new_sequence_or_timestamp_is_a_new_message() {
        let (service, sink) = service();
        let mut msg = message();
        service.publish_notification("AABBCCDD", &msg);
        msg.message_number += 1;
        service.publish_notification("AABBCCDD", &msg);
        msg.timestamp += 1;
        service.publish_notification("AABBCCDD", &msg);
        assert_eq!(service.list_history().len(), 3);
        assert_eq!(sink.0.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn identities_and_content_updates_are_not_collapsed() {
        let (service, sink) = service();
        let original = message();
        service.publish_notification("AABBCCDD", &original);
        service.publish_notification("11223344", &original);
        for update in ["content", "key", "id", "package"] {
            let mut msg = original.clone();
            match update {
                "content" => msg.content = "更新内容".into(),
                "key" => msg.notification_key = "another-notification".into(),
                "id" => msg.notification_id += 1,
                _ => msg.package_name = "org.example.other".into(),
            }
            service.publish_notification("AABBCCDD", &msg);
        }
        assert_eq!(service.list_history().len(), 6);
        assert_eq!(sink.0.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn simultaneous_routes_deliver_once() {
        let (service, sink) = service();
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let service = service.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    service.publish_notification("AABBCCDD", &message());
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(service.list_history().len(), 1);
        assert_eq!(sink.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn replay_window_expires_and_cache_is_bounded() {
        let mut recent = ReplayCache::default();
        let now = Instant::now();
        assert!(recent.remember("AABBCCDD", &message(), now));
        assert!(!recent.remember("AABBCCDD", &message(), now + Duration::from_secs(1)));
        assert!(recent.remember("AABBCCDD", &message(), now + REPLAY_WINDOW));
        for number in 0..200 {
            let mut msg = message();
            msg.message_number = number;
            recent.remember("AABBCCDD", &msg, now + REPLAY_WINDOW);
        }
        assert_eq!(recent.entries.len(), MAX_RECENT);
    }

    #[test]
    fn timestamp_units_do_not_change_notification_identity() {
        let mut recent = ReplayCache::default();
        let now = Instant::now();
        let mut msg = message();
        msg.timestamp = 1_700_000_000;
        assert!(recent.remember("AABBCCDD", &msg, now));
        msg.timestamp *= 1000;
        assert!(!recent.remember("AABBCCDD", &msg, now));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn encrypted_lan_and_cloud_share_one_history_and_delivery_path() {
        use base64::Engine;
        let (service, sink) = service();
        let key = [0x42; 32];
        service
            .peers
            .lock()
            .unwrap()
            .entry("AABBCCDD".into())
            .or_default()
            .encryption_key = Some(key);
        let msg = message();
        let mut lan = MessageEntity::new(constants::CLASS_POST, constants::METHOD_TRANS);
        let mut lan_message = msg.clone();
        for field in [&mut lan_message.title, &mut lan_message.content] {
            *field = base64::engine::general_purpose::STANDARD
                .encode(AesCrypto::aes_gcm_encrypt(field.as_bytes(), &key).unwrap());
        }
        lan.put(
            constants::PARAM_MESSAGE,
            serde_json::to_value(&lan_message).unwrap(),
        );
        let encrypted =
            AesCrypto::aes_gcm_encrypt(&serde_json::to_vec(&msg).unwrap(), &key).unwrap();
        let cloud = serde_json::json!({
            "plainMessage": {"senderDeviceId":"AABBCCDD", "deviceName":"云端名称", "encryptionNumber":1},
            "encryptedMessage":base64::engine::general_purpose::STANDARD.encode(encrypted),
        }).to_string();
        service.handle_entity("AABBCCDD", &lan);
        service.deliver_cloud_notification(&cloud);
        assert_eq!(service.list_history().len(), 1);
        assert_eq!(sink.0.load(Ordering::Relaxed), 1);
        let (service, sink) = self::service();
        service
            .peers
            .lock()
            .unwrap()
            .entry("AABBCCDD".into())
            .or_default()
            .encryption_key = Some(key);
        service.deliver_cloud_notification(&cloud);
        service.handle_entity("AABBCCDD", &lan);
        assert_eq!(service.list_history().len(), 1);
        assert_eq!(sink.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn playback_notifications_never_reach_history_or_sink() {
        let (service, sink) = service();
        let mut msg = message();
        msg.category = "transport".into();
        service.publish_notification("AABBCCDD", &msg);
        assert!(service.list_history().is_empty());
        assert_eq!(sink.0.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn relay_switch_suppresses_delivery_unsubscribes_and_renegotiates() {
        let (service, sink) = service();
        let _guard = service.attach_client_route("AABBCCDD");
        service.install_peer_encryption_key("AABBCCDD", [0x55; 32], 9);
        service.mark_peer_ready("AABBCCDD");

        // 关闭开关：拒绝新通知、清空内存密钥并排队一次 un_sub 退订包
        service.set_relay_enabled(false);
        assert!(!service.has_encryption_key("AABBCCDD"));
        service.publish_notification("AABBCCDD", &message());
        assert!(service.list_history().is_empty());
        assert_eq!(sink.0.load(Ordering::Relaxed), 0);

        let now = Instant::now();
        let unsub_packets = service.poll_client("AABBCCDD", now);
        assert_eq!(unsub_packets.len(), 1);
        let unsub_entity =
            crate::services::notify_trans::MessageEntity::decode(&unsub_packets[0]).unwrap();
        assert_eq!(
            unsub_entity.method_name,
            crate::services::notify_trans::constants::METHOD_UN_SUB
        );
        assert!(service.poll_client("AABBCCDD", now).is_empty());

        // 重新开启开关：活跃连接回到 ExchangingKey 并发起新一轮 exc_key 协商
        service.set_relay_enabled(true);
        let renegotiate = service.poll_client("AABBCCDD", now + Duration::from_secs(1));
        assert_eq!(renegotiate.len(), 1);
        let exc_entity =
            crate::services::notify_trans::MessageEntity::decode(&renegotiate[0]).unwrap();
        assert_eq!(
            exc_entity.method_name,
            crate::services::notify_trans::constants::METHOD_EXC_KEY
        );
    }

    #[test]
    fn wire_timestamp_normalization_handles_units_and_rejects_uptime_millis() {
        use crate::services::notify_trans::normalize_wire_timestamp_ms;

        let expected_ms = 1_750_000_123_000_i64;
        assert_eq!(
            normalize_wire_timestamp_ms(1_750_000_123),
            Some(expected_ms)
        );
        assert_eq!(
            normalize_wire_timestamp_ms(expected_ms + 456),
            Some(expected_ms + 456)
        );
        assert_eq!(
            normalize_wire_timestamp_ms((expected_ms + 456) * 1_000),
            Some(expected_ms + 456)
        );
        assert_eq!(
            normalize_wire_timestamp_ms((expected_ms + 456) * 1_000_000),
            Some(expected_ms + 456)
        );
        // Android uptimeMillis（如连续开机 14 天 = 1_209_600_000ms）与 0/负数不得当作 Unix 时间戳。
        assert_eq!(normalize_wire_timestamp_ms(0), None);
        assert_eq!(normalize_wire_timestamp_ms(-1), None);
        assert_eq!(normalize_wire_timestamp_ms(1_209_600_000), None);
    }

    #[test]
    fn replay_cache_collapses_microseconds_and_milliseconds_of_same_notification() {
        let mut recent = ReplayCache::default();
        let now = Instant::now();
        let mut msg = message();
        msg.timestamp = 1_750_000_123_456;
        assert!(recent.remember("AABBCCDD", &msg, now));
        msg.timestamp = 1_750_000_123_456_789;
        assert!(!recent.remember("AABBCCDD", &msg, now));
        msg.timestamp = 1_750_000_123;
        let mut msg_sec_base = message();
        msg_sec_base.timestamp = 1_750_000_123;
        assert!(recent.remember("AABBCCDD", &msg_sec_base, now));
        msg_sec_base.timestamp = 1_750_000_123_000_000;
        assert!(!recent.remember("AABBCCDD", &msg_sec_base, now));
    }

    #[test]
    fn recorded_notification_uses_local_receipt_time_against_skew_and_bad_units() {
        let (service, _) = service();
        let before = chrono::Utc::now().timestamp_millis();
        for (idx, bad_ts) in [
            0,
            1_209_600_000,               // Android uptimeMillis
            before - 72 * 3600 * 1000,   // 陈旧会话 Notification.when
            before + 300 * 1000,         // 超前时钟偏移
            before * 1_000,              // 微秒单位
        ]
        .into_iter()
        .enumerate()
        {
            let mut msg = message();
            msg.message_number += idx as i32 + 1;
            msg.timestamp = bad_ts;
            service.publish_notification("AABBCCDD", &msg);
        }
        let after = chrono::Utc::now().timestamp_millis();
        let history = service.list_history();
        assert_eq!(history.len(), 5);
        for item in history {
            assert!(
                item.timestamp_ms >= before && item.timestamp_ms <= after,
                "应使用本机接收时间戳而非异常端侧时间: got={}, range=[{}, {}]",
                item.timestamp_ms,
                before,
                after
            );
        }
    }

    #[test]
    fn persisted_history_repairs_legacy_units_and_recovers_from_receipt_id() {
        let dir = std::env::temp_dir().join(format!(
            "notify-history-repair-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notification_history.json");
        let receipt_ms = 1_750_000_555_000_i64;
        let items = vec![
            NotificationHistoryItem {
                id: receipt_ms * 1000 + 1,
                package_name: "org.example.chat".into(),
                category: String::new(),
                title: "秒级记录".into(),
                content: "内容".into(),
                verify_code: String::new(),
                device_name: "示例手机".into(),
                peer_id: "AABBCCDD".into(),
                timestamp_ms: 1_750_000_555,
            },
            NotificationHistoryItem {
                id: receipt_ms * 1000 + 2,
                package_name: "org.example.chat".into(),
                category: String::new(),
                title: "微秒级记录".into(),
                content: "内容".into(),
                verify_code: String::new(),
                device_name: "示例手机".into(),
                peer_id: "AABBCCDD".into(),
                timestamp_ms: receipt_ms * 1000,
            },
            NotificationHistoryItem {
                id: receipt_ms * 1000 + 3,
                package_name: "org.example.chat".into(),
                category: String::new(),
                title: "异常开机时间".into(),
                content: "内容".into(),
                verify_code: String::new(),
                device_name: "示例手机".into(),
                peer_id: "AABBCCDD".into(),
                timestamp_ms: 1_209_600_000,
            },
        ];
        std::fs::write(&path, serde_json::to_vec(&items).unwrap()).unwrap();
        let service = NotifyTransService::with_history_path(path);
        let loaded = service.list_history();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].timestamp_ms, receipt_ms);
        assert_eq!(loaded[1].timestamp_ms, receipt_ms);
        assert_eq!(loaded[2].timestamp_ms, receipt_ms);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn notification_message_deserializes_string_and_integer_timestamps() {
        let msg_str: NotificationMessage = serde_json::from_value(serde_json::json!({
            "packageName": "org.example.chat",
            "title": "测试",
            "timestamp": "1750000123456"
        }))
        .unwrap();
        assert_eq!(msg_str.timestamp, 1_750_000_123_456);
        let msg_empty: NotificationMessage = serde_json::from_value(serde_json::json!({
            "packageName": "org.example.chat",
            "title": "测试",
            "timestamp": ""
        }))
        .unwrap();
        assert_eq!(msg_empty.timestamp, 0);
    }
}
