//! WinRT 原生广播注册与回退。

use anyhow::{Context, Result};
use super::adapter::Adapter;
use interconnect_core::driver_api::{BleAdvConfig, BleAdvertiseSession, BoxFuture};

/// WinRT 原生 BLE 广播发布器句柄及当前扩展广播启用状态。
pub struct BleAdvertiser {
    publisher: Option<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementPublisher>,
    extended_supported: bool,
}

impl BleAdvertiser {
    /// 注册并启动 WinRT BLE 广播；支持且携带 `0xFCC0` 数据时优先尝试扩展广播，失败后回退 legacy 厂商广播。
    pub async fn start(
        adapter: &Adapter,
        payload_builder: &BleAdvConfig,
    ) -> Result<Self> {
        crate::com::ensure_com_initialized();
        let mut extended_possible = adapter
            .winrt()
            .IsExtendedAdvertisingSupported()
            .unwrap_or(false);

        // 0xFCC0 服务数据（A2 剪贴板载荷）约 46 字节起，legacy 31 字节装不下。
        if payload_builder.extended_service_data.is_some() && extended_possible {
            match build_publisher(payload_builder) {
                Ok(publisher) => match publisher.Start() {
                    Ok(()) => {
                        tracing::info!("WinRT 扩展广播已启动（含 0xFCC0 服务数据）");
                        return Ok(Self {
                            publisher: Some(publisher), extended_supported: true,
                        });
                    }
                    Err(err) => {
                        tracing::warn!(?err, "WinRT 扩展广播启动失败，回退到 legacy 厂商数据");
                        extended_possible = false;
                    }
                },
                Err(err) => {
                    tracing::warn!(?err, "WinRT 扩展广播构造失败，回退到 legacy 厂商数据");
                    extended_possible = false;
                }
            }
        }

        // legacy：Core 已将厂商数据按短广播预算编码。
        let publisher = build_legacy_publisher(payload_builder)?;
        publisher.Start()?;
        tracing::info!("WinRT legacy 广播已启动（仅厂商数据，无 A2 剪贴板载荷）");
        Ok(Self {
            publisher: Some(publisher), extended_supported: extended_possible,
        })
    }

    /// 返回本次启动或刷新时无线电是否报告支持扩展广播（未实际成功启用时可能已回退 legacy）。
    pub fn extended_supported(&self) -> bool { self.extended_supported }

    /// 停止并释放当前 WinRT 广播发布器。
    pub async fn stop(&mut self) {
        self.extended_supported = false;
        if let Some(publisher) = self.publisher.take() {
            let _ = publisher.Stop();
        }
    }

    /// 停止旧广播并以新配置重新注册 WinRT 广播发布器。
    pub async fn update(
        &mut self,
        adapter: &Adapter,
        payload_builder: &BleAdvConfig,
    ) -> Result<()> {
        self.stop().await;
        *self = Self::start(adapter, payload_builder).await?;
        Ok(())
    }
}

impl Drop for BleAdvertiser {
    fn drop(&mut self) {
        if let Some(publisher) = self.publisher.take() {
            let _ = publisher.Stop();
        }
    }
}

/// 只含 0x038F 厂商数据的 legacy 广播（≤31 字节）。
fn build_legacy_publisher(
    payload_builder: &BleAdvConfig,
) -> Result<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementPublisher> {
    build_publisher_with(payload_builder, false)
}

/// 含 0xFCC0 服务数据的扩展广播（需要 `SetUseExtendedAdvertisement`）。
fn build_publisher(
    payload_builder: &BleAdvConfig,
) -> Result<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementPublisher> {
    build_publisher_with(payload_builder, true)
}

fn build_publisher_with(
    payload_builder: &BleAdvConfig,
    include_service_data: bool,
) -> Result<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementPublisher> {
    use windows::Devices::Bluetooth::Advertisement::{
        BluetoothLEAdvertisementDataSection, BluetoothLEAdvertisementDataTypes,
        BluetoothLEAdvertisementPublisher, BluetoothLEManufacturerData,
    };
    use windows::Storage::Streams::DataWriter;

    let publisher = BluetoothLEAdvertisementPublisher::new()?;
    let adv = publisher.Advertisement()?;

    let payload = payload_builder.manufacturer_data.clone();
    let writer = DataWriter::new()?;
    writer.WriteBytes(&payload)?;
    let buffer = writer.DetachBuffer()?;
    let manufacturer = BluetoothLEManufacturerData::Create(payload_builder.manufacturer_id, &buffer)?;
    adv.ManufacturerData()?.Append(&manufacturer)?;

    if include_service_data {
        if let Some((uuid, bytes)) = &payload_builder.extended_service_data {
            let value = uuid.as_u128();
            let short = u16::try_from(value >> 96).context("服务 UUID 非 16 位蓝牙 UUID")?;
            anyhow::ensure!(value == ((u128::from(short) << 96) | 0x00000000_0000_1000_8000_00805f9b34fb), "服务 UUID 非 16 位蓝牙 UUID");
            let mut data = Vec::with_capacity(2 + bytes.len());
            data.extend_from_slice(&short.to_le_bytes());
            data.extend_from_slice(bytes);
            let writer = DataWriter::new()?;
            writer.WriteBytes(&data)?;
            let buffer = writer.DetachBuffer()?;
            let section = BluetoothLEAdvertisementDataSection::Create(
                BluetoothLEAdvertisementDataTypes::ServiceData16BitUuids()?,
                &buffer,
            )?;
            adv.DataSections()?.Append(&section)?;
            // 服务数据 + 厂商数据已超 legacy 31 字节上限，显式启用扩展广播。
            publisher.SetUseExtendedAdvertisement(true)?;
        }
    }
    Ok(publisher)
}
/// 实现 [`BleAdvertiseSession`] 契约的 WinRT 广播会话包装器。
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
