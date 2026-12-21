//! GATT 外设服务定义和原始 ATT 请求、通知契约。不解释业务载荷。

use super::{BleEndpoint, BoxFuture, GattNotifier};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// 与 Rust 平台库无关的 128 位 GATT UUID。
pub type GattUuid = u128;

/// 仅在产生它的外设会话内有效的原生连接标识，不是已认证身份。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GattConnectionId(pub String);

/// 绑定单个原生物理连接的上下文，包含每次连接新分配的连接 ID 与观察端点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GattConnectionContext {
    pub id: GattConnectionId,
    pub endpoint: BleEndpoint,
}

/// ATT 特征写入操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GattWriteKind {
    WithResponse,
    WithoutResponse,
    Reliable,
    Unknown,
}

/// 转发给 `GattPeripheralHandler::on_read` 的只读请求上下文。
#[derive(Debug, Clone)]
pub struct GattReadContext {
    /// 原生系统可在注册时缓存允许缓存的只读特征，此时尚无连接。
    pub connection: Option<GattConnectionContext>,
    pub service_uuid: GattUuid,
    pub characteristic_uuid: GattUuid,
    /// 请求读取的起始字节偏移量。
    pub offset: usize,
}

/// 转发给 `GattPeripheralHandler::on_write` 的写入请求上下文。
#[derive(Debug, Clone)]
pub struct GattWriteContext {
    pub connection: GattConnectionContext,
    pub service_uuid: GattUuid,
    pub characteristic_uuid: GattUuid,
    pub kind: GattWriteKind,
    /// 请求写入的起始字节偏移量。
    pub offset: usize,
    /// 绑定当前连接与注册有效期的定向通知句柄。
    pub notifier: GattNotifier,
}

/// GATT 外设处理或通知投递失败的错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GattRequestError {
    NotSupported,
    InvalidOffset,
    Failed,
    Disconnected,
}

impl std::fmt::Display for GattRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotSupported => "GATT 请求不支持",
            Self::InvalidOffset => "GATT 偏移无效",
            Self::Failed => "GATT 请求失败",
            Self::Disconnected => "GATT 连接已断开",
        })
    }
}

impl std::error::Error for GattRequestError {}

/// GATT 外设操作统一结果类型。
pub type GattResult<T> = Result<T, GattRequestError>;

/// 处理原始特征值。驱动只转交物理请求，不能据此认定对端已通过协议认证。
pub trait GattPeripheralHandler: Send + Sync + 'static {
    /// 原生物理连接首次被观察到，不代表对端已通过认证。
    fn on_connected(&self, _ctx: &GattConnectionContext) {}
    /// 原生断开或外设注册失效时触发；同一连接至多调用一次。
    fn on_disconnected(&self, _connection: &GattConnectionId) {}

    /// 响应对端或注册期的特征值读取请求；默认返回 `NotSupported`。
    fn on_read(&self, _ctx: &GattReadContext) -> GattResult<Vec<u8>> {
        Err(GattRequestError::NotSupported)
    }

    /// 响应对端写入请求；默认返回 `NotSupported`。
    fn on_write<'a>(
        &'a self,
        _ctx: &'a GattWriteContext,
        _data: &'a [u8],
    ) -> BoxFuture<'a, GattResult<()>> {
        Box::pin(async { Err(GattRequestError::NotSupported) })
    }
}

/// GATT 特征可读策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GattReadMode {
    #[default]
    None,
    Dynamic,
    /// 值允许在原生服务注册时计算并缓存；不要求各平台一定采用缓存。
    CacheAllowed,
}

/// GATT 特征通知模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GattNotifyMode {
    #[default]
    None,
    /// 由驱动统一维护发送队列与分片发送循环。
    Managed,
    /// 声明可订阅能力，但不由普通通知队列发送。用于保留兼容特征形状。
    Io,
}

/// 平台无关的 GATT 特征定义。
#[derive(Debug, Clone, Copy, Default)]
pub struct GattCharacteristicDefinition {
    pub uuid: GattUuid,
    pub read: GattReadMode,
    pub write: bool,
    pub write_without_response: bool,
    pub notify: GattNotifyMode,
    /// 驱动无法直接查询通知容量时采用的 ATT 值容量（字节）。
    pub notification_capacity_hint: usize,
    /// Managed 通知队列的最小消息条数容量。
    pub notification_queue_capacity: usize,
}

/// 平台无关的 GATT 服务定义及其业务请求处理器。
#[derive(Clone)]
pub struct GattServiceDefinition {
    pub uuid: GattUuid,
    pub primary: bool,
    /// 是否由原生服务提供者声明为可连接广播服务；整份配置中至多允许一个服务为 `true`。
    pub advertise_connectable: bool,
    pub characteristics: Vec<GattCharacteristicDefinition>,
    pub handler: Arc<dyn GattPeripheralHandler>,
}

