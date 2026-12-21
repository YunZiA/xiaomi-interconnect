//! Bluetooth adapter discovery and lifecycle management.
//!
//! 平台实现：Linux 走 BlueZ D-Bus（`bluer`），Windows 走 WinRT
//! （`Windows.Devices.Bluetooth`），其余平台是显式「不支持」的桩。
//! 三种实现暴露同一组类型：`BluezController`、`Adapter`、`Device`、`Address`。

use anyhow::Result;
#[cfg(target_os = "linux")]
use anyhow::Context;
#[cfg(target_os = "linux")]
pub use bluer::{Adapter, Address, Session};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use tracing::{debug, info};

#[cfg(target_os = "windows")]
#[path = "winrt_adapter.rs"]
mod winrt_bluer;
#[cfg(target_os = "windows")]
pub use winrt_bluer::{Adapter, Address};

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[path = "stub_adapter.rs"]
mod stub_bluer;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub use stub_bluer::{Adapter, Address};

/// 适配器基本信息，`service.snapshot` 的诊断字段从这里取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    pub name: String,
    pub address: Address,
    pub powered: bool,
    pub discoverable: bool,
    pub pairable: bool,
}

/// Thread-safe controller for the host's default Bluetooth adapter.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct BluezController {
    session: Arc<Session>,
    adapter_name: String,
}

/// 读取一次适配器的实时状态；诊断页需要它而不需要控制器实例。
#[cfg(target_os = "linux")]
async fn linux_adapter_info(name: &str, adapter: &Adapter) -> Result<AdapterInfo> {
    let address = adapter
        .address()
        .await
        .context("Failed to get adapter address")?;
    Ok(AdapterInfo {
        name: name.to_string(),
        address,
        powered: adapter.is_powered().await.unwrap_or(false),
        discoverable: adapter.is_discoverable().await.unwrap_or(false),
        pairable: adapter.is_pairable().await.unwrap_or(false),
    })
}

/// 重新探测本机默认适配器（不启动 BLE 运行时，也不打印控制器初始化日志）。
#[cfg(target_os = "linux")]
pub async fn probe_adapter_info() -> Result<AdapterInfo> {
    let session = Session::new()
        .await
        .context("Failed to connect to BlueZ D-Bus session")?;
    let adapter = session
        .default_adapter()
        .await
        .context("Failed to query default Bluetooth adapter")?;
    let name = adapter.name().to_string();
    linux_adapter_info(&name, &adapter).await
}

#[cfg(target_os = "linux")]
impl BluezController {
    /// Connect to the system BlueZ D-Bus daemon and acquire the default adapter.
    pub async fn new() -> Result<Self> {
        let session = Session::new()
            .await
            .context("Failed to connect to BlueZ D-Bus session")?;
        let adapter_name = session
            .default_adapter()
            .await
            .context("Failed to query default Bluetooth adapter")?
            .name()
            .to_string();

        info!(adapter = %adapter_name, "Initialized BlueZ Bluetooth controller");

        Ok(Self {
            session: Arc::new(session),
            adapter_name,
        })
    }

    /// Obtain a fresh handle to the default adapter.
    pub async fn adapter(&self) -> Result<Adapter> {
        self.session
            .adapter(&self.adapter_name)
            .context("Failed to get Bluetooth adapter handle")
    }

    /// Read basic adapter information.
    pub async fn adapter_info(&self) -> Result<AdapterInfo> {
        let adapter = self.adapter().await?;
        linux_adapter_info(&self.adapter_name, &adapter).await
    }

    /// Ensure the Bluetooth adapter is powered on, discoverable without timeout, and accept incoming connections.
    pub async fn ensure_powered(&self) -> Result<()> {
        let adapter = self.adapter().await?;
        if !adapter.is_powered().await.unwrap_or(false) {
            info!(adapter = %self.adapter_name, "Powering on Bluetooth adapter");
            adapter
                .set_powered(true)
                .await
                .context("Failed to power on adapter")?;
        }
        let _ = adapter.set_pairable(true).await;
        let _ = adapter.set_discoverable_timeout(0).await;
        let _ = adapter.set_discoverable(true).await;
        Ok(())
    }

    /// Check if the adapter supports LE multi-advertising.
    pub async fn supports_le_advertising(&self) -> bool {
        match self.adapter().await {
            Ok(adapter) => match adapter.active_advertising_instances().await {
                Ok(_) => true,
                Err(err) => {
                    debug!(?err, "Adapter does not report active advertising instances");
                    false
                }
            },
            Err(_) => false,
        }
    }
}

