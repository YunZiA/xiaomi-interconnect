//! Xiaomi Networking service API models.
//!
//! Mirrors `com.xiaomi.continuity.networking`:
//! - `property`: the 47 `PropertyType` keys plus the local filters.
//! - `registry`: per-device property values and change listeners.
//! - `service_info`: `ServiceInfo` CRUD and `TrustedDeviceInfo` views.
//! - `policy`: `NetworkingType`, `updateNetworkingPolicy`, runtime gating.

pub mod policy;
pub mod property;
pub mod registry;
pub mod service_info;

pub use policy::{local_networking_type, NetworkAbility, NetworkingPolicy, RuntimeState};
pub use property::{
    DeviceFilter, NetworkingFilter, PropertyFilter, PropertyType, PropertyValue, ServiceFilter,
};
pub use registry::{LocalCapabilities, PropertyListener, PropertyRegistry};
pub use service_info::{
    ServiceInfo, ServiceInfoListener, ServiceInfoRegistry, TrustedDeviceInfo,
};