/// 启动 GATT 外设角色时提交的服务集合配置。
#[derive(Default)]
pub struct GattServiceConfig {
    pub services: Vec<GattServiceDefinition>,
}

impl GattServiceConfig {
    /// 校验服务 UUID 唯一性、特征 UUID 唯一性、非空操作声明以及可连接广播服务至多一个的约束。
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut services = HashSet::new();
        let mut advertised = 0;
        for service in &self.services {
            anyhow::ensure!(services.insert(service.uuid), "重复的 GATT 服务 UUID");
            advertised += usize::from(service.advertise_connectable);
            let mut characteristics = HashSet::new();
            for ch in &service.characteristics {
                anyhow::ensure!(characteristics.insert(ch.uuid), "重复的 GATT 特征 UUID");
                anyhow::ensure!(
                    ch.read != GattReadMode::None || ch.write || ch.write_without_response
                        || ch.notify != GattNotifyMode::None,
                    "GATT 特征没有声明任何操作"
                );
            }
        }
        anyhow::ensure!(advertised <= 1, "只能声明一个可连接广播的服务");
        Ok(())
    }
}


/// 通知接收范围必须明确；不支持单客户端寻址的平台不得将定向请求静默改为广播。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GattNotificationTarget {
    AllSubscribers,
    Connection(GattConnectionId),
}

/// 载荷编码在 Core 或业务中完成，驱动只提供可用 ATT 容量及一次通知队列的序号。
pub type GattNotificationFrames = Arc<dyn Fn(usize, u16) -> Vec<Vec<u8>> + Send + Sync>;

/// 单次待发送的 GATT 通知请求描述。
#[derive(Clone)]
pub struct GattNotification {
    pub service_uuid: GattUuid,
    pub characteristic_uuid: GattUuid,
    pub target: GattNotificationTarget,
    /// 是否在本次编码前将对应特征/目标的通知分片序号重置为 0。
    pub reset_sequence: bool,
    pub frames: GattNotificationFrames,
    /// 无平台送达反馈时使用的分片间节流；已同步等待原生发送完成的驱动无需该延时。
    pub inter_fragment_delay: Duration,
    /// 整批帧发送完成后的附加延时（无延时时设为 `Duration::ZERO`）。
    pub after_batch_delay: Duration,
}

/// 原生外设会话的通知入口。旧会话停止后必须拒绝新通知。
pub trait GattPeripheralNotifier: Send + Sync {
    /// 返回当前平台驱动是否支持 `GattNotificationTarget::Connection` 单连接定向通知。
    fn supports_connection_target(&self) -> bool;
    /// 查询指定连接 ID 在当前外设会话内是否仍处于活跃状态。
    fn connection_active(&self, connection: &GattConnectionId) -> bool;
    /// 将通知批次入队至原生通知发送循环；会话失效、目标断开或队列满时返回对应错误。
    fn queue_notifications(&self, notifications: Vec<GattNotification>) -> GattResult<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::{BleEndpointScope, BleAddressKind, GattPeripheralLifetime};
    struct PendingWriter;
    impl GattPeripheralHandler for PendingWriter {
        fn on_write<'a>(
            &'a self,
            _: &'a GattWriteContext,
            _: &'a [u8],
        ) -> BoxFuture<'a, GattResult<()>> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn stopping_registration_cancels_pending_and_late_writes() {
        let lifetime = GattPeripheralLifetime::default();
        let endpoint = BleEndpointScope::default().issue(b"fixture".to_vec(), None, BleAddressKind::Unknown);
        let handler = Arc::new(PendingWriter);
        let (connection, _) = lifetime.observe_connection(endpoint, handler.clone()).unwrap();
        let ctx = GattWriteContext {
            notifier: lifetime.notifier(&connection.id),
            connection,
            service_uuid: 1,
            characteristic_uuid: 2,
            kind: GattWriteKind::WithResponse,
            offset: 0,
        };
        let mut write = Box::pin(lifetime.write(handler.as_ref(), &ctx, &[1]));
        tokio::select! {
            _ = &mut write => panic!("写入应尚未完成"),
            _ = std::future::ready(()) => {}
        }
        lifetime.invalidate();
        assert_eq!(write.await, Err(GattRequestError::Disconnected));
        assert_eq!(lifetime.write(handler.as_ref(), &ctx, &[2]).await, Err(GattRequestError::Disconnected));
        assert!(GattPeripheralLifetime::default().is_active());
    }

    #[test]
    fn duplicate_characteristics_are_rejected_before_registration() {
        let config = GattServiceConfig {
            services: vec![GattServiceDefinition {
                uuid: 1, primary: true, advertise_connectable: true,
                characteristics: vec![GattCharacteristicDefinition { uuid: 2, write: true, ..Default::default() }; 2],
                handler: Arc::new(PendingWriter),
            }],
        };
        assert!(config.validate().is_err());
    }
}
