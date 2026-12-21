//! Business routing inside the `shared_channel` service.
//!
//! `SharedChannelImpl` fans every inbound `EXTRA_SHARE_CHANNEL_DATA` payload
//! out to the businesses that attached to the shared channel (ringfind,
//! deviceprofile, tv-lyra, ...). Android broadcasts are replaced here by a
//! registered-handler list: each `SharedChannelHandler` claims the payload
//! it understands (matching `EXTRA_SHARE_CHANNEL_DEVICE_ID` context plus its
//! ServiceType/command byte) and may return a response payload that is sent
//! back over the same channel.

use std::sync::Arc;

use tracing::debug;

use super::protocol::{
    caller_handler_name, response_caller_id, unwrap_caller_payload, wrap_caller_payload,
};

/// A business attached to `shared_channel` (e.g. RingFind, DeviceProfile).
///
/// The handler mirrors the Android `BroadcastReceiver` pair that Xiaomi
/// registers per business: it inspects the raw `EXTRA_SHARE_CHANNEL_DATA`
/// bytes for the given peer and returns `Some(response)` when it consumed the
/// payload, `None` to pass the payload to the next handler.
pub trait SharedChannelHandler: Send + Sync {
    /// Business identifier used for logging (e.g. "ringfind", "deviceprofile").
    fn handler_name(&self) -> &'static str;

    /// Inspect `data`; return `Some(response_bytes)` when the payload belongs
    /// to this business and a reply should be sent, `None` when claimed with
    /// no reply or not claimed at all.
    fn handle_data(&self, device_id: &str, channel_id: i32, data: &[u8]) -> Option<Vec<u8>>;
}

/// Default router implementation backed by an ordered handler list.
///
/// Handlers are consulted in registration order, matching how multiple
/// Android `BroadcastReceiver`s each get a shot at the shared-channel intent.
/// The first handler returning `Some` wins; handlers returning `None` mean
/// "not mine" so dispatch continues.
#[derive(Default)]
pub struct SharedChannelRouter {
    handlers: Vec<Arc<dyn SharedChannelHandler>>,
}

impl SharedChannelRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a business handler (`SharedChannelReceiver` equivalent).
    pub fn register(&mut self, handler: Arc<dyn SharedChannelHandler>) {
        debug!(handler = handler.handler_name(), "shared_channel handler registered");
        self.handlers.push(handler);
    }

    /// Number of registered businesses.
    pub fn handler_count(&self) -> usize {
        self.handlers.len()
    }

    /// Dispatch one `EXTRA_SHARE_CHANNEL_DATA` payload to the businesses.
    /// Returns the response bytes chosen by the claiming handler, if any.
    pub fn dispatch(&self, device_id: &str, channel_id: i32, data: &[u8]) -> Option<Vec<u8>> {
        if let Some((caller_id, inner)) = unwrap_caller_payload(data) {
            if let Some(target_name) = caller_handler_name(caller_id) {
                let mut matched_handler = false;
                for handler in &self.handlers {
                    if handler.handler_name() == target_name {
                        matched_handler = true;
                        if let Some(response) = handler.handle_data(device_id, channel_id, inner) {
                            let resp_caller = response_caller_id(caller_id).unwrap_or(caller_id);
                            debug!(
                                handler = handler.handler_name(),
                                channel_id,
                                caller_id,
                                resp_caller,
                                bytes = inner.len(),
                                "shared_channel caller-prefixed payload claimed"
                            );
                            return Some(wrap_caller_payload(resp_caller, &response));
                        }
                    }
                }
                if matched_handler {
                    return None;
                }
            } else {
                for handler in &self.handlers {
                    if let Some(response) = handler.handle_data(device_id, channel_id, inner) {
                        let resp_caller = response_caller_id(caller_id).unwrap_or(caller_id);
                        debug!(
                            handler = handler.handler_name(),
                            channel_id,
                            caller_id,
                            resp_caller,
                            bytes = inner.len(),
                            "shared_channel caller-prefixed payload claimed by fallback handler"
                        );
                        return Some(wrap_caller_payload(resp_caller, &response));
                    }
                }
            }
        }
        for handler in &self.handlers {
            if let Some(response) = handler.handle_data(device_id, channel_id, data) {
                debug!(
                    handler = handler.handler_name(),
                    channel_id,
                    bytes = data.len(),
                    "shared_channel payload claimed"
                );
                return Some(response);
            }
        }
        debug!(channel_id, bytes = data.len(), "shared_channel payload unrouted");
        None
    }
}

