//! 运行时以业务归属选择引擎。身份实例独立持有密钥、路由和端口，业务对象及历史由宿主共享。
//! 自定义方案与旧的附加收件开关互斥。副实例缺失时保留分配，禁止向主身份回退。

mod admission;
mod instance;
mod plans;

use super::Runtime;
use crate::host::device_profile::{Business, DeviceMode, IdentityPlan};
use crate::host::lock_policy::LatchMutex;
use interconnect_core::sdk::{host_adapter::HostAdapter, InterconnectEngine, PeerIdentity, ShortDeviceId};
use std::sync::Arc;
pub(super) use admission::filter_advertisement;

/// 只有设置层限制可选的身份数量。路由按身份查找，不依赖实例的启动顺序。
#[derive(Default)]
pub(super) struct IdentityManager {
    instances: LatchMutex<Vec<instance::Instance>>,
}

impl Runtime {
    pub(crate) fn identity_plan(&self) -> IdentityPlan {
        self.sdk_host.assignment().unwrap_or_default()
    }

    pub(crate) fn business_mode(&self, business: Business) -> Option<DeviceMode> {
        let (primary, plan) = self.sdk_host.routing();
        plan.unwrap_or_default().owner(primary, business)
    }

    pub(crate) fn owns_business(&self, business: Business) -> bool {
        let (primary, plan) = self.sdk_host.routing();
        plan.unwrap_or_default().owner(primary, business) == Some(primary)
    }

    /// 仅返回已配置的目标。主引擎在未启动时也可读快照，线路准入仍由 SDK 代次复核。
    pub(crate) fn business_engine(&self, business: Business) -> Option<Arc<InterconnectEngine>> {
        let (primary, plan) = self.sdk_host.routing();
        let mode = plan.unwrap_or_default().owner(primary, business)?;
        if mode == primary {
            Some(self.engine.clone())
        } else {
            self.identities.engine(mode)
        }
    }

    pub(crate) fn resolve_business_identity(&self, business: Business, target: &str) -> Option<PeerIdentity> {
        let engine = self.business_engine(business)?;
        if Arc::ptr_eq(&engine, &self.engine) {
            return self.resolve_sdk_identity(target);
        }
        let routes = engine.routing_handle()?;
        if let Some(peer) = routes.resolve_peer(target) {
            return Some(peer);
        }
        // 发现别名在两个引擎中可能不同。只有两边都已认证同一张对端证书时才借用别名。
        let main = self.resolve_sdk_identity(target)?;
        let peer = routes.resolve_peer(&main.short_id.to_string())?;
        (peer.cert_did == main.cert_did).then_some(peer)
    }

    pub(crate) fn resolve_business_peer(&self, business: Business, target: &str) -> Option<ShortDeviceId> {
        self.resolve_business_identity(business, target).map(|peer| peer.short_id)
    }

    pub(super) fn secondary_engine(&self) -> Option<Arc<InterconnectEngine>> {
        self.identities.engine(self.identity_plan().secondary?)
    }

    pub(super) fn is_local_identity(&self, id: &str) -> bool {
        self.lan_receiver.is_local(id)
            || ShortDeviceId::from_hex(id).is_some_and(|key| self.sdk_host.known_local_id(key))
    }
}
