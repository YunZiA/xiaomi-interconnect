//! Xiaomi Networking service API models.
//!
//! Mirrors `com.xiaomi.continuity.networking`:
//! - `property`: the 47 `PropertyType` keys plus the local filters.
//! - `registry`: per-device property values and change listeners.
//! - `service_info`: `ServiceInfo` CRUD and `TrustedDeviceInfo` views.
//! - `policy`: `NetworkingType`, `updateNetworkingPolicy`, runtime gating.

pub mod property;
pub mod registry;

pub use property::PropertyValue;
