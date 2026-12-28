//! 适配器选择、LE 发现租约以及原生连接入口。

use super::*;
use std::collections::HashSet;
use tokio::sync::{mpsc, Mutex};
use tokio_stream::{wrappers::ReceiverStream, StreamExt};

pub(in super::super) struct Session(Bus);

impl Session {
    pub async fn new() -> Result<Self> {
        Ok(Self(Bus::new().await?))
    }

    pub async fn default_adapter(&self) -> Result<Adapter> {
        let objects = self.0.objects().await?;
        let path = objects
            .iter()
            .filter(|(_, interfaces)| interfaces.keys().any(|name| name.as_str() == ADAPTER))
            .map(|(path, _)| path.as_str())
            .min()
            .context("没有 BlueZ 适配器")?
            .to_owned();
        let name = path
            .rsplit('/')
            .next()
            .context("适配器路径无效")?
            .to_owned();
        Ok(Adapter {
            bus: self.0.clone(),
            path,
            name,
            discovery: Arc::new(Mutex::new(())),
        })
    }
}

#[derive(Clone)]
pub(in super::super) struct Adapter {
    pub(super) bus: Bus,
    pub(super) path: String,
    name: String,
    discovery: Arc<Mutex<()>>,
}

#[derive(Clone, Copy, Default)]
pub(in super::super) enum DiscoveryTransport {
    #[default]
    Le,
}

#[derive(Default)]
pub(in super::super) struct DiscoveryFilter {
    pub transport: DiscoveryTransport,
    pub duplicate_data: bool,
}

#[derive(Debug)]
pub(in super::super) enum AdapterEvent {
    DeviceAdded(Address),
    DeviceRemoved(Address),
}

impl Adapter {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub async fn address(&self) -> Result<Address> {
        self.bus
            .property::<String>(&self.path, ADAPTER, "Address")
            .await?
            .parse()
    }
    pub async fn is_powered(&self) -> Result<bool> {
        self.bus.property(&self.path, ADAPTER, "Powered").await
    }
    pub async fn is_discoverable(&self) -> Result<bool> {
        self.bus.property(&self.path, ADAPTER, "Discoverable").await
    }
    pub async fn is_pairable(&self) -> Result<bool> {
        self.bus.property(&self.path, ADAPTER, "Pairable").await
    }
    pub async fn set_powered(&self, powered: bool) -> Result<()> {
        Ok(self
            .bus
            .proxy(&self.path, ADAPTER)
            .await?
            .set_property("Powered", powered)
            .await?)
    }
    pub async fn active_advertising_instances(&self) -> Result<u8> {
        self.bus
            .property(
                &self.path,
                "org.bluez.LEAdvertisingManager1",
                "ActiveInstances",
            )
            .await
    }
    pub fn device(&self, address: Address) -> Result<Device> {
        anyhow::ensure!(address != Address::default(), "无效 BLE 地址");
        Ok(Device::new(
            self.bus.clone(),
            path_for_device(&self.path, address),
            address,
        ))
    }

    pub async fn device_addresses(&self) -> Result<Vec<Address>> {
        Ok(self
            .bus
            .objects()
            .await?
            .into_iter()
            .filter(|(_, interfaces)| interfaces.keys().any(|name| name.as_str() == DEVICE))
            .filter_map(|(path, _)| device_address(&self.path, path.as_str()).ok())
            .collect())
    }

    pub async fn connect_device(&self, address: Address, kind: AddressType) -> Result<Device> {
        let options = HashMap::from([
            ("Address", zbus::zvariant::Value::from(address.to_string())),
            ("AddressType", zbus::zvariant::Value::from(kind.wire_name())),
        ]);
        let path: OwnedObjectPath = self
            .bus
            .proxy(&self.path, ADAPTER)
            .await?
            // 和 Device1.Connect 一样，由建连管理器控制等待时限。
            .call_with_flags("ConnectDevice", Default::default(), &(options,))
            .await?
            .context("BlueZ ConnectDevice 未返回回复")?;
        let actual = device_address(&self.path, path.as_str())?;
        Ok(Device::new(self.bus.clone(), path.to_string(), actual))
    }

    pub async fn set_discovery_filter(&self, filter: DiscoveryFilter) -> Result<()> {
        let transport = match filter.transport {
            DiscoveryTransport::Le => "le",
        };
        let options = HashMap::from([
            ("Transport", zbus::zvariant::Value::from(transport)),
            (
                "DuplicateData",
                zbus::zvariant::Value::from(filter.duplicate_data),
            ),
        ]);
        Ok(self
            .bus
            .proxy(&self.path, ADAPTER)
            .await?
            .call("SetDiscoveryFilter", &(options,))
            .await?)
    }

