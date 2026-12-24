//! BLE 外设标识与连接端点。原生标识只在签发它的驱动实例中可解释。

use super::BleAddress;
use std::fmt;
use uuid::Uuid;

/// BLE 物理地址类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BleAddressKind {
    Public,
    Random,
    #[default]
    Unknown,
}

/// 由签发域与原生字节组成的不透明外设标识，避免上层直接依赖平台句柄或地址格式。
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BlePeripheralId {
    scope: Uuid,
    native_id: Vec<u8>,
}

impl fmt::Debug for BlePeripheralId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BlePeripheralId(<opaque>)")
    }
}

/// BLE 外设连接端点；可使用系统生成的不透明身份，而不一定暴露六字节地址。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BleEndpoint {
    pub peripheral_id: BlePeripheralId,
    pub address: Option<BleAddress>,
    pub address_kind: BleAddressKind,
}

impl fmt::Display for BleEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.address {
            Some(address) => address.fmt(f),
            // 原生设备标识可能包含系统路径，不应写入通用协议日志。
            None => f.write_str("BLE 外设"),
        }
    }
}

/// 每个驱动实例持有独立签发域；跨实例使用同样的原生字节也不会匹配。
/// 此处只约束物理驱动所有权，不提供对端身份认证。
#[derive(Clone)]
pub struct BleEndpointScope(Uuid);

impl Default for BleEndpointScope {
    fn default() -> Self {
        Self(Uuid::new_v4())
    }
}

impl BleEndpointScope {
    /// 在当前签发域内构造带原生标识字节的 `BleEndpoint`。
    pub fn issue(
        &self,
        native_id: impl Into<Vec<u8>>,
        address: Option<BleAddress>,
        address_kind: BleAddressKind,
    ) -> BleEndpoint {
        BleEndpoint {
            peripheral_id: BlePeripheralId {
                scope: self.0,
                native_id: native_id.into(),
            },
            address,
            address_kind,
        }
    }

    /// 仅当端点由当前签发域签发时取回原生标识字节；其他签发域返回 `None`。
    pub fn native_id<'a>(&self, endpoint: &'a BleEndpoint) -> Option<&'a [u8]> {
        (endpoint.peripheral_id.scope == self.0)
            .then_some(endpoint.peripheral_id.native_id.as_slice())
    }

    /// 当前地址型后端使用六字节地址作为原生标识，因此还须确认两者未被混用。
    pub fn address_endpoint(&self, address: BleAddress, kind: BleAddressKind) -> BleEndpoint {
        self.issue(address.0.to_vec(), Some(address), kind)
    }

    /// 解析由当前签发域签发且原生物理字节与 `endpoint.address` 一致的六字节蓝牙地址。
    pub fn resolve_address(&self, endpoint: &BleEndpoint) -> Option<BleAddress> {
        let native: [u8; 6] = self.native_id(endpoint)?.try_into().ok()?;
        let address = BleAddress(native);
        (endpoint.address == Some(address)).then_some(address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peripheral_ids_are_scoped_to_their_driver_and_address() {
        let a = BleEndpointScope::default();
        let b = BleEndpointScope::default();
        let address = BleAddress([2, 0, 0, 0, 0, 1]);
        let mut endpoint = a.address_endpoint(address, BleAddressKind::Random);
        assert_eq!(a.resolve_address(&endpoint), Some(address));
        assert_eq!(b.resolve_address(&endpoint), None);
        assert_ne!(endpoint.peripheral_id, b.address_endpoint(address, BleAddressKind::Random).peripheral_id);
        endpoint.address = Some(BleAddress([2, 0, 0, 0, 0, 2]));
        assert!(a.resolve_address(&endpoint).is_none());
    }

    #[test]
    fn opaque_endpoints_allow_drivers_without_public_address() {
        let scope = BleEndpointScope::default();
        let endpoint = scope.issue(b"fixture-native-id".to_vec(), None, BleAddressKind::Unknown);
        assert_eq!(scope.native_id(&endpoint), Some(b"fixture-native-id".as_slice()));
        assert!(scope.resolve_address(&endpoint).is_none());
    }
}
