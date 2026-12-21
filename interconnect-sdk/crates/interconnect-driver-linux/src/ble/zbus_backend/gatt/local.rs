//! 本地 GATT 对象注册、ATT 回调及通知方式。BlueZ 才是原生订阅和连接状态的权威来源。

use super::*;
use interconnect_core::driver_api::BoxFuture;
use std::{
    pin::Pin,
    sync::Mutex,
    task::{Context as TaskContext, Poll},
};
use tokio::sync::{mpsc, watch};
use tokio_stream::{wrappers::ReceiverStream, Stream};
use uuid::Uuid;
use zbus::{
    fdo::{self, ObjectManager},
    message::Header,
    zvariant::Value,
};

#[cfg(test)]
mod tests;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
pub(in super::super::super) enum ReqError {
    NotSupported,
    InvalidOffset,
    Failed,
    #[zbus(error)]
    ZBus(zbus::Error),
}

type ReqResult<T> = std::result::Result<T, ReqError>;

pub(in super::super::super) struct CharacteristicReadRequest {
    pub device_address: Address,
    pub offset: u16,
}
pub(in super::super::super) struct CharacteristicWriteRequest {
    pub device_address: Address,
    pub offset: u16,
    pub op_type: WriteOp,
}

pub(in super::super::super) struct CharacteristicRead {
    pub read: bool,
    pub fun: Box<
        dyn Fn(CharacteristicReadRequest) -> BoxFuture<'static, ReqResult<Vec<u8>>> + Send + Sync,
    >,
}
impl Default for CharacteristicRead {
    fn default() -> Self {
        Self {
            read: false,
            fun: Box::new(|_| Box::pin(async { Err(ReqError::NotSupported) })),
        }
    }
}

pub(in super::super::super) enum CharacteristicWriteMethod {
    Fun(
        Box<
            dyn Fn(Vec<u8>, CharacteristicWriteRequest) -> BoxFuture<'static, ReqResult<()>>
                + Send
                + Sync,
        >,
    ),
}
impl Default for CharacteristicWriteMethod {
    fn default() -> Self {
        Self::Fun(Box::new(|_, _| {
            Box::pin(async { Err(ReqError::NotSupported) })
        }))
    }
}

#[derive(Default)]
pub(in super::super::super) struct CharacteristicWrite {
    pub write: bool,
    pub write_without_response: bool,
    pub method: CharacteristicWriteMethod,
}

pub(in super::super::super) enum CharacteristicNotifyMethod {
    Fun(Box<dyn Fn(CharacteristicNotifier) -> BoxFuture<'static, ()> + Send + Sync>),
    Io,
}
impl Default for CharacteristicNotifyMethod {
    fn default() -> Self {
        Self::Fun(Box::new(|_| Box::pin(async {})))
    }
}

#[derive(Default)]
pub(in super::super::super) struct CharacteristicNotify {
    pub notify: bool,
    pub method: CharacteristicNotifyMethod,
}

#[derive(Default)]
pub(in super::super::super) struct Characteristic {
    pub uuid: Uuid,
    pub read: Option<CharacteristicRead>,
    pub write: Option<CharacteristicWrite>,
    pub notify: Option<CharacteristicNotify>,
    pub control_handle: CharacteristicControlHandle,
}

#[derive(Default)]
pub(in super::super::super) struct Service {
    pub uuid: Uuid,
    pub primary: bool,
    pub characteristics: Vec<Characteristic>,
}

#[derive(Default)]
pub(in super::super::super) struct Application {
    pub services: Vec<Service>,
}

pub(in super::super::super) enum CharacteristicControlEvent {
    Notify(CharacteristicWriter),
}

pub(in super::super::super) struct CharacteristicControl(
    ReceiverStream<CharacteristicControlEvent>,
);
impl Stream for CharacteristicControl {
    type Item = CharacteristicControlEvent;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.0).poll_next(cx)
    }
}