    pub async fn discover_devices(&self) -> Result<ReceiverStream<AdapterEvent>> {
        let guard = self.discovery.clone().lock_owned().await;
        let adapter = self.bus.proxy(&self.path, ADAPTER).await?;
        let manager = self.bus.proxy("/", OBJECT_MANAGER).await?;
        let mut added = manager.receive_signal("InterfacesAdded").await?;
        let mut removed = manager.receive_signal("InterfacesRemoved").await?;
        let (tx, rx) = mpsc::channel(64);
        let this = self.clone();
        // 先订阅对象事件再开始发现、获取快照，避免首次查询与事件安装之间遗漏对象。
        let lease = lease::MethodLease::new(&self.bus, adapter.clone(), guard, "StopDiscovery");
        adapter.call::<_, _, ()>("StartDiscovery", &()).await?;
        tokio::spawn(async move {
            let mut known = HashSet::new();
            let initial = tokio::select! { _ = tx.closed() => None, result = this.device_addresses() => result.ok() };
            if let Some(initial) = initial {
                for address in initial {
                    if known.insert(address)
                        && tx.send(AdapterEvent::DeviceAdded(address)).await.is_err()
                    {
                        break;
                    }
                }
                loop {
                    tokio::select! {
                        _ = tx.closed() => break,
                        message = added.next() => {
                            let Some(message) = message else { break; };
                            let Ok((path, interfaces)) = message.body().deserialize::<(OwnedObjectPath, HashMap<String, Properties>)>() else { continue; };
                            if interfaces.contains_key(DEVICE) {
                                if let Ok(address) = device_address(&this.path, path.as_str()) {
                                    if known.insert(address) && tx.send(AdapterEvent::DeviceAdded(address)).await.is_err() { break; }
                                }
                            }
                        }
                        message = removed.next() => {
                            let Some(message) = message else { break; };
                            let Ok((path, interfaces)) = message.body().deserialize::<(OwnedObjectPath, Vec<String>)>() else { continue; };
                            if interfaces.iter().any(|name| name == DEVICE) {
                                if let Ok(address) = device_address(&this.path, path.as_str()) {
                                    known.remove(&address);
                                    if tx.send(AdapterEvent::DeviceRemoved(address)).await.is_err() { break; }
                                }
                            }
                        }
                    }
                }
            }
            // 启停请求属于同一 D-Bus 连接及同一租约，旧任务释放前不会开始新一轮发现。
            lease.stop().await;
        });
        Ok(ReceiverStream::new(rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, zbus::DBusError)]
    #[zbus(prefix = "org.bluez.Error")]
    enum ConnectReply {
        InProgress,
        Failed(String),
        #[zbus(error)]
        ZBus(zbus::Error),
    }

    struct BusyDevice;
    struct BusyAdapter;

    #[zbus::interface(name = "org.bluez.Device1")]
    impl BusyDevice {
        async fn connect(&self) -> std::result::Result<(), ConnectReply> {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            Err(ConnectReply::InProgress)
        }
    }

    #[zbus::interface(name = "org.bluez.Adapter1")]
    impl BusyAdapter {
        async fn connect_device(&self, _options: Properties) -> std::result::Result<OwnedObjectPath, ConnectReply> {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            Err(ConnectReply::Failed("le-connection-abort-by-remote".into()))
        }
    }

    #[tokio::test]
    #[ignore = "须使用 dbus-run-session 启动隔离测试总线"]
    async fn dbus_connect_preserves_late_bluez_replies_beyond_property_timeout() {
        use crate::ble::backend::ConnectError;
        use std::time::Duration;
        let address = Address([2, 0, 0, 0, 0, 1]);
        let adapter_path = "/org/bluez/hci99";
        let path = path_for_device(adapter_path, address);
        let server = zbus::connection::Builder::session().unwrap()
            .serve_at(path.clone(), BusyDevice).unwrap()
            .serve_at(adapter_path, BusyAdapter).unwrap().build().await.unwrap();
        let connection = zbus::connection::Builder::session().unwrap()
            .method_timeout(Duration::from_millis(20)).build().await.unwrap();
        let bus = Bus(Arc::new(BusInner {
            connection, owner: server.unique_name().unwrap().clone().into(),
            runtime: tokio::runtime::Handle::current(), notification_leases: std::sync::Mutex::default(),
        }));
        let device = Device::new(bus.clone(), path, address);
        let err = tokio::time::timeout(Duration::from_secs(2), device.connect()).await.unwrap().unwrap_err();
        assert_eq!(ConnectError::classify(&err), ConnectError::InProgress);
        let adapter = Adapter {
            bus, path: adapter_path.into(), name: "hci99".into(), discovery: Arc::default(),
        };
        let err = tokio::time::timeout(Duration::from_secs(2), adapter.connect_device(address, AddressType::LePublic))
            .await.unwrap().err().unwrap();
        assert_eq!(ConnectError::classify(&err), ConnectError::RemoteAbort);
    }
}
