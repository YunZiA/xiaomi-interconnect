//! Xiaomi MessageCenter publish/subscribe API surface.
//!
//! Mirrors `com.xiaomi.continuity.messagecenter`:
//! - `options`: `MessageOptions`/`MessageOptionsV2`/`V3`, `MessageData`/`V2`
//!   plus the `DispatchType`/`TrustedTypes`/`SendTypes`/`MsgDataType` tables.
//! - `api`: `IMessageCenter` (publish/unPublish/subscribe/topic config).
//! - `wrapper`: `MsgWrapperUtils` fragment splitting and `MsgPartInfo`.
//! - `topics`: static topic config table plus dynamic named-topic cache.

pub mod api;
pub mod options;
pub mod topics;
pub mod wrapper;

pub use api::{MessageCenter, MessageCenterError, MessageCenterTransport};
pub use options::{
    dispatch_type, msg_data_type, send_types, trusted_types, MessageData, MessageDataV2,
    MessageOptions, MessageOptionsV2, MessageOptionsV3, MESSAGE_DATA_LENGTH_LIMIT,
};
pub use topics::{DynamicTopicCache, NotifyTopicHelper, StaticTopicConfig, TopicConfigInfo};
pub use wrapper::{MsgPartInfo, MsgPartReassembler};
