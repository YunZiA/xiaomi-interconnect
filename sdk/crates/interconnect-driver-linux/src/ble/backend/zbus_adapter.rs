//! 纯 zbus 原生适配器与显式注销实现。

use super::super::zbus_backend;
use super::{Advertisement, AdvertisementBackend, PlatformAdapter, Registration};
use anyhow::{Context, Result};
use interconnect_core::driver_api::{BleAdapterInfo, BleAddress, BoxFuture};

use super::remote_binding::implement_remote_binding;

fn discovery_event(event: zbus_backend::AdapterEvent) -> Option<DiscoveryEvent> {
    match event {
        zbus_backend::AdapterEvent::DeviceAdded(address) => Some(DiscoveryEvent::Added(address)),
        zbus_backend::AdapterEvent::DeviceRemoved(address) => {
            Some(DiscoveryEvent::Removed(address))
        }
    }
}

fn device_change(event: zbus_backend::DeviceEvent) -> Option<DeviceChange> {
    use zbus_backend::DeviceProperty as Property;
    match event {
        zbus_backend::DeviceEvent::PropertyChanged(
            Property::ServiceData(_) | Property::ManufacturerData(_),
        ) => Some(DeviceChange::Advertisement),
        zbus_backend::DeviceEvent::PropertyChanged(Property::Rssi(_)) => Some(DeviceChange::Rssi),
        zbus_backend::DeviceEvent::PropertyChanged(Property::Connected(connected)) => {
            Some(DeviceChange::Connected(connected))
        }
    }
}

implement_remote_binding!(zbus_backend, discovery_event, device_change);

use super::local_binding::implement_local_binding;

fn control_event(
    event: zbus_backend::gatt::local::CharacteristicControlEvent,
) -> Option<Box<dyn NotificationWriter>> {
    use zbus_backend::gatt::local::CharacteristicControlEvent;
    match event {
        CharacteristicControlEvent::Notify(writer) => Some(Box::new(writer)),
    }
}

implement_local_binding!(zbus_backend, control_event);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_events_preserve_endpoint_and_disconnection() {
        let address = BleAddress([2, 0, 0, 0, 0, 1]);
        assert_eq!(
            discovery_event(zbus_backend::AdapterEvent::DeviceAdded(address)),
            Some(DiscoveryEvent::Added(address))
        );
        assert_eq!(
            discovery_event(zbus_backend::AdapterEvent::DeviceRemoved(address)),
            Some(DiscoveryEvent::Removed(address))
        );
        assert_eq!(
            device_change(zbus_backend::DeviceEvent::PropertyChanged(
                zbus_backend::DeviceProperty::Connected(false)
            )),
            Some(DeviceChange::Connected(false))
        );
        assert_eq!(
            device_change(zbus_backend::DeviceEvent::PropertyChanged(
                zbus_backend::DeviceProperty::ManufacturerData(())
            )),
            Some(DeviceChange::Advertisement)
        );
    }
}

impl Registration for zbus_backend::adv::AdvertisementHandle {
    fn unregister(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            (*self).unregister().await;
        })
    }
}

impl Registration for zbus_backend::gatt::local::ApplicationHandle {
    fn unregister(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            (*self).unregister().await;
        })
    }
}

impl PlatformAdapter for zbus_backend::Adapter {
    fn info(&self) -> BoxFuture<'_, Result<BleAdapterInfo>> {
        Box::pin(async move {
            let address = self.address().await.context("读取蓝牙地址失败")?;
            Ok(BleAdapterInfo {
                name: self.name().into(),
                address: (address != BleAddress::default()).then_some(address),
                powered: self.is_powered().await.unwrap_or(false),
                discoverable: self.is_discoverable().await.unwrap_or(false),
                pairable: self.is_pairable().await.unwrap_or(false),
            })
        })
    }

    fn power_on_if_needed(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if !self.is_powered().await.unwrap_or(false) {
                self.set_powered(true).await.context("开启蓝牙适配器失败")?;
            }
            Ok(())
        })
    }

    fn manufacturer_advertising_supported(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.active_advertising_instances().await.is_ok() })
    }

    fn connected(&self, address: BleAddress) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            match self.device(address) {
                Ok(device) => device.is_connected().await.unwrap_or(false),
                Err(_) => false,
            }
        })
    }
}

impl AdvertisementBackend for zbus_backend::Adapter {
    fn register_broadcast(
        &self,
        advertisement: Advertisement,
    ) -> BoxFuture<'_, Result<Box<dyn Registration>>> {
        Box::pin(async move {
            let handle = self
                .advertise(zbus_backend::adv::Advertisement {
                    advertisement_type: zbus_backend::adv::Type::Peripheral,
                    service_uuids: advertisement.service_uuids,
                    service_data: advertisement.service_data,
                    manufacturer_data: advertisement.manufacturer_data,
                    discoverable: advertisement.discoverable,
                    local_name: advertisement.local_name,
                    timeout: advertisement.timeout,
                    min_interval: advertisement.min_interval,
                    max_interval: advertisement.max_interval,
                    secondary_channel: None,
                })
                .await?;
            Ok(Box::new(handle) as Box<dyn Registration>)
        })
    }
}
