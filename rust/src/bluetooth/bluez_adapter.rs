//! BlueZ adapter discovery and lifecycle management.
#![cfg_attr(not(target_os = "linux"), allow(unused_imports, dead_code))]

use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use bluer::agent::{Agent, AgentHandle};
#[cfg(target_os = "linux")]
pub use bluer::{Adapter, Address, Session};
use std::sync::Arc;
use tracing::{debug, info};
/// Thread-safe controller for the host's default Bluetooth adapter.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct BluezController {
    session: Arc<Session>,
    adapter_name: String,
}

#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub name: String,
    pub address: Address,
    pub powered: bool,
    pub discoverable: bool,
    pub pairable: bool,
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
        let address = adapter
            .address()
            .await
            .context("Failed to get adapter address")?;
        let powered = adapter.is_powered().await.unwrap_or(false);
        let discoverable = adapter.is_discoverable().await.unwrap_or(false);
        let pairable = adapter.is_pairable().await.unwrap_or(false);

        Ok(AdapterInfo {
            name: self.adapter_name.clone(),
            address,
            powered,
            discoverable,
            pairable,
        })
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

    /// Register a default BlueZ pairing and authorization agent to auto-accept same-account phones.
    pub async fn register_agent(&self) -> Result<AgentHandle> {
        let agent = Agent {
            request_default: true,
            request_confirmation: Some(Box::new(|req| {
                Box::pin(async move {
                    info!(device = %req.device, "Auto-confirming Bluetooth pairing request");
                    Ok(())
                })
            })),
            request_authorization: Some(Box::new(|req| {
                Box::pin(async move {
                    info!(device = %req.device, "Auto-authorizing Bluetooth device");
                    Ok(())
                })
            })),
            authorize_service: Some(Box::new(|req| {
                Box::pin(async move {
                    debug!(device = %req.device, service = %req.service, "Auto-authorizing Bluetooth service");
                    Ok(())
                })
            })),
            ..Default::default()
        };

        info!("Registering default BlueZ pairing and authorization agent");
        self.session
            .register_agent(agent)
            .await
            .context("Failed to register BlueZ agent")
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

#[cfg(not(target_os = "linux"))]
pub mod non_linux_bluer {
    use std::fmt;
    use std::str::FromStr;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
    pub struct Address(pub [u8; 6]);

    impl Address {
        pub const fn new(bytes: [u8; 6]) -> Self {
            Self(bytes)
        }
    }

    impl fmt::Display for Address {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
            )
        }
    }

    impl FromStr for Address {
        type Err = anyhow::Error;
        fn from_str(s: &str) -> Result<Self, Self::Err> {
            let parts: Vec<&str> = s.split(':').collect();
            if parts.len() != 6 {
                anyhow::bail!("invalid MAC address: {s}");
            }
            let mut bytes = [0u8; 6];
            for (i, part) in parts.iter().enumerate() {
                bytes[i] = u8::from_str_radix(part, 16)?;
            }
            Ok(Self(bytes))
        }
    }

    #[derive(Debug, Clone, Default)]
    pub struct Adapter;

    #[derive(Debug, Clone, Default)]
    pub struct Session;

    #[derive(Debug, Default)]
    pub struct AgentHandle;
}

#[cfg(not(target_os = "linux"))]
pub use non_linux_bluer::{Adapter, Address, AgentHandle, Session};

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Default)]
pub struct BluezController;

#[cfg(not(target_os = "linux"))]
impl BluezController {
    pub async fn new() -> Result<Self> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn adapter(&self) -> Result<Adapter> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn adapter_info(&self) -> Result<AdapterInfo> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn ensure_powered(&self) -> Result<()> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn register_agent(&self) -> Result<AgentHandle> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn supports_le_advertising(&self) -> bool {
        false
    }
}
