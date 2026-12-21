//! WinRT 广播观察及原生 Buffer 转换。

use anyhow::Result;
use interconnect_core::{driver_api::{BleAddress as Address, BleAddressKind, BleEndpointScope, BleScanConfig, BleScanSession, BoxFuture, ble_constants::XIAOMI_MANUFACTURER_ID}, sdk::ble::XiaomiBleAdvertisement};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use super::winrt;

/// 基于 WinRT `BluetoothLEAdvertisementWatcher` 的主动 BLE 扫描会话。
pub struct BleScanner {
    watcher: Option<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementWatcher>,
    token: Option<i64>,
    active: Arc<AtomicBool>,
}

/// 同一广播可以同时包含厂商数据与 FCC0 服务数据；优先保留带剪贴板载荷的服务数据。
pub(crate) fn parse_winrt_advertisement(
    advertisement: &windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisement,
    address: Address,
    rssi: Option<i16>,
) -> Option<XiaomiBleAdvertisement> {
    if let Ok(sections) = advertisement.DataSections() {
        for section in sections {
            if section.DataType().unwrap_or(0) != 0x16 {
                continue;
            }
            let Ok(buf) = section.Data() else { continue };
            let Ok(bytes) = winrt::buffer_to_vec(&buf) else {
                continue;
            };
            if bytes.starts_with(&[0xC0, 0xFC]) {
                if let Some(parsed) = XiaomiBleAdvertisement::parse_fcc0(address, rssi, &bytes[2..]) {
                    return Some(parsed);
                }
            }
        }
    }

    if let Ok(sections) = advertisement.ManufacturerData() {
        for section in sections {
            if section.CompanyId().unwrap_or(0) != XIAOMI_MANUFACTURER_ID {
                continue;
            }
            let Ok(buf) = section.Data() else { continue };
            let Ok(bytes) = winrt::buffer_to_vec(&buf) else {
                continue;
            };
            if let Some(parsed) = XiaomiBleAdvertisement::parse(address, rssi, &bytes) {
                return Some(parsed);
            }
        }
    }
    None
}

#[cfg(all(test, target_os = "windows"))]
mod winrt_conversion_tests {
    use super::*;
    use interconnect_core::sdk::ble::{build_fcc0_service_data, XiaomiAdvPayloadBuilder};
    use windows::Devices::Bluetooth::Advertisement::{
        BluetoothLEAdvertisement, BluetoothLEAdvertisementDataSection,
        BluetoothLEAdvertisementDataTypes, BluetoothLEManufacturerData,
    };

    fn manufacturer_advertisement() -> BluetoothLEAdvertisement {
        crate::com::ensure_com_initialized();
        let advertisement = BluetoothLEAdvertisement::new().unwrap();
        let data = XiaomiAdvPayloadBuilder::new(1, [1, 2, 3, 4]).build();
        let buffer = winrt::vec_to_buffer(&data).unwrap();
        let section = BluetoothLEManufacturerData::Create(XIAOMI_MANUFACTURER_ID, &buffer).unwrap();
        advertisement.ManufacturerData().unwrap().Append(&section).unwrap();
        advertisement
    }

    #[test]
    fn mixed_advertisement_preserves_service_payload_bytes() {
        for payload in [vec![0x01, 0x02, 0x03], (0..64).collect()] {
            let advertisement = manufacturer_advertisement();
            let mut data = vec![0xC0, 0xFC];
            data.extend(build_fcc0_service_data([1, 2, 3, 4], [5, 6], "示例", &payload));
            let buffer = winrt::vec_to_buffer(&data).unwrap();
            let section = BluetoothLEAdvertisementDataSection::Create(
                BluetoothLEAdvertisementDataTypes::ServiceData16BitUuids().unwrap(),
                &buffer,
            ).unwrap();
            advertisement.DataSections().unwrap().Append(&section).unwrap();
            let parsed = parse_winrt_advertisement(&advertisement, Address::default(), Some(-50)).unwrap();
            assert!(parsed.is_fcc0);
            assert_eq!(parsed.fcc0_a2_payload.as_deref(), Some(payload.as_slice()));
            assert_eq!(parsed.rssi, Some(-50));
        }
    }

    #[test]
    fn manufacturer_only_advertisement_remains_discoverable() {
        let advertisement = manufacturer_advertisement();
        let parsed = parse_winrt_advertisement(&advertisement, Address::default(), None).unwrap();
        assert!(!parsed.is_fcc0);
        assert_eq!(parsed.id_hash.as_deref(), Some(&[1, 2, 3, 4][..]));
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
    /// 启动 WinRT 主动扫描观察者（尝试启用扩展广播接收）并将小米广播投递至配置通道。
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
                        if let Some(mut parsed) = parse_winrt_advertisement(&adv, address, Some(rssi)) {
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