pub(in super::super::super) struct CharacteristicControlHandle(
    mpsc::Sender<CharacteristicControlEvent>,
);
impl Default for CharacteristicControlHandle {
    fn default() -> Self {
        Self(mpsc::channel(1).0)
    }
}

pub(in super::super::super) fn characteristic_control(
) -> (CharacteristicControl, CharacteristicControlHandle) {
    let (tx, rx) = mpsc::channel(1);
    (
        CharacteristicControl(ReceiverStream::new(rx)),
        CharacteristicControlHandle(tx),
    )
}

pub(in super::super::super) struct CharacteristicNotifier {
    connection: Connection,
    owner: OwnedUniqueName,
    path: String,
    stop: watch::Receiver<()>,
}
impl CharacteristicNotifier {
    pub async fn stopped(&mut self) {
        let _ = self.stop.changed().await;
    }
    pub async fn notify(&mut self, bytes: Vec<u8>) -> Result<()> {
        anyhow::ensure!(self.stop.has_changed().is_ok(), "通知订阅已停止");
        let changed = HashMap::from([("Value", Value::from(bytes))]);
        self.connection
            .emit_signal(
                Some(self.owner.clone()),
                self.path.as_str(),
                PROPERTIES,
                "PropertiesChanged",
                &(CHARACTERISTIC, changed, Vec::<String>::new()),
            )
            .await?;
        Ok(())
    }
}

struct LocalService {
    uuid: Uuid,
    primary: bool,
    handle: u16,
}
#[zbus::interface(name = "org.bluez.GattService1")]
impl LocalService {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        self.uuid.to_string()
    }
    #[zbus(property)]
    fn primary(&self) -> bool {
        self.primary
    }
    #[zbus(property)]
    fn includes(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }
    #[zbus(property)]
    fn handle(&self) -> u16 {
        self.handle
    }
    #[zbus(property)]
    fn set_handle(&mut self, value: u16) {
        self.handle = value;
    }
}

struct LocalCharacteristic {
    owner: OwnedUniqueName,
    adapter: String,
    service: OwnedObjectPath,
    characteristic: Characteristic,
    handle: u16,
    notification_stop: Mutex<Option<watch::Sender<()>>>,
}

