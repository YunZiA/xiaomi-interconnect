//! BlueZ（Linux）GATT 客户端后端：连接、写特征、通知订阅。

use anyhow::{Context, Result};
use bluer::gatt::remote::Characteristic;
use bluer::Device;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_stream::StreamExt;
use tracing::{debug, info};

use super::GattNotifications;
use crate::bluetooth::bluez_adapter::{Adapter, Address};
use crate::bluetooth::constants::{
    GATT_CHAR_NOTIFY_UUID, GATT_CHAR_PRIMARY_UUID, XIAOMI_BLE_SERVICE_UUID,
    XIAOMI_BLE_SERVICE_UUID_FCC0,
};

/// 一个已定位到 Xiaomi 主写/通知特征的 BlueZ 连接。
pub struct Link {
    /// 只用于保活：BlueZ 特征句柄依赖设备句柄存活。
    _device: Device,
    primary_char: Characteristic,
    notify_char: Characteristic,
}

impl Link {
    /// 连接目标设备并定位 0xFCC0（优先）或 0xFDAA 的写/通知特征。
    ///
    /// 返回 `(Link, 实际使用的地址, 是否为 0xFDAA)`：手机可能换了 RPA，
    /// 上层需要用实际地址更新缓存。
    pub async fn open(adapter: &Adapter, preferred_addr: Address) -> Result<(Self, Address, bool)> {
        let mut active_addr = preferred_addr;
        let mut device = adapter
            .device(active_addr)
            .context("Failed to get device from adapter")?;
        let extract_fcc0_short_id = |dev: Device| async move {
            dev.service_data()
                .await
                .ok()
                .flatten()
                .and_then(|map| map.get(&XIAOMI_BLE_SERVICE_UUID_FCC0).cloned())
                .filter(|v| v.len() >= 7)
                .map(|v| [v[3], v[4], v[5], v[6]])
        };
        let target_short_id = extract_fcc0_short_id(device.clone()).await;
        let target_alias = device.alias().await.unwrap_or_default();
        let has_named_alias = !target_alias.is_empty() && !target_alias.contains('-');

        // Prefer an already-connected sibling RPA for the same Xiaomi device before
        // attempting a 4s connect() against a non-connectable extended-advertising RPA.
        if !device.is_connected().await.unwrap_or(false)
            && (target_short_id.is_some() || has_named_alias)
        {
            if let Ok(addrs) = adapter.device_addresses().await {
                for cand_addr in addrs {
                    if cand_addr == active_addr {
                        continue;
                    }
                    if let Ok(cand_dev) = adapter.device(cand_addr) {
                        if !cand_dev.is_connected().await.unwrap_or(false) {
                            continue;
                        }
                        let same_short_id = match (
                            target_short_id,
                            extract_fcc0_short_id(cand_dev.clone()).await,
                        ) {
                            (Some(a), Some(b)) => a == b,
                            _ => false,
                        };
                        let same_alias = has_named_alias
                            && cand_dev.alias().await.unwrap_or_default() == target_alias;
                        if same_short_id || same_alias {
                            info!(
                                from = %active_addr,
                                to = %cand_addr,
                                "Switched to already-connected sibling BLE RPA"
                            );
                            active_addr = cand_addr;
                            device = cand_dev;
                            break;
                        }
                    }
                }
            }
        }

        for attempt in 0..2 {
            if device.is_connected().await.unwrap_or(false) {
                break;
            }
            debug!(addr = %active_addr, attempt, "Connecting to LE device...");
            let _ = timeout(Duration::from_secs(4), device.connect()).await;
            if device.is_connected().await.unwrap_or(false) {
                break;
            }
            if attempt == 0 {
                sleep(Duration::from_millis(250)).await;
            }
        }
        if !device.is_connected().await.unwrap_or(false)
            && (target_short_id.is_some() || has_named_alias)
        {
            if let Ok(addrs) = adapter.device_addresses().await {
                for cand_addr in addrs {
                    if cand_addr == active_addr {
                        continue;
                    }
                    if let Ok(cand_dev) = adapter.device(cand_addr) {
                        let same_short_id = match (
                            target_short_id,
                            extract_fcc0_short_id(cand_dev.clone()).await,
                        ) {
                            (Some(a), Some(b)) => a == b,
                            _ => false,
                        };
                        let same_alias = has_named_alias
                            && cand_dev.alias().await.unwrap_or_default() == target_alias;
                        if same_short_id || same_alias {
                            let _ = timeout(Duration::from_secs(3), cand_dev.connect()).await;
                            if cand_dev.is_connected().await.unwrap_or(false) {
                                info!(
                                    from = %active_addr,
                                    to = %cand_addr,
                                    "Connected via sibling BLE RPA"
                                );
                                active_addr = cand_addr;
                                device = cand_dev;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if !device.is_connected().await.unwrap_or(false) {
            anyhow::bail!("BLE device {} is not connectable", active_addr);
        }
        // Wait up to 4.0 seconds for BlueZ to resolve GATT services (HyperOS 4 exposes 9 services)
        for _ in 0..80 {
            if device.is_services_resolved().await.unwrap_or(false) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }

        debug!(%preferred_addr, "Discovering GATT services...");
        let mut primary_char = None;
        let mut notify_char = None;
        let mut is_fdaa = false;
        // Pass 1: Prefer 0xFCC0 service for HyperOS 4.0 / Xiaomi 17
        for service in device.services().await? {
            let suuid = service.uuid().await?;
            if suuid == XIAOMI_BLE_SERVICE_UUID_FCC0 {
                for char in service.characteristics().await? {
                    let uuid = char.uuid().await?;
                    if uuid == uuid::Uuid::from_u128(0x00000001_09da_4bed_9652_f507366fcfc5) {
                        primary_char = Some(char);
                    } else if uuid == uuid::Uuid::from_u128(0x00000002_09da_4bed_9652_f507366fcfc5)
                    {
                        notify_char = Some(char);
                    }
                }
                if primary_char.is_some() && notify_char.is_some() {
                    debug!(%preferred_addr, "Found HyperOS 0xFCC0 Primary (00000001) and Notify (00000002)");
                    break;
                }
            }
        }

        // Pass 2: Fall back to legacy 0xFDAA if not resolved on 0xFCC0
        if primary_char.is_none() || notify_char.is_none() {
            primary_char = None;
            notify_char = None;
            for service in device.services().await? {
                let suuid = service.uuid().await?;
                if suuid == XIAOMI_BLE_SERVICE_UUID {
                    for char in service.characteristics().await? {
                        let uuid = char.uuid().await?;
                        if uuid == GATT_CHAR_PRIMARY_UUID {
                            primary_char = Some(char);
                        } else if uuid == GATT_CHAR_NOTIFY_UUID {
                            notify_char = Some(char);
                        }
                    }
                    if primary_char.is_some() && notify_char.is_some() {
                        is_fdaa = true;
                        debug!(%preferred_addr, "Found legacy 0xFDAA Primary (00000007) and Notify (00000009)");
                        break;
                    }
                }
            }
        }

        let primary_char = primary_char.ok_or_else(|| {
            anyhow::anyhow!("GATT Primary Write characteristic not found on {active_addr}")
        })?;
        let notify_char = notify_char.ok_or_else(|| {
            anyhow::anyhow!("GATT Notify characteristic not found on {active_addr}")
        })?;

        info!(preferred_addr = %active_addr, "Located Xiaomi Continuity Primary and Notify characteristics");
        Ok((
            Self {
                _device: device,
                primary_char,
                notify_char,
            },
            active_addr,
            is_fdaa,
        ))
    }

    /// BlueZ 自己按 MTU 分片，单帧尺寸保持 400 字节即可。
    pub fn frame_payload_capacity(&self, requested: usize) -> usize {
        requested
    }

    /// 0xFDAA 裸片段同样交给 BlueZ 分片。
    pub fn fragment_capacity(&self, requested: usize) -> usize {
        requested
    }

    /// 写一个 ATT 片段；`with_response = true` 时等待对端 ATT Write Response。
    pub async fn write_fragment(&self, chunk: &[u8], with_response: bool) -> Result<()> {
        if with_response {
            let request = bluer::gatt::remote::CharacteristicWriteRequest {
                op_type: bluer::gatt::WriteOp::Request,
                ..Default::default()
            };
            match self.primary_char.write_ext(chunk, &request).await {
                Ok(()) => Ok(()),
                Err(_) => {
                    self.primary_char
                        .write(chunk)
                        .await
                        .context("Characteristic write failed")?;
                    sleep(Duration::from_millis(30)).await;
                    Ok(())
                }
            }
        } else {
            self.primary_char
                .write(chunk)
                .await
                .context("Characteristic write failed")
        }
    }

    /// 订阅通知特征，并用后台任务把 D-Bus 流转成 `mpsc`。
    pub async fn subscribe(&self) -> Result<GattNotifications> {
        let stream = self
            .notify_char
            .notify()
            .await
            .context("Failed to subscribe to notify stream")?;
        if let Ok(descs) = self.notify_char.descriptors().await {
            let cccd_uuid = uuid::Uuid::from_u128(0x00002902_0000_1000_8000_00805f9b34fb);
            for desc in descs {
                if desc.uuid().await.ok() == Some(cccd_uuid) {
                    let _ = desc.write(&[0x01, 0x00]).await;
                    break;
                }
            }
        }
        let (tx, rx) = mpsc::channel(64);
        let handle = tokio::spawn(async move {
            tokio::pin!(stream);
            while let Some(data) = stream.next().await {
                if tx.send(data).await.is_err() {
                    break;
                }
            }
        });
        Ok(GattNotifications::new(rx, Some(handle)))
    }
}
