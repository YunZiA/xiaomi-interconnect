//! 应用网络能力：从驱动取得观察数据，并委托 SDK 分类。

pub use interconnect_core::sdk::protocol::local_medium::{LocalInterface, classify_interface};

pub fn local_interfaces() -> anyhow::Result<Vec<LocalInterface>> {
    Ok(interconnect_core::sdk::protocol::local_medium::local_interfaces(
        crate::platform::net_interfaces::ipv4_interfaces()?,
    ))
}

pub fn available_mediums() -> u32 {
    interconnect_core::sdk::protocol::local_medium::available_mediums(
        &local_interfaces().unwrap_or_default(),
    )
}

pub fn preferred_interface() -> Option<LocalInterface> {
    interconnect_core::sdk::protocol::local_medium::preferred_interface(local_interfaces().ok()?)
}
