//! WinRT 广播观察及原生 Buffer 转换。

use anyhow::Result;
use interconnect_core::driver_api::{BleAddress as Address, BleAddressKind, BleEndpointScope, BleScanConfig, BleScanObservation, BleScanSession, BoxFuture};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use super::winrt;

/// 基于 WinRT `BluetoothLEAdvertisementWatcher` 的主动 BLE 扫描会话。
pub struct BleScanner {
    watcher: Option<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementWatcher>,
    token: Option<i64>,
    active: Arc<AtomicBool>,
}

/// 保留原生广播的厂商数据及 16 位服务数据，业务优先级由 Core 决定。
fn read_winrt_advertisement(
    advertisement: &windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisement,
    address: Address,
    rssi: Option<i16>,
) -> BleScanObservation {
    let mut observation = BleScanObservation { address, rssi, ..Default::default() };
    if let Ok(sections) = advertisement.DataSections() {
        for section in sections {
            if section.DataType().unwrap_or(0) != 0x16 {
                continue;
            }
            let Ok(buf) = section.Data() else { continue };
            let Ok(bytes) = winrt::buffer_to_vec(&buf) else {
                continue;
            };
            if bytes.len() >= 2 {
                let short = u16::from_le_bytes([bytes[0], bytes[1]]);
                let uuid = uuid::Uuid::from_u128((u128::from(short) << 96) | 0x00000000_0000_1000_8000_00805f9b34fb);
                observation.service_data.insert(uuid, bytes[2..].to_vec());
            }
        }
    }

    if let Ok(sections) = advertisement.ManufacturerData() {
        for section in sections {
            let Ok(company) = section.CompanyId() else { continue };
            let Ok(buf) = section.Data() else { continue };
            let Ok(bytes) = winrt::buffer_to_vec(&buf) else {
                continue;
            };
            observation.manufacturer_data.insert(company, bytes);
        }
    }
    observation
}

#[cfg(all(test, target_os = "windows"))]
mod winrt_conversion_tests {
    use super::*;
    use windows::Devices::Bluetooth::Advertisement::{
        BluetoothLEAdvertisement, BluetoothLEAdvertisementDataSection,
        BluetoothLEAdvertisementDataTypes, BluetoothLEManufacturerData,
    };

    fn manufacturer_advertisement() -> BluetoothLEAdvertisement {
        crate::com::ensure_com_initialized();
        let advertisement = BluetoothLEAdvertisement::new().unwrap();
        let data = vec![1, 2, 3, 4];
        let buffer = winrt::vec_to_buffer(&data).unwrap();
        let section = BluetoothLEManufacturerData::Create(0x1234, &buffer).unwrap();
        advertisement.ManufacturerData().unwrap().Append(&section).unwrap();
        advertisement
    }

    #[test]
    fn mixed_advertisement_preserves_service_payload_bytes() {
        for payload in [vec![0x01, 0x02, 0x03], (0..64).collect()] {
            let advertisement = manufacturer_advertisement();
            let mut data = vec![0xC0, 0xFC];
            data.extend_from_slice(&payload);
            let buffer = winrt::vec_to_buffer(&data).unwrap();
            let section = BluetoothLEAdvertisementDataSection::Create(
                BluetoothLEAdvertisementDataTypes::ServiceData16BitUuids().unwrap(),
                &buffer,
            ).unwrap();
            advertisement.DataSections().unwrap().Append(&section).unwrap();
            let observed = read_winrt_advertisement(&advertisement, Address::default(), Some(-50));
            let uuid = uuid::Uuid::from_u128(0x0000fcc0_0000_1000_8000_00805f9b34fb);
            assert_eq!(observed.service_data.get(&uuid), Some(&payload));
            assert_eq!(observed.manufacturer_data.get(&0x1234), Some(&vec![1, 2, 3, 4]));
            assert_eq!(observed.rssi, Some(-50));
        }
    }

    #[test]
    fn manufacturer_only_advertisement_remains_discoverable() {
        let advertisement = manufacturer_advertisement();
        let observed = read_winrt_advertisement(&advertisement, Address::default(), None);
        assert!(observed.service_data.is_empty());
        assert_eq!(observed.manufacturer_data.get(&0x1234), Some(&vec![1, 2, 3, 4]));
    }

    #[test]
    fn buffer_conversion_preserves_all_byte_values() {
        crate::com::ensure_com_initialized();
        let bytes: Vec<u8> = (0..=255).collect();
        let buffer = winrt::vec_to_buffer(&bytes).unwrap();
        assert_eq!(winrt::buffer_to_vec(&buffer).unwrap(), bytes);
    }
}

impl BleScanner {
    /// 启动 WinRT 主动扫描观察者并将匹配配置的原始广播投递至观察通道。
    pub async fn start(
        config: BleScanConfig,
        endpoints: BleEndpointScope,
    ) -> Result<Self> {
        use windows::Devices::Bluetooth::Advertisement::{
            BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
            BluetoothLEScanningMode,
        };
        use windows::Foundation::TypedEventHandler;

        crate::com::ensure_com_initialized();

        let watcher = BluetoothLEAdvertisementWatcher::new()?;
        watcher.SetScanningMode(BluetoothLEScanningMode::Active)?;
        // HyperOS 4 的 0xFCC0 剪贴板载荷常放在扩展广播里。
        let _ = watcher.SetAllowExtendedAdvertisements(true);

        let tx = config.observations;
        let filter = config.filter;
        let active = Arc::new(AtomicBool::new(true));
        let callback_active = active.clone();
        let token = watcher.Received(&TypedEventHandler::new(
            move |_sender, args: windows::core::Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
                if !callback_active.load(Ordering::Acquire) { return Ok(()); }
                if let Some(args) = args.as_ref() {
                    let btm_addr = args.BluetoothAddress().unwrap_or(0);
                    let rssi = args.RawSignalStrengthInDBm().unwrap_or(0);
                    let address = winrt::u64_to_addr(btm_addr);
                    if let Ok(adv) = args.Advertisement() {
                        let mut parsed = read_winrt_advertisement(&adv, address, Some(rssi));
                        if filter.matches(&parsed) {
                            if address != Address::default() {
                                use windows::Devices::Bluetooth::BluetoothAddressType;
                                let kind = match args.BluetoothAddressType() {
                                    Ok(BluetoothAddressType::Public) => BleAddressKind::Public,
                                    Ok(BluetoothAddressType::Random) => BleAddressKind::Random,
                                    _ => BleAddressKind::Unknown,
                                };
                                parsed.endpoint = Some(endpoints.address_endpoint(address, kind));
                            }
                            let _ = tx.try_send(parsed);
                        }
                    }
                }
                Ok(())
            },
        ))?;

        watcher.Start()?;
        Ok(Self {
            watcher: Some(watcher),
            token: Some(token), active,
        })
    }

    /// 注销广播接收事件并停止 WinRT Watcher。
    pub async fn stop(&mut self) { self.deactivate(); }

    fn deactivate(&mut self) {
        self.active.store(false, Ordering::Release);
        if let Some(watcher) = self.watcher.take() {
            if let Some(token) = self.token.take() { let _ = watcher.RemoveReceived(token); }
            let _ = watcher.Stop();
        }
    }
}

impl Drop for BleScanner {
    fn drop(&mut self) {
        self.deactivate();
    }
}
impl BleScanSession for BleScanner {
    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(BleScanner::stop(self))
    }
}
