//! 蓝牙广播与 ATT 之上的平台无关字节协议。

mod advertisement;
mod client;
pub(crate) use crate::gatt_wire::ingress;
mod peripheral;
mod session_manager;
mod roles;
pub use roles::{BleRoles, RoleResources};
pub use session_manager::{BleSessionManager, InteractiveGattGuard};
pub(crate) use session_manager::InteractiveProbe;
pub use peripheral::{continuity_gatt_services, continuity_gatt_notifications};

pub use advertisement::{build_fcc0_service_data, XiaomiAdvPayloadBuilder, XiaomiBleAdvertisement};
pub(crate) use advertisement::build_fcc0_service_data_for_type;
pub use client::GattClient;
pub use crate::gatt_wire::*;
