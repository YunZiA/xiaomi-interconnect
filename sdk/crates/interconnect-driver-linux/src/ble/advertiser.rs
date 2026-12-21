//! BlueZ 原生广播注册与回退。

use anyhow::{Context, Result};
use bluer::{Adapter, adv::{Advertisement, AdvertisementHandle, Type}};
use interconnect_core::driver_api::{BleAdvConfig, BleAdvertiseSession, BoxFuture, ble_constants::*};
use std::{collections::{BTreeMap, BTreeSet}, time::Duration};
use tracing::{info, warn};

/// BlueZ 原生 BLE 广播句柄及当前扩展广播支持状态。
pub struct BleAdvertiser {
    handle: Option<AdvertisementHandle>,
    extended_supported: bool,
}

impl BleAdvertiser {
    fn build_xiaomi_adv(payload_builder: &BleAdvConfig) -> (Advertisement, bool) {
        let is_extended = payload_builder.fcc0_service_data.is_some();
        let mut service_uuids = BTreeSet::new();
        if !is_extended {
            service_uuids.insert(XIAOMI_BLE_SERVICE_UUID);
        } else {
            service_uuids.insert(XIAOMI_BLE_SERVICE_UUID_FCC0);
        }

        let mut service_data = BTreeMap::new();
        if let Some(fcc0) = &payload_builder.fcc0_service_data {
            service_data.insert(XIAOMI_BLE_SERVICE_UUID_FCC0, fcc0.clone());
        }
        let mut manufacturer_data = BTreeMap::new();
        if !is_extended {
            let payload = payload_builder.manufacturer_data.clone();
            manufacturer_data.insert(XIAOMI_MANUFACTURER_ID, payload);
        }

        let secondary_channel = None;

        let adv = Advertisement {
            advertisement_type: Type::Peripheral,
            service_uuids,
            service_data,
            manufacturer_data,
            discoverable: Some(true),
            local_name: if !is_extended {
                payload_builder.local_name.clone()
            } else {
                None
            },
            timeout: Some(Duration::from_secs(0)), // 0 表示持续注册。
            min_interval: Some(Duration::from_millis(40)),
            max_interval: Some(Duration::from_millis(100)),
            secondary_channel,
            ..Default::default()
        };

        (adv, is_extended)
    }

    /// Linux legacy 广播：0xFDAA 服务 UUID + 0x038F 厂商数据 + 本地名，31 字节以内。
    fn build_legacy_adv(payload_builder: &BleAdvConfig) -> Advertisement {
        let mut service_uuids = BTreeSet::new();
        service_uuids.insert(XIAOMI_BLE_SERVICE_UUID);
        let mut manufacturer_data = BTreeMap::new();
        manufacturer_data.insert(XIAOMI_MANUFACTURER_ID, payload_builder.manufacturer_data.clone());
        Advertisement {
            advertisement_type: Type::Peripheral,
            service_uuids,
            service_data: BTreeMap::new(),
            manufacturer_data,
            discoverable: Some(true),
            local_name: payload_builder.local_name.clone(),
            timeout: Some(Duration::from_secs(0)),
            min_interval: Some(Duration::from_millis(40)),
            max_interval: Some(Duration::from_millis(100)),
            secondary_channel: None,
            ..Default::default()
        }
    }

    /// 注册系统广告并保存本次实际成功的扩展能力。
    pub async fn start(
        adapter: &Adapter,
        payload_builder: &BleAdvConfig,
    ) -> Result<Self> {
        let (adv, is_extended) = Self::build_xiaomi_adv(payload_builder);
        info!("Registering Xiaomi BLE Advertisement with BlueZ (extended={is_extended})");
        match adapter.advertise(adv).await {
            Ok(handle) => {
                Ok(Self {
                    handle: Some(handle), extended_supported: is_extended,
                })
            }
            Err(err) if is_extended => {
                // BlueZ/内核不支持长广播时，退回 legacy（只发厂商数据 + 本地名），
                // 至少保证手机能发现 PC；A2 剪贴板载荷改走 GATT 拉取。
                warn!(?err, "扩展广播注册失败，回退到 legacy 广播（不含 A2 剪贴板载荷）");
                let legacy = Self::build_legacy_adv(payload_builder);
                let handle = adapter
                    .advertise(legacy)
                    .await
                    .context("Failed to register legacy BLE advertisement with BlueZ")?;
                Ok(Self {
                    handle: Some(handle), extended_supported: false,
                })
            }
            Err(err) => Err(err).context("Failed to register BLE advertisement with BlueZ"),
        }
    }

    /// 返回本次注册是否实际启用了扩展广播。
    pub fn extended_supported(&self) -> bool { self.extended_supported }

    /// 主动注销 BlueZ 广播句柄并短暂等待底层释放。
    pub async fn stop(&mut self) {
        self.extended_supported = false;
        let h = self.handle.take();
        if h.is_some() {
            info!("Unregistering Xiaomi BLE Advertisement");
            drop(h);
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    /// 更新广播时与首次注册一致：扩展广播不可用时回退至 legacy，保持设备可发现。
    pub async fn update(
        &mut self,
        adapter: &Adapter,
        payload_builder: &BleAdvConfig,
    ) -> Result<()> {
        self.stop().await;

        let (adv, is_extended) = Self::build_xiaomi_adv(payload_builder);

        let mut last_err = None;
        for attempt in 0..4 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
            }
            info!("Registering Xiaomi BLE Advertisement with BlueZ (extended={is_extended})");
            match adapter.advertise(adv.clone()).await {
                Ok(h) => {
                    self.handle = Some(h);
                    self.extended_supported = is_extended;
                    return Ok(());
                }
                Err(err) => {
                    warn!(attempt, ?err, "Failed to register BLE advertisement, retrying...");
                    last_err = Some(err);
                }
            }
        }
        if is_extended {
            warn!("扩展广播刷新失败，回退到 legacy 广播");
            let legacy = Self::build_legacy_adv(payload_builder);
            let handle = adapter.advertise(legacy).await
                .context("刷新 legacy BLE 广播失败")?;
            self.handle = Some(handle);
            self.extended_supported = false;
            return Ok(());
        }
        Err(last_err.map(Into::into).unwrap_or_else(|| anyhow::anyhow!("Failed to register BLE advertisement")))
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
    pub adapter: std::sync::Arc<Adapter>,
    pub advertiser: BleAdvertiser,
}
impl BleAdvertiseSession for AdvertiseSession {
    fn extended_supported(&self) -> bool { self.advertiser.extended_supported() }
    fn update(&mut self, config: BleAdvConfig) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.advertiser.update(&self.adapter, &config).await })
    }
    fn stop(&mut self) -> BoxFuture<'_, ()> { Box::pin(self.advertiser.stop()) }
}
