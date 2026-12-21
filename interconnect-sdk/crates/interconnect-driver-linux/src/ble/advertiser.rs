//! BlueZ 原生广播注册与回退。

use super::backend::{Advertisement, AdvertisementBackend, Registration, release_registration};
use anyhow::{Context, Result};
use interconnect_core::driver_api::{BleAdvConfig, BleAdvertiseSession, BoxFuture};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tracing::{info, warn};

/// BlueZ 原生 BLE 广播句柄及当前扩展广播支持状态。
pub struct BleAdvertiser {
    handle: Option<Box<dyn Registration>>,
    extended_supported: bool,
}

impl BleAdvertiser {
    fn build_advertisement(payload_builder: &BleAdvConfig) -> (Advertisement, bool) {
        let mut advertisement = Self::build_legacy_adv(payload_builder);
        if let Some((uuid, bytes)) = &payload_builder.extended_service_data {
            advertisement.service_uuids = BTreeSet::from([*uuid]);
            advertisement.service_data.insert(*uuid, bytes.clone());
            advertisement.manufacturer_data.clear();
            advertisement.local_name = None;
            (advertisement, true)
        } else {
            (advertisement, false)
        }
    }

    /// legacy 形式保留调用者提供的服务 UUID、厂商数据和本地名。
    fn build_legacy_adv(payload_builder: &BleAdvConfig) -> Advertisement {
        let mut service_uuids = BTreeSet::new();
        service_uuids.insert(payload_builder.legacy_service_uuid);
        let mut manufacturer_data = BTreeMap::new();
        manufacturer_data.insert(
            payload_builder.manufacturer_id,
            payload_builder.manufacturer_data.clone(),
        );
        Advertisement {
            service_uuids,
            service_data: BTreeMap::new(),
            manufacturer_data,
            discoverable: Some(true),
            local_name: payload_builder.local_name.clone(),
            timeout: Some(Duration::from_secs(0)), // 0 表示持续注册。
            min_interval: Some(Duration::from_millis(40)),
            max_interval: Some(Duration::from_millis(100)),
        }
    }

    /// 注册系统广告并保存本次实际成功的扩展能力。
    pub async fn start(
        adapter: &dyn AdvertisementBackend,
        payload_builder: &BleAdvConfig,
    ) -> Result<Self> {
        let (adv, is_extended) = Self::build_advertisement(payload_builder);
        info!("Registering BLE Advertisement with BlueZ (extended={is_extended})");
        match adapter.register_broadcast(adv).await {
            Ok(handle) => Ok(Self {
                handle: Some(handle),
                extended_supported: is_extended,
            }),
            Err(err) if is_extended => {
                // 扩展注册失败时，仍按调用者提供的 legacy 形式广播。
                warn!(?err, "扩展广播注册失败，回退到 legacy 广播");
                let legacy = Self::build_legacy_adv(payload_builder);
                let handle = adapter
                    .register_broadcast(legacy)
                    .await
                    .context("Failed to register legacy BLE advertisement with BlueZ")?;
                Ok(Self {
                    handle: Some(handle),
                    extended_supported: false,
                })
            }
            Err(err) => Err(err).context("Failed to register BLE advertisement with BlueZ"),
        }
    }

    /// 返回本次注册是否实际启用了扩展广播。
    pub fn extended_supported(&self) -> bool {
        self.extended_supported
    }

    /// 主动注销 BlueZ 广播句柄并短暂等待底层释放。
    pub async fn stop(&mut self) {
        self.extended_supported = false;
        if self.handle.is_some() {
            info!("Unregistering Xiaomi BLE Advertisement");
            release_registration(&mut self.handle).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    /// 更新广播时与首次注册一致：扩展广播不可用时回退至 legacy，保持设备可发现。
    pub async fn update(
        &mut self,
        adapter: &dyn AdvertisementBackend,
        payload_builder: &BleAdvConfig,
    ) -> Result<()> {
        self.stop().await;

        let (adv, is_extended) = Self::build_advertisement(payload_builder);

        let mut last_err = None;
        for attempt in 0..4 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
            }
            info!("Registering Xiaomi BLE Advertisement with BlueZ (extended={is_extended})");
            match adapter.register_broadcast(adv.clone()).await {
                Ok(h) => {
                    self.handle = Some(h);
                    self.extended_supported = is_extended;
                    return Ok(());
                }
                Err(err) => {
                    warn!(
                        attempt,
                        ?err,
                        "Failed to register BLE advertisement, retrying..."
                    );
                    last_err = Some(err);
                }
            }
        }
        if is_extended {
            warn!("扩展广播刷新失败，回退到 legacy 广播");
            let legacy = Self::build_legacy_adv(payload_builder);
            let handle = adapter
                .register_broadcast(legacy)
                .await
                .context("刷新 legacy BLE 广播失败")?;
            self.handle = Some(handle);
            self.extended_supported = false;
            return Ok(());
        }
        Err(last_err
            .map(Into::into)
            .unwrap_or_else(|| anyhow::anyhow!("Failed to register BLE advertisement")))
    }
}

