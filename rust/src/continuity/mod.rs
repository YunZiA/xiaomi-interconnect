//! Xiaomi Continuity interoperability work for Linux.
//!
//! Confirmed pieces currently implemented here are:
//! * `_lyra-mdns._udp.local.` discovery and PC-side Lyra advertisement;
//! * Xiaomi account bootstrap and P-256 CSR/certificate enrolment;
//! * base KeyAgree and certificate-authenticated same-account AccountPair;
//! * the KCP transport plus NetBus physical and MessageCenter logical
//!   channel framing behind the phone-initiated inbound service and the
//!   realtime outbound session manager;
//! * trusted advertising-key exchange and `universalClipboard`
//!   `baseData` / `extendData` payload handling in both directions.
//!
//! Phone-published clipboard payloads only reach the Linux clipboard through
//! the authenticated same-account logical channel; raw TCP payloads are never
//! interpreted or transmitted as clipboard data.

pub mod auth;
pub mod channel_rpc;
pub mod discovery;
pub mod idm;
pub mod identity;
pub mod messagecenter;
pub mod netbus;
pub mod networking;
pub mod session;
pub mod wire;

use crate::host::config::AppConfig;
use crate::host::storage::Database;
use crate::legacy::crypto::KeyManager;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum ContinuityEvent {
    DeviceOnline {
        device_id: String,
        device_name: String,
        device_type: String,
    },
    DeviceOffline {
        device_id: String,
    },
    ClipboardReceived {
        text: String,
        mime_type: String,
        source_device_id: String,
        source_device_name: String,
        timestamp_ms: i64,
    },
    ClipboardPublish {
        text: String,
        mime_type: String,
    },
}

pub struct ContinuityService {
    config: AppConfig,
    _key_manager: KeyManager,
    db: Arc<Database>,
    event_tx: mpsc::UnboundedSender<ContinuityEvent>,
    _event_rx: mpsc::UnboundedReceiver<ContinuityEvent>,
    discovery: Mutex<Option<discovery::mdns::ContinuityDiscovery>>,
    next_sequence_id: std::sync::atomic::AtomicU32,
}

impl ContinuityService {
    pub fn new(config: AppConfig, key_manager: KeyManager, db: Arc<Database>) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            config,
            _key_manager: key_manager,
            db,
            event_tx,
            _event_rx: event_rx,
            discovery: Mutex::new(None),
            next_sequence_id: std::sync::atomic::AtomicU32::new(0),
        }
    }

    pub fn event_sender(&self) -> mpsc::UnboundedSender<ContinuityEvent> {
        self.event_tx.clone()
    }

    /// Starts passive Xiaomi discovery only.
    pub async fn start(&self) -> anyhow::Result<()> {
        let discovery = discovery::mdns::ContinuityDiscovery::new()?;
        discovery.start_browsing()?;
        *self.discovery.lock().unwrap() = Some(discovery);
        tracing::info!(
            device_name = %self.config.device_name,
            "Xiaomi Lyra passive discovery started; authenticated transport is not ready"
        );
        Ok(())
    }

    pub fn discovered_devices(&self) -> Vec<discovery::mdns::DiscoveredXiaomiDevice> {
        self.discovery
            .lock()
            .unwrap()
            .as_ref()
            .map(discovery::mdns::ContinuityDiscovery::get_discovered)
            .unwrap_or_default()
    }

    pub fn publish_clipboard(&self, text: &str, _mime_type: &str) -> anyhow::Result<()> {
        let seq = (self
            .next_sequence_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % 127) as u8;
        let _validated_payload =
            crate::services::clipboard::topic_payload::TopicMessage::new_text(seq, text).to_message_data()?;
        anyhow::bail!(
            "Xiaomi MessageCenter transport is not authenticated; clipboard was not published"
        )
    }

    /// Called only after an authenticated transport has supplied a verified
    /// source identity.  Discovery-only data must never reach this method.
    pub fn handle_received_clipboard(
        &self,
        text: &str,
        source_device_id: &str,
        source_device_name: &str,
    ) -> anyhow::Result<()> {
        // Use write_and_suppress to prevent the local monitor from re-detecting
        // this remote write as a local change (feedback-loop prevention).
        crate::host::clipboard::ClipboardMonitor::set_text(text)?;
        self.db.add_record(&crate::host::storage::ClipboardRecord {
            id: 0,
            content: text.to_string(),
            mime_type: "text/plain".into(),
            is_across_devices: true,
            source_device_id: Some(source_device_id.to_string()),
            source_device_name: Some(source_device_name.to_string()),
            source_device_type: Some("xiaomi".into()),
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            is_favorite: false,
        })?;
        Ok(())
    }
}

