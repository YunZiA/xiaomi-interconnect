//! 原生 GATT 外设注册模型；业务回调只接收中立地址、偏移和写入种类。

use super::{Registration, remote::EventStream};
use anyhow::Result;
use interconnect_core::driver_api::{BleAddress, BoxFuture, GattResult, GattWriteKind};
use uuid::Uuid;

pub(in super::super) trait LocalGattBackend: Send + Sync {
    fn register_application(
        &self,
        services: Vec<LocalService>,
    ) -> BoxFuture<'_, Result<Box<dyn Registration>>>;
}

pub(in super::super) struct LocalService {
    pub uuid: Uuid,
    pub primary: bool,
    pub characteristics: Vec<LocalCharacteristic>,
}

pub(in super::super) struct LocalCharacteristic {
    pub uuid: Uuid,
    pub read: Option<ReadHandler>,
    pub write: Option<LocalWrite>,
    pub notify: Option<LocalNotify>,
}

pub(in super::super) type ReadHandler =
    Box<dyn Fn(BleAddress, usize) -> BoxFuture<'static, GattResult<Vec<u8>>> + Send + Sync>;

pub(in super::super) struct LocalWrite {
    pub with_response: bool,
    pub without_response: bool,
    pub handler: Box<
        dyn Fn(Vec<u8>, BleAddress, usize, GattWriteKind) -> BoxFuture<'static, GattResult<()>>
            + Send
            + Sync,
    >,
}

pub(in super::super) enum LocalNotify {
    Managed(Box<dyn Fn(Box<dyn NotificationSink>) -> BoxFuture<'static, ()> + Send + Sync>),
    Io(
        Box<
            dyn FnOnce(EventStream<'static, Box<dyn NotificationWriter>>) -> BoxFuture<'static, ()>
                + Send,
        >,
    ),
}

pub(in super::super) trait NotificationSink: Send {
    fn stopped(&mut self) -> BoxFuture<'_, ()>;
    fn notify(&mut self, value: Vec<u8>) -> BoxFuture<'_, Result<()>>;
}

pub(in super::super) trait NotificationWriter: Send + Sync {
    fn device_address(&self) -> BleAddress;
    /// 返回底层已协商、已扣除后端余量的可写容量。
    fn mtu(&self) -> usize;
    fn closed(&self) -> BoxFuture<'_, std::io::Result<()>>;
    fn send<'a>(&'a self, value: &'a [u8]) -> BoxFuture<'a, std::io::Result<()>>;
}

/// Native application 及由其注册产生的控制流任务共同销毁。
pub(super) struct ApplicationRegistration {
    pub handle: Box<dyn Registration>,
    pub workers: tokio::task::JoinSet<()>,
}

impl Registration for ApplicationRegistration {
    fn unregister(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let Self {
                handle,
                mut workers,
            } = *self;
            handle.unregister().await;
            workers.shutdown().await;
        })
    }
}