impl Drop for BleAdvertiser {
    fn drop(&mut self) {
        if self.handle.is_some() {
            warn!("BleAdvertiser dropped without explicit stop");
        }
    }
}
/// 实现 [`BleAdvertiseSession`] 契约的 BlueZ 广播会话包装器。
pub struct AdvertiseSession {
    pub adapter: std::sync::Arc<dyn AdvertisementBackend>,
    pub advertiser: BleAdvertiser,
}
impl BleAdvertiseSession for AdvertiseSession {
    fn extended_supported(&self) -> bool {
        self.advertiser.extended_supported()
    }
    fn update(&mut self, config: BleAdvConfig) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.advertiser.update(self.adapter.as_ref(), &config).await })
    }
    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(self.advertiser.stop())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use uuid::Uuid;

    struct TestRegistration(Arc<AtomicUsize>);

    impl Registration for TestRegistration {
        fn unregister(self: Box<Self>) -> BoxFuture<'static, ()> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::Relaxed);
            })
        }
    }

    struct TestBackend {
        reject_extended: bool,
        requests: Mutex<Vec<Advertisement>>,
        released: Arc<AtomicUsize>,
    }

    impl AdvertisementBackend for TestBackend {
        fn register_broadcast(
            &self,
            advertisement: Advertisement,
        ) -> BoxFuture<'_, Result<Box<dyn Registration>>> {
            Box::pin(async move {
                let extended = !advertisement.service_data.is_empty();
                self.requests.lock().unwrap().push(advertisement);
                anyhow::ensure!(
                    !(self.reject_extended && extended),
                    "测试后端不支持扩展广播"
                );
                Ok(Box::new(TestRegistration(self.released.clone())) as Box<dyn Registration>)
            })
        }
    }

    #[tokio::test]
    async fn extended_registration_failure_uses_legacy_payload_and_releases_lease() {
        let backend = TestBackend {
            reject_extended: true,
            requests: Mutex::new(Vec::new()),
            released: Arc::new(AtomicUsize::new(0)),
        };
        let config = BleAdvConfig {
            manufacturer_id: 0xffff,
            manufacturer_data: vec![1, 2],
            legacy_service_uuid: Uuid::from_u128(0x123456789abc4def8000000000000001),
            extended_service_data: Some((
                Uuid::from_u128(0x123456789abc4def8000000000000002),
                vec![3, 4, 5],
            )),
            local_name: Some("example".into()),
        };
        let mut advertiser = BleAdvertiser::start(&backend, &config).await.unwrap();
        assert!(!advertiser.extended_supported());
        {
            let requests = backend.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let (uuid, data) = config.extended_service_data.as_ref().unwrap();
            assert_eq!(requests[0].service_uuids, BTreeSet::from([*uuid]));
            assert_eq!(&requests[0].service_data[uuid], data);
            assert!(requests[0].manufacturer_data.is_empty());
            assert!(requests[0].local_name.is_none());
            assert_eq!(
                requests[1].service_uuids,
                BTreeSet::from([config.legacy_service_uuid])
            );
            assert_eq!(
                requests[1].manufacturer_data[&config.manufacturer_id],
                config.manufacturer_data
            );
            assert!(requests[1].service_data.is_empty());
            assert_eq!(requests[1].local_name, config.local_name);
            assert_eq!(requests[0].timeout, requests[1].timeout);
            assert_eq!(requests[0].min_interval, requests[1].min_interval);
            assert_eq!(requests[0].max_interval, requests[1].max_interval);
        }
        advertiser.stop().await;
        advertiser.stop().await;
        assert_eq!(backend.released.load(Ordering::Relaxed), 1);
    }
}
