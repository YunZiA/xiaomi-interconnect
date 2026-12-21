//! NetBus multiplexer engine for routing decrypted logical payloads across modules, topics, and services.

// ── NetBus Multiplexer (多路复用解耦与路由引擎) ──

/// Routed topic event dispatched by NetBus multiplexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetBusTopicEvent {
    pub peer_id: String,
    pub topic_id: u8,
    pub sequence: u8,
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
}

/// Routed service payload event dispatched by NetBus multiplexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetBusServiceEvent {
    pub peer_id: String,
    pub service_name: String,
    pub payload: Vec<u8>,
    pub is_encrypted: bool,
}

/// Routed module payload event dispatched by NetBus multiplexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetBusModuleEvent {
    pub peer_id: String,
    pub module_id: u8,
    pub destination_id: u8,
    pub payload: Vec<u8>,
    pub is_encrypted: bool,
}

/// Thread-safe NetBus multiplexer engine.
///
/// Decouples raw inbound transport data from business services,
/// dispatching messages based on `service_name`, `topic_id`, or `module_id`.
pub struct NetBusMultiplexer {
    topic_subscribers: std::sync::RwLock<
        std::collections::HashMap<u8, Vec<tokio::sync::mpsc::Sender<NetBusTopicEvent>>>,
    >,
    service_subscribers: std::sync::RwLock<
        std::collections::HashMap<String, Vec<tokio::sync::mpsc::Sender<NetBusServiceEvent>>>,
    >,
    module_subscribers: std::sync::RwLock<
        std::collections::HashMap<u8, Vec<tokio::sync::mpsc::Sender<NetBusModuleEvent>>>,
    >,
}

impl Default for NetBusMultiplexer {
    fn default() -> Self {
        Self::new()
    }
}

impl NetBusMultiplexer {
    pub fn new() -> Self {
        Self {
            topic_subscribers: std::sync::RwLock::new(std::collections::HashMap::new()),
            service_subscribers: std::sync::RwLock::new(std::collections::HashMap::new()),
            module_subscribers: std::sync::RwLock::new(std::collections::HashMap::new()),
        }
    }

