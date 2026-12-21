//! Inbound service supervision. The service runs on a dedicated thread of this
//! process: there is no child executable, no pipe and no OS process boundary.

use super::Runtime;
use super::XiaomiInboundService;
use crate::continuity::session::inbound::InboundServiceOptions;
use crate::runtime::service_bus;
use anyhow::Context;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

impl Runtime {
    /// True while the inbound service thread is alive; reaps a finished thread.
    pub(super) fn inbound_service_is_running(
        self: &Arc<Self>,
        slot: &mut Option<XiaomiInboundService>,
    ) -> bool {
        let Some(service) = slot.as_mut() else {
            return false;
        };
        if !service.handle.is_finished() {
            return true;
        }
        self.transport
            .service_running
            .store(false, Ordering::Release);
        slot.take();
        false
    }

    pub(super) fn start_xiaomi_inbound_service(self: &Arc<Self>) -> anyhow::Result<()> {
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        if self.is_closed() {
            anyhow::bail!("runtime is closed");
        }
        if self.inbound_service_is_running(&mut slot) {
            return Ok(());
        }

        service_bus::reset_service_stop();
        let (events, receiver) = std::sync::mpsc::channel::<service_bus::XiaomiServiceMessage>();
        service_bus::install_service_event_sink(events);

        let generation = self
            .transport
            .xiaomi_inbound_generation
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        let owner = Arc::clone(self);
        std::thread::Builder::new()
            .name("xiaomi-inbound-events".into())
            .spawn(move || owner.read_service_events(receiver, generation))
            .context("start Xiaomi inbound event reader")?;

        let options = InboundServiceOptions {
            // A short accept poll keeps `service.stop` responsive; established
            // sessions run on their own worker threads and are unaffected.
            accept_timeout: Duration::from_secs(1),
            bind_port: crate::continuity::discovery::mdns::FIXED_INBOUND_KCP_PORT,
            data_dir: self.config.data_dir.clone(),
        };
        let handle = std::thread::Builder::new()
            .name("xiaomi-inbound-service".into())
            .spawn(move || {
                if let Err(error) = crate::continuity::session::inbound::run_service(options) {
                    tracing::warn!(error = %format!("{error:#}"), "Xiaomi inbound service stopped");
                }
            })
            .context("start Xiaomi inbound service thread")?;

        *slot = Some(XiaomiInboundService { handle });
        self.transport
            .service_running
            .store(true, Ordering::Release);
        self.transport
            .service_start_count
            .fetch_add(1, Ordering::AcqRel);
        *self.last_error.lock().unwrap() = None;
        Ok(())
    }

    pub(super) fn stop_xiaomi_inbound_service(self: &Arc<Self>) {
        self.transport
            .xiaomi_inbound_generation
            .fetch_add(1, Ordering::AcqRel);
        self.transport
            .service_running
            .store(false, Ordering::Release);
        service_bus::request_service_stop();
        if let Some(service) = self.transport.xiaomi_inbound.lock().unwrap().take() {
            // The accept loop polls every second, so this join is bounded.
            let _ = service.handle.join();
        }
        // Dropping the sink releases the event reader thread as well.
        service_bus::clear_service_event_sink();
        self.transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .clear();
        self.transport
            .client
            .lock()
            .unwrap()
            .mark_transport_disconnected();
    }
}