/// WinRT 控制器：Windows 没有「适配器对象上的上电/可发现」方法，
/// 只能读取无线电状态并把不可用的原因如实返回给调用方。
#[cfg(target_os = "windows")]
#[derive(Clone)]
pub struct BluezController {
    adapter: windows::Devices::Bluetooth::BluetoothAdapter,
}

/// 读取一次 WinRT 适配器的实时状态；诊断页需要它而不需要控制器实例。
#[cfg(target_os = "windows")]
async fn winrt_adapter_info(
    adapter: &windows::Devices::Bluetooth::BluetoothAdapter,
) -> AdapterInfo {
    let (name, powered) = match crate::bluetooth::winrt::adapter_name_and_powered(adapter).await {
        Some((name, powered)) if !name.is_empty() => (name, powered),
        Some((_, powered)) => ("Bluetooth".to_string(), powered),
        None => ("Bluetooth".to_string(), false),
    };
    AdapterInfo {
        name,
        address: crate::bluetooth::winrt::local_address(adapter).unwrap_or_default(),
        powered,
        discoverable: false,
        pairable: false,
    }
}

/// 重新探测系统默认适配器；没有适配器（或无线电被移除）时返回 `Err`。
#[cfg(target_os = "windows")]
pub async fn probe_adapter_info() -> Result<AdapterInfo> {
    let adapter = crate::bluetooth::winrt::default_adapter().await?;
    Ok(winrt_adapter_info(&adapter).await)
}

#[cfg(target_os = "windows")]
impl BluezController {
    /// Acquire the default WinRT Bluetooth adapter.
    pub async fn new() -> Result<Self> {
        let adapter = crate::bluetooth::winrt::default_adapter().await?;
        let low_energy = adapter.IsLowEnergySupported().unwrap_or(false);
        if !low_energy {
            anyhow::bail!("蓝牙适配器不支持低功耗蓝牙（BLE）");
        }
        if !crate::bluetooth::winrt::radio_is_on(&adapter).await {
            anyhow::bail!("蓝牙无线电已关闭");
        }
        tracing::info!(
            name = ?crate::bluetooth::winrt::adapter_name(&adapter).await,
            "Initialized WinRT Bluetooth controller"
        );
        Ok(Self { adapter })
    }

    /// Obtain a handle to the default adapter.
    pub async fn adapter(&self) -> Result<Adapter> {
        Ok(Adapter {
            inner: self.adapter.clone(),
        })
    }

    /// Read basic adapter information.
    pub async fn adapter_info(&self) -> Result<AdapterInfo> {
        Ok(winrt_adapter_info(&self.adapter).await)
    }

    /// Windows 不允许应用打开无线电；关闭时明确报错，由调用方记录为不可用。
    pub async fn ensure_powered(&self) -> Result<()> {
        if crate::bluetooth::winrt::radio_is_on(&self.adapter).await {
            Ok(())
        } else {
            anyhow::bail!("蓝牙无线电已关闭，请在 Windows 设置中打开蓝牙")
        }
    }

    /// 广播能力：WinRT `BluetoothLEAdvertisementPublisher` 依赖 BLE 无线电；
    /// 外设角色（GATT 服务端）另由 `IsPeripheralRoleSupported` 决定。
    pub async fn supports_le_advertising(&self) -> bool {
        self.adapter.IsLowEnergySupported().unwrap_or(false)
            && crate::bluetooth::winrt::radio_is_on(&self.adapter).await
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[derive(Clone, Default)]
pub struct BluezController;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub async fn probe_adapter_info() -> Result<AdapterInfo> {
    anyhow::bail!("Bluetooth LE is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl BluezController {
    pub async fn new() -> Result<Self> {
        anyhow::bail!("Bluetooth LE is not supported on this platform")
    }
    pub async fn adapter(&self) -> Result<Adapter> {
        anyhow::bail!("Bluetooth LE is not supported on this platform")
    }
    pub async fn adapter_info(&self) -> Result<AdapterInfo> {
        anyhow::bail!("Bluetooth LE is not supported on this platform")
    }
    pub async fn ensure_powered(&self) -> Result<()> {
        anyhow::bail!("Bluetooth LE is not supported on this platform")
    }
    pub async fn supports_le_advertising(&self) -> bool {
        false
    }
}
