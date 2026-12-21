//! Interconnect service plugin contract and lifecycle coordinator.
//!
//! Establishes the standard plugin interface for HyperOS distributed capabilities:
//! - Universal Clipboard (`universalClipboard`)
//! - MiShare / CrossFileShare (`CrossFileShare`)
//! - Cross-screen Synergy (`synergy`)
//! - Screen Cast / Mirror (`cast`)
//! - Media Relay (`mediaRelay`)

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, RwLock};

pub use crate::services::service_mask;
use crate::transport::TransportConnection;

pub use crate::services::InterconnectService;

/// Dynamic trait object wrapper for `InterconnectService`.
pub type DynInterconnectService = Arc<dyn InterconnectServiceWrapper>;

/// Object-safe companion trait allowing dynamic dispatch in `ServiceManager`.
pub trait InterconnectServiceWrapper: Send + Sync {
    fn service_name(&self) -> &'static str;
    fn service_mask(&self) -> u32;
    fn on_start_dyn(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>>;
    fn on_connection_ready_dyn<'a>(
        &'a self,
        peer_id: &'a str,
        transport: &'a dyn TransportConnection,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
    fn on_payload_received_dyn<'a>(
        &'a self,
        peer_id: &'a str,
        payload: &'a [u8],
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
    fn on_connection_closed_dyn<'a>(
        &'a self,
        peer_id: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
    fn on_stop_dyn(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>>;
}

impl<T: InterconnectService> InterconnectServiceWrapper for T {
    fn service_name(&self) -> &'static str {
        self.service_name()
    }

    fn service_mask(&self) -> u32 {
        self.service_mask()
    }

    fn on_start_dyn(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(self.on_start())
    }

    fn on_connection_ready_dyn<'a>(
        &'a self,
        peer_id: &'a str,
        transport: &'a dyn TransportConnection,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(self.on_connection_ready(peer_id, transport))
    }

    fn on_payload_received_dyn<'a>(
        &'a self,
        peer_id: &'a str,
        payload: &'a [u8],
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(self.on_payload_received(peer_id, payload))
    }

    fn on_connection_closed_dyn<'a>(
        &'a self,
        peer_id: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(self.on_connection_closed(peer_id))
    }

    fn on_stop_dyn(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(self.on_stop())
    }
}

/// Central manager orchestrating lifecycle and routing for all loaded plugins.
pub struct ServiceManager {
    services: RwLock<HashMap<&'static str, DynInterconnectService>>,
}

impl Default for ServiceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceManager {
    pub fn new() -> Self {
        Self {
            services: RwLock::new(HashMap::new()),
        }
    }

    /// Register an interconnect service plugin.
    pub fn register<S: InterconnectService + 'static>(&self, service: S) {
        let mut map = self.services.write().unwrap();
        map.insert(service.service_name(), Arc::new(service));
    }

    /// Retrieve a registered service plugin by name.
    pub fn get(&self, name: &str) -> Option<DynInterconnectService> {
        let map = self.services.read().unwrap();
        map.get(name).cloned()
    }

    /// Start all registered services.
    pub async fn start_all(&self) -> anyhow::Result<()> {
        let svcs: Vec<_> = {
            let map = self.services.read().unwrap();
            map.values().cloned().collect()
        };
        for svc in svcs {
            svc.on_start_dyn().await?;
        }
        Ok(())
    }

    /// Stop all registered services.
    pub async fn stop_all(&self) -> anyhow::Result<()> {
        let svcs: Vec<_> = {
            let map = self.services.read().unwrap();
            map.values().cloned().collect()
        };
        for svc in svcs {
            svc.on_stop_dyn().await?;
        }
        Ok(())
    }

    /// Dispatch payload to a specific service.
    pub async fn dispatch_to_service(
        &self,
        service_name: &str,
        peer_id: &str,
        payload: &[u8],
    ) -> anyhow::Result<bool> {
        let svc = {
            let map = self.services.read().unwrap();
            map.get(service_name).cloned()
        };
        if let Some(s) = svc {
            s.on_payload_received_dyn(peer_id, payload).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Notify all services that a connection with peer is ready.
    pub async fn notify_connection_ready(
        &self,
        peer_id: &str,
        transport: &dyn TransportConnection,
    ) {
        let svcs: Vec<_> = {
            let map = self.services.read().unwrap();
            map.values().cloned().collect()
        };
        for svc in svcs {
            let _ = svc.on_connection_ready_dyn(peer_id, transport).await;
        }
    }

    /// Notify all services that a peer connection closed.
    pub async fn notify_connection_closed(&self, peer_id: &str) {
        let svcs: Vec<_> = {
            let map = self.services.read().unwrap();
            map.values().cloned().collect()
        };
        for svc in svcs {
            svc.on_connection_closed_dyn(peer_id).await;
        }
    }

    /// Combined bitmask of all currently registered services.
    pub fn aggregate_service_mask(&self) -> u32 {
        let map = self.services.read().unwrap();
        map.values().fold(0, |acc, svc| acc | svc.service_mask())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockClipboardService {
        started: AtomicBool,
        payload_count: AtomicUsize,
    }

    impl MockClipboardService {
        fn new() -> Self {
            Self {
                started: AtomicBool::new(false),
                payload_count: AtomicUsize::new(0),
            }
        }
    }

    impl InterconnectService for MockClipboardService {
        fn service_name(&self) -> &'static str {
            "universalClipboard"
        }

        fn service_mask(&self) -> u32 {
            service_mask::CLIPBOARD
        }

        async fn on_start(&self) -> anyhow::Result<()> {
            self.started.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn on_connection_ready(
            &self,
            _peer_id: &str,
            _transport: &dyn TransportConnection,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_payload_received(&self, _peer_id: &str, payload: &[u8]) -> anyhow::Result<()> {
            self.payload_count
                .fetch_add(payload.len(), Ordering::SeqCst);
            Ok(())
        }

        async fn on_connection_closed(&self, _peer_id: &str) {}

        async fn on_stop(&self) -> anyhow::Result<()> {
            self.started.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn service_manager_lifecycle_and_dispatch() {
        let manager = ServiceManager::new();
        let _clip_service = Arc::new(MockClipboardService::new());
        manager.register(MockClipboardService::new());

        assert_eq!(manager.aggregate_service_mask(), service_mask::CLIPBOARD);

        manager.start_all().await.unwrap();

        let dispatched = manager
            .dispatch_to_service("universalClipboard", "phone_1", b"test_clip_data")
            .await
            .unwrap();
        assert!(dispatched);

        let unknown = manager
            .dispatch_to_service("unknown_service", "phone_1", b"data")
            .await
            .unwrap();
        assert!(!unknown);

        manager.stop_all().await.unwrap();
    }
}
