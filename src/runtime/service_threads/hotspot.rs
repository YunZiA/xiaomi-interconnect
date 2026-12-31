//! 热点只使用归属引擎的服务声明和逻辑通道回执。副身份的地址与发现别名不进入主身份缓存。

use super::{Business, EngineEvent, EngineState, Runtime, ServiceGeneration};
use crate::continuity::device_type::DeviceKind;
use crate::services::hotspot::{HOTSPOT_FULL_SERVICE_NAME, HOTSPOT_SERVICE_NAME};
use interconnect_core::sdk::{InterconnectEngine, PeerMetadata, PeerMetadataSnapshot};
use std::sync::{Arc, mpsc::Receiver};

const EVENT_CAPACITY: usize = 256;

pub(super) struct SecondaryHotspot {
    engine: Arc<InterconnectEngine>,
    events: Receiver<EngineEvent>,
    observed: Vec<PeerMetadataSnapshot>,
}

impl SecondaryHotspot {
    /// 在释放服务启动锁之前订阅，避免业务线程启动前漏掉首个请求的协商结果。
    pub(super) fn subscribe(
        runtime: &Runtime,
        on_event: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<Self> {
        let engine = runtime.business_engine(Business::Hotspot)?;
        if Arc::ptr_eq(&engine, &runtime.engine) {
            return None;
        }
        Some(Self {
            events: engine.subscribe_with_waker(EVENT_CAPACITY, on_event),
            engine,
            observed: Vec::new(),
        })
    }

    /// 轮询归属引擎的热点事件；若本轮达到批处理上限（可能仍有积压）返回 `true`。
    pub(super) fn poll(&mut self, runtime: &Arc<Runtime>, generation: &ServiceGeneration) -> bool {
        if generation.stop.is_stopped()
            || !runtime
                .business_engine(Business::Hotspot)
                .is_some_and(|current| Arc::ptr_eq(&current, &self.engine))
        {
            return false;
        }
        let snapshot = self.engine.snapshot();
        if snapshot.state != EngineState::Running {
            return false;
        }
        self.consume(runtime, generation, snapshot.peer_metadata)
    }

    fn consume(
        &mut self,
        runtime: &Arc<Runtime>,
        generation: &ServiceGeneration,
        peers: Vec<PeerMetadataSnapshot>,
    ) -> bool {
        // 启动订阅前或队列满时可能错过属性事件，按认证快照补齐服务声明。
        for entry in &peers {
            if !self.observed.contains(entry)
                && DeviceKind::from_lyra_type(entry.metadata.device_type)
                    .capabilities()
                    .hotspot
            {
                runtime.register_hotspot_services(&entry.peer.short_id.to_string(), &entry.metadata);
            }
        }
        self.observed = peers;
        let mut drained = 0usize;
        for event in self.events.try_iter().take(EVENT_CAPACITY) {
            drained += 1;
            if generation.stop.is_stopped() {
                break;
            }
            if is_channel_event(&event) {
                runtime.consume_hotspot_event(generation, event);
            }
        }
        drained >= EVENT_CAPACITY
    }
}

pub(super) fn is_channel_event(event: &EngineEvent) -> bool {
    match event {
        EngineEvent::LogicalChannelConfirmed { service_name, .. }
        | EngineEvent::LogicalChannelFailed { service_name, .. }
        | EngineEvent::ChannelOpened { service_name, .. }
        | EngineEvent::ChannelClosed { service_name, .. }
        | EngineEvent::ChannelError { service_name, .. } => {
            service_name.rsplit(':').next() == Some(HOTSPOT_SERVICE_NAME)
        }
        _ => false,
    }
}

impl Runtime {
    pub(super) fn register_hotspot_services(&self, id: &str, metadata: &PeerMetadata) {
        for svc in &metadata.business_services {
            if svc.service_name.rsplit(':').next() != Some(HOTSPOT_SERVICE_NAME) {
                continue;
            }
            let full = if svc.service_name.contains(':') {
                svc.service_name.clone()
            } else if !svc.package_name.trim().is_empty() {
                format!("{}:{}", svc.package_name.trim(), svc.service_name)
            } else {
                HOTSPOT_FULL_SERVICE_NAME.to_owned()
            };
            tracing::info!(service = %full, "发现对端宣告个人热点服务");
            self.plugin_host.hotspot.record_peer_service(id, full);
        }
    }

    pub(super) fn consume_hotspot_event(
        self: &Arc<Self>,
        generation: &ServiceGeneration,
        event: EngineEvent,
    ) {
        if generation.stop.is_stopped() {
            return;
        }
        match event {
            EngineEvent::LogicalChannelFailed {
                peer, service_name, trust_level, status, detail, lease_id,
            } => {
                tracing::warn!(%service_name, trust_level, ?status, %detail,
                    "热点 WLAN 逻辑通道协商失败，记录诊断并立即对账回退");
                self.plugin_host.hotspot.record_logical_channel_failure(
                    &peer.short_id.to_string(), Some(lease_id.key()), trust_level, status, detail,
                );
                self.reconcile_hotspot(generation);
            }
            EngineEvent::LogicalChannelConfirmed { service_name, trust_level, lease_id, .. } => {
                tracing::info!(%service_name, trust_level, lease = ?lease_id.key(), "热点 WLAN 逻辑通道已确认");
            }
            EngineEvent::ChannelOpened { service_name, channel_id, lease_id, .. } => {
                tracing::info!(%service_name, channel_id, lease = ?lease_id.key(), "热点数据通道已开启");
            }
            EngineEvent::ChannelClosed { service_name, channel_id, reason, lease_id, .. } => {
                tracing::info!(%service_name, channel_id, ?reason, lease = ?lease_id.key(), "热点数据通道已关闭");
            }
            EngineEvent::ChannelError { service_name, channel_id, code, detail } => {
                tracing::warn!(%service_name, channel_id, ?code, %detail, "热点数据通道发生错误");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