impl LocalCharacteristic {
    fn request_device(&self, options: &Properties) -> ReqResult<Address> {
        let path = options
            .get("device")
            .and_then(|value| <&zbus::zvariant::ObjectPath<'_>>::try_from(value).ok())
            .ok_or(ReqError::Failed)?;
        device_address(&self.adapter, path.as_str()).map_err(|_| ReqError::Failed)
    }
    fn check_sender(&self, header: &Header<'_>) -> ReqResult<()> {
        check_sender(&self.owner, header).map_err(|_| ReqError::Failed)
    }
}

#[zbus::interface(name = "org.bluez.GattCharacteristic1")]
impl LocalCharacteristic {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        self.characteristic.uuid.to_string()
    }
    #[zbus(property)]
    fn service(&self) -> OwnedObjectPath {
        self.service.clone()
    }
    #[zbus(property)]
    fn handle(&self) -> u16 {
        self.handle
    }
    #[zbus(property)]
    fn set_handle(&mut self, value: u16) {
        self.handle = value;
    }
    #[zbus(property)]
    fn flags(&self) -> Vec<String> {
        let mut flags = Vec::new();
        if self
            .characteristic
            .read
            .as_ref()
            .is_some_and(|read| read.read)
        {
            flags.push("read".into());
        }
        if let Some(write) = &self.characteristic.write {
            if write.write {
                flags.push("write".into());
            }
            if write.write_without_response {
                flags.push("write-without-response".into());
            }
        }
        if self
            .characteristic
            .notify
            .as_ref()
            .is_some_and(|notify| notify.notify)
        {
            flags.push("notify".into());
        }
        flags
    }
    #[zbus(property)]
    fn notify_acquired(&self) -> fdo::Result<bool> {
        // 只有 Io 特征暴露 NotifyAcquired；BlueZ 根据该属性是否存在选择 AcquireNotify。
        if self
            .characteristic
            .notify
            .as_ref()
            .is_some_and(|notify| matches!(notify.method, CharacteristicNotifyMethod::Io))
        {
            Ok(false)
        } else {
            Err(fdo::Error::UnknownProperty("未启用 AcquireNotify".into()))
        }
    }
    async fn read_value(
        &self,
        options: Properties,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<Vec<u8>, ReqError> {
        self.check_sender(&header)?;
        let read = self
            .characteristic
            .read
            .as_ref()
            .ok_or(ReqError::NotSupported)?;
        let device_address = self.request_device(&options)?;
        let offset = options
            .get("offset")
            .and_then(|value| u16::try_from(value).ok())
            .unwrap_or_default();
        (read.fun)(CharacteristicReadRequest {
            device_address,
            offset,
        })
        .await
    }
    async fn write_value(
        &self,
        value: Vec<u8>,
        options: Properties,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), ReqError> {
        self.check_sender(&header)?;
        let write = self
            .characteristic
            .write
            .as_ref()
            .ok_or(ReqError::NotSupported)?;
        let device_address = self.request_device(&options)?;
        let offset = options
            .get("offset")
            .and_then(|value| u16::try_from(value).ok())
            .unwrap_or_default();
        let op_type = match options.get("type") {
            Some(value) => <&str>::try_from(value)
                .ok()
                .and_then(WriteOp::parse)
                .ok_or(ReqError::NotSupported)?,
            None => WriteOp::default(),
        };
        let CharacteristicWriteMethod::Fun(fun) = &write.method;
        fun(
            value,
            CharacteristicWriteRequest {
                device_address,
                offset,
                op_type,
            },
        )
        .await
    }
    async fn start_notify(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<(), ReqError> {
        self.check_sender(&header)?;
        let Some(CharacteristicNotify {
            method: CharacteristicNotifyMethod::Fun(fun),
            ..
        }) = &self.characteristic.notify
        else {
            return Err(ReqError::NotSupported);
        };
        let mut slot = self.notification_stop.lock().unwrap();
        if slot.as_ref().is_some_and(|stop| !stop.is_closed()) {
            return Ok(());
        }
        let (stop, receiver) = watch::channel(());
        let path = header.path().ok_or(ReqError::Failed)?.to_string();
        let future = fun(CharacteristicNotifier {
            connection: connection.clone(),
            owner: self.owner.clone(),
            path,
            stop: receiver,
        });
        *slot = Some(stop);
        tokio::spawn(future);
        Ok(())
    }
    async fn stop_notify(&self, #[zbus(header)] header: Header<'_>) -> Result<(), ReqError> {
        self.check_sender(&header)?;
        if !matches!(
            self.characteristic
                .notify
                .as_ref()
                .map(|notify| &notify.method),
            Some(CharacteristicNotifyMethod::Fun(_))
        ) {
            return Err(ReqError::NotSupported);
        }
        self.notification_stop.lock().unwrap().take();
        Ok(())
    }
    #[zbus(out_args("fd", "mtu"))]
    async fn acquire_notify(
        &self,
        options: Properties,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(zbus::zvariant::OwnedFd, u16), ReqError> {
        self.check_sender(&header)?;
        if !matches!(
            self.characteristic
                .notify
                .as_ref()
                .map(|notify| &notify.method),
            Some(CharacteristicNotifyMethod::Io)
        ) {
            return Err(ReqError::NotSupported);
        }
        let address = self.request_device(&options)?;
        let mtu = options
            .get("mtu")
            .and_then(|value| u16::try_from(value).ok())
            .ok_or(ReqError::Failed)?;
        let (fd, writer) = notification_socket(address, mtu).map_err(|_| ReqError::Failed)?;
        self.characteristic
            .control_handle
            .0
            .send(CharacteristicControlEvent::Notify(writer))
            .await
            .map_err(|_| ReqError::Failed)?;
        Ok((fd, mtu))
    }
}

struct ApplicationRegistration {
    bus: Bus,
    adapter: String,
    root: String,
    characteristics: Vec<String>,
    services: Vec<String>,
    registered: bool,
}
impl ApplicationRegistration {
    async fn unregister(self) {
        if self.registered {
            if let Ok(manager) = self
                .bus
                .proxy(&self.adapter, "org.bluez.GattManager1")
                .await
            {
                if let Ok(root) = OwnedObjectPath::try_from(self.root.clone()) {
                    let _ = manager
                        .call::<_, _, ()>("UnregisterApplication", &(root,))
                        .await;
                }
            }
        }
        let server = self.bus.connection().object_server();
        for path in self.characteristics {
            let _ = server.remove::<LocalCharacteristic, _>(path.as_str()).await;
        }
        for path in self.services {
            let _ = server.remove::<LocalService, _>(path.as_str()).await;
        }
        let _ = server.remove::<ObjectManager, _>(self.root.as_str()).await;
    }
}

pub(in super::super::super) struct ApplicationHandle(Option<ApplicationRegistration>);
impl ApplicationHandle {
    pub async fn unregister(mut self) {
        if let Some(registration) = self.0.take() {
            registration.unregister().await;
        }
    }
}
impl Drop for ApplicationHandle {
    fn drop(&mut self) {
        if let Some(registration) = self.0.take() {
            let runtime = registration.bus.0.runtime.clone();
            runtime.spawn(registration.unregister());
        }
    }
}

impl Adapter {
    pub async fn serve_gatt_application(
        &self,
        application: Application,
    ) -> Result<ApplicationHandle> {
        let root = format!("/org/interconnect/gatt/{}", Uuid::new_v4().simple());
        let mut handle = ApplicationHandle(Some(ApplicationRegistration {
            bus: self.bus.clone(),
            adapter: self.path.clone(),
            root: root.clone(),
            characteristics: Vec::new(),
            services: Vec::new(),
            registered: false,
        }));
        let result: Result<()> = async {
            let registration = handle.0.as_mut().expect("注册租约尚未转移");
            let server = self.bus.connection().object_server();
            server.at(root.as_str(), ObjectManager).await?;
            for (index, service) in application.services.into_iter().enumerate() {
                let path = format!("{root}/service{index}");
                let service_path = OwnedObjectPath::try_from(path.clone())?;
                server
                    .at(
                        path.as_str(),
                        LocalService {
                            uuid: service.uuid,
                            primary: service.primary,
                            handle: 0,
                        },
                    )
                    .await?;
                registration.services.push(path.clone());
                for (index, characteristic) in service.characteristics.into_iter().enumerate() {
                    let ch_path = format!("{path}/char{index}");
                    server
                        .at(
                            ch_path.as_str(),
                            LocalCharacteristic {
                                owner: self.bus.0.owner.clone(),
                                adapter: self.path.clone(),
                                service: service_path.clone(),
                                characteristic,
                                handle: 0,
                                notification_stop: Mutex::new(None),
                            },
                        )
                        .await?;
                    registration.characteristics.push(ch_path);
                }
            }
            let manager = self.bus.proxy(&self.path, "org.bluez.GattManager1").await?;
            // 调用超时不代表 BlueZ 未完成注册；失败或取消时同样尝试撤销。
            registration.registered = true;
            manager
                .call::<_, _, ()>(
                    "RegisterApplication",
                    &(
                        OwnedObjectPath::try_from(root)?,
                        HashMap::<String, Value<'_>>::new(),
                    ),
                )
                .await?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            handle.unregister().await;
            return Err(error);
        }
        Ok(handle)
    }
}
