//! 同网回退通知属于发出拒绝应答的引擎，不能通过主身份的发现记录还原。

use super::{EngineEvent, Runtime, ServiceGeneration};
use crate::host::device_profile::DeviceMode;
use crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME;
use interconnect_core::sdk::InterconnectEngine;
use std::sync::{Arc, mpsc::Receiver};

const EVENT_CAPACITY: usize = 256;

pub(super) struct SecondaryMirror {
    engine: Arc<InterconnectEngine>,
    events: Receiver<EngineEvent>,
}

impl SecondaryMirror {
    pub(super) fn subscribe(mode: DeviceMode, engine: &Arc<InterconnectEngine>) -> Option<Self> {
        (mode == DeviceMode::XiaomiPc).then(|| Self {
            engine: engine.clone(),
            events: engine.subscribe(EVENT_CAPACITY),
        })
    }

    pub(super) fn poll(&self, runtime: &Arc<Runtime>, generation: &ServiceGeneration) {
        for event in self.events.try_iter().take(EVENT_CAPACITY) {
            if generation.stop.is_stopped() {
                break;
            }
            runtime.consume_lan_cast_fallback(&self.engine, event);
        }
    }
}

impl Runtime {
    /// 仅处理投屏完整线路。其他服务的同网回退不代表手机请求开屏。
    pub(in crate::runtime) fn consume_lan_cast_fallback(
        self: &Arc<Self>, source: &Arc<InterconnectEngine>, event: EngineEvent,
    ) {
        if let EngineEvent::InboundLanFallbackTriggered { peer, service_name, wire_service } = event {
            if service_name == MIRROR_CAST_FULL_SERVICE_NAME && wire_service == MIRROR_CAST_FULL_SERVICE_NAME {
                self.takeover_lan_mirror_cast_after_p2p_intercept(source, peer);
            }
        }
    }
}