    /// Subscribe to a specific MessageCenter topic ID (e.g. 2 for universalClipboard).
    pub fn subscribe_topic(&self, topic_id: u8) -> tokio::sync::mpsc::Receiver<NetBusTopicEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut map = self.topic_subscribers.write().unwrap();
        map.entry(topic_id).or_default().push(tx);
        rx
    }

    /// Subscribe to a named service (e.g. "universalClipboard", "CrossFileShare", "synergy").
    pub fn subscribe_service(
        &self,
        service_name: &str,
    ) -> tokio::sync::mpsc::Receiver<NetBusServiceEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut map = self.service_subscribers.write().unwrap();
        map.entry(service_name.to_string()).or_default().push(tx);
        rx
    }

    /// Subscribe to a native PayloadModule ID (e.g. 1 for MessageCenter).
    pub fn subscribe_module(
        &self,
        module_id: u8,
    ) -> tokio::sync::mpsc::Receiver<NetBusModuleEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut map = self.module_subscribers.write().unwrap();
        map.entry(module_id).or_default().push(tx);
        rx
    }

    /// Dispatch a topic event to all registered topic subscribers.
    pub fn dispatch_topic(&self, event: NetBusTopicEvent) -> usize {
        let mut map = self.topic_subscribers.write().unwrap();
        let mut delivered = 0;
        if let Some(subs) = map.get_mut(&event.topic_id) {
            subs.retain(|tx| match tx.try_send(event.clone()) {
                Ok(_) => {
                    delivered += 1;
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    delivered += 1;
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
            });
        }
        delivered
    }

    /// Dispatch a service event to all registered service subscribers.
    pub fn dispatch_service(&self, event: NetBusServiceEvent) -> usize {
        let mut map = self.service_subscribers.write().unwrap();
        let mut delivered = 0;
        if let Some(subs) = map.get_mut(&event.service_name) {
            subs.retain(|tx| match tx.try_send(event.clone()) {
                Ok(_) => {
                    delivered += 1;
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    delivered += 1;
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
            });
        }
        delivered
    }

    /// Dispatch a module event to all registered module subscribers.
    pub fn dispatch_module(&self, event: NetBusModuleEvent) -> usize {
        let mut map = self.module_subscribers.write().unwrap();
        let mut delivered = 0;
        if let Some(subs) = map.get_mut(&event.module_id) {
            subs.retain(|tx| match tx.try_send(event.clone()) {
                Ok(_) => {
                    delivered += 1;
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    delivered += 1;
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
            });
        }
        delivered
    }

    /// Demultiplex a raw payload received from a NetBus logical connection.
    ///
    /// Parses the 1-byte module ID, extracts application payload, and
    /// routes to registered module, service, and topic subscribers.
    pub fn dispatch_payload(
        &self,
        peer_id: &str,
        destination_id: u8,
        encrypted: bool,
        data: &[u8],
    ) -> usize {
        if data.is_empty() {
            return 0;
        }

        let module_id = data[0];
        let body = &data[1..];
        let mut delivered = self.dispatch_module(NetBusModuleEvent {
            peer_id: peer_id.to_string(),
            module_id,
            destination_id,
            payload: body.to_vec(),
            is_encrypted: encrypted,
        });

        // Module 1 is MessageCenter: contains static topic records
        if module_id == 1 && !body.is_empty() {
            let sync_data =
                crate::continuity::wire::sync_frame::parse_message_center_sync(body).ok();
            let raw_topic_data = sync_data.as_deref().unwrap_or(body);
            let records =
                crate::services::clipboard::message_center::decode_topic_records(raw_topic_data)
                    .or_else(|_| {
                        let stripped = raw_topic_data.strip_prefix(&[0]).unwrap_or(raw_topic_data);
                        crate::services::clipboard::message_center::decode_topic_records(stripped)
                    });
            if let Ok(records) = records {
                for record in records {
                    use crate::services::clipboard::message_center::TopicRecord;
                    match record {
                        TopicRecord::Static(record) => {
                            delivered += self.dispatch_topic(NetBusTopicEvent {
                                peer_id: peer_id.to_string(),
                                topic_id: record.topic_id,
                                sequence: record.sequence,
                                base_data: record.base_data.clone(),
                                extend_data: record.extend_data.clone(),
                            });

                            // Map known topics to services
                            let svc_name = match record.topic_id {
                                2 => Some("universalClipboard"),
                                3 => Some("relayPhoneCall"),
                                _ => None,
                            };
                            if let Some(name) = svc_name {
                                delivered += self.dispatch_service(NetBusServiceEvent {
                                    peer_id: peer_id.to_string(),
                                    service_name: name.to_string(),
                                    payload: body.to_vec(),
                                    is_encrypted: encrypted,
                                });
                            }
                        }
                        TopicRecord::Dynamic(record) => {
                            // Dynamic named topics (e.g. "notifi_trans") route
                            // to their service subscriber by topic name.
                            delivered += self.dispatch_service(NetBusServiceEvent {
                                peer_id: peer_id.to_string(),
                                service_name: record.topic_name.clone(),
                                payload: record.extend_data.clone(),
                                is_encrypted: encrypted,
                            });
                        }
                    }
                }
            }
        }

        delivered
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netbus_multiplexer_routes_topics_and_modules() {
        let multiplexer = NetBusMultiplexer::new();
        let mut topic2_rx = multiplexer.subscribe_topic(2);
        let mut service_clip_rx = multiplexer.subscribe_service("universalClipboard");
        let mut module1_rx = multiplexer.subscribe_module(1);

        let topic_record = crate::services::clipboard::message_center::StaticTopicRecord {
            topic_id: 2,
            sequence: 3,
            base_data: vec![0x86, 0xEC],
            extend_data: b"Multiplexer Test".to_vec(),
        };
        let mut encoded =
            crate::services::clipboard::message_center::encode_static_topic_message(&[
                topic_record,
            ])
            .unwrap();
        let mut module_payload = vec![1u8]; // Module 1
        module_payload.append(&mut encoded);

        let count = multiplexer.dispatch_payload("peer_phone", 10, true, &module_payload);
        assert!(count >= 3);

        let top = topic2_rx.try_recv().expect("received topic");
        assert_eq!(top.topic_id, 2);
        assert_eq!(top.extend_data, b"Multiplexer Test");
        assert_eq!(top.peer_id, "peer_phone");

        let svc = service_clip_rx.try_recv().expect("received service");
        assert_eq!(svc.service_name, "universalClipboard");
        assert!(svc.is_encrypted);

        let mod_ev = module1_rx.try_recv().expect("received module");
        assert_eq!(mod_ev.module_id, 1);
        assert_eq!(mod_ev.destination_id, 10);
    }

    #[test]
    fn netbus_multiplexer_unwraps_message_center_sync_frame() {
        let multiplexer = NetBusMultiplexer::new();
        let mut topic2_rx = multiplexer.subscribe_topic(2);

        let topic_record = crate::services::clipboard::message_center::StaticTopicRecord {
            topic_id: 2,
            sequence: 5,
            base_data: vec![0x86, 0xEC],
            extend_data: b"SyncFrame Multiplexer Test".to_vec(),
        };
        let encoded_topics =
            crate::services::clipboard::message_center::encode_static_topic_message(&[
                topic_record,
            ])
            .unwrap();
        let mut sync_wrapped =
            crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topics)
                .unwrap();
        let mut module_payload = vec![1u8];
        module_payload.append(&mut sync_wrapped);

        let count = multiplexer.dispatch_payload("peer_phone", 10, true, &module_payload);
        assert!(count >= 1);

        let top = topic2_rx.try_recv().expect("received topic from sync frame");
        assert_eq!(top.topic_id, 2);
        assert_eq!(top.sequence, 5);
        assert_eq!(top.extend_data, b"SyncFrame Multiplexer Test");
    }
}
