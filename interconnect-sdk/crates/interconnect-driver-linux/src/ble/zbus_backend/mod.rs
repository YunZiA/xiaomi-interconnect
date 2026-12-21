//! zbus 实现的 BlueZ 原生边界。共享驱动逻辑不依赖具体 D-Bus 绑定。

mod adapter;
pub(super) mod adv;
mod device;
pub(super) mod gatt;
mod lease;

pub(super) use adapter::{Adapter, AdapterEvent, DiscoveryFilter, DiscoveryTransport, Session};
pub(super) use device::{AddressType, Device, DeviceEvent, DeviceProperty};
pub(super) use interconnect_core::driver_api::BleAddress as Address;

use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use zbus::{
    fdo::{DBusProxy, ManagedObjects},
    names::OwnedUniqueName,
    proxy::CacheProperties,
    zvariant::{OwnedObjectPath, OwnedValue},
    Connection, Proxy,
};

const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const SERVICE: &str = "org.bluez.GattService1";
const CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";
const DESCRIPTOR: &str = "org.bluez.GattDescriptor1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
type Properties = HashMap<String, OwnedValue>;

#[derive(Clone)]
struct Bus(Arc<BusInner>);

struct BusInner {
    connection: Connection,
    // 注册与回调绑定同一 bluetoothd 实例；守护进程重启后旧注册不可继续使用。
    owner: OwnedUniqueName,
    runtime: tokio::runtime::Handle,
    notification_leases: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl Bus {
    async fn new() -> Result<Self> {
        // 构建时注册根对象，等待 D-Bus 方法分发器就绪，避免 BlueZ 首次枚举早于监听安装。
        let connection = zbus::connection::Builder::system()?
            .method_timeout(std::time::Duration::from_secs(8))
            .serve_at("/org/interconnect", zbus::fdo::ObjectManager)?
            .build()
            .await?;
        let owner = DBusProxy::new(&connection)
            .await?
            .get_name_owner("org.bluez".try_into()?)
            .await?;
        Ok(Self(Arc::new(BusInner {
            connection,
            owner,
            runtime: tokio::runtime::Handle::current(),
            notification_leases: Mutex::new(HashMap::new()),
        })))
    }

    async fn proxy(&self, path: &str, interface: &str) -> Result<Proxy<'static>> {
        Ok(zbus::proxy::Builder::new(&self.0.connection)
            .destination(self.0.owner.clone())?
            .path(OwnedObjectPath::try_from(path.to_owned())?)?
            .interface(interface.to_owned())?
            .cache_properties(CacheProperties::No)
            .build()
            .await?)
    }

    async fn objects(&self) -> Result<ManagedObjects> {
        Ok(self
            .proxy("/", OBJECT_MANAGER)
            .await?
            .call("GetManagedObjects", &())
            .await?)
    }

    async fn property<T>(&self, path: &str, interface: &str, name: &str) -> Result<T>
    where
        T: TryFrom<OwnedValue>,
        T::Error: Into<zbus::Error>,
    {
        Ok(self
            .proxy(path, interface)
            .await?
            .get_property(name)
            .await?)
    }

    fn connection(&self) -> &Connection {
        &self.0.connection
    }

    fn notification_lock(&self, path: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut leases = self.0.notification_leases.lock().unwrap();
        leases.retain(|_, lease| lease.strong_count() != 0);
        if let Some(lease) = leases.get(path).and_then(Weak::upgrade) {
            return lease;
        }
        let lease = Arc::new(tokio::sync::Mutex::new(()));
        leases.insert(path.into(), Arc::downgrade(&lease));
        lease
    }
}

fn check_sender(
    owner: &OwnedUniqueName,
    header: &zbus::message::Header<'_>,
) -> zbus::fdo::Result<()> {
    if header
        .sender()
        .is_some_and(|name| name.as_str() == owner.as_str())
    {
        Ok(())
    } else {
        Err(zbus::fdo::Error::AccessDenied(
            "仅 BlueZ 守护进程可以调用注册对象".into(),
        ))
    }
}

fn device_address(adapter: &str, path: &str) -> Result<Address> {
    let suffix = path
        .strip_prefix(adapter)
        .and_then(|rest| rest.strip_prefix("/dev_"))
        .context("设备不属于当前适配器")?;
    anyhow::ensure!(!suffix.contains('/'), "不是 BlueZ 设备对象");
    suffix.replace('_', ":").parse()
}

fn path_for_device(adapter: &str, address: Address) -> String {
    format!("{adapter}/dev_{}", address.to_string().replace(':', "_"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_path_resolution_is_adapter_scoped() {
        let address = Address([2, 0, 0, 0, 0, 1]);
        let path = path_for_device("/org/bluez/hci99", address);
        assert_eq!(device_address("/org/bluez/hci99", &path).unwrap(), address);
        assert!(device_address("/org/bluez/hci98", &path).is_err());
        assert!(device_address("/org/bluez/hci99", &format!("{path}/service001")).is_err());
    }
}
