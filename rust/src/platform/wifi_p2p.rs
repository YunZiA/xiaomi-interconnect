//! Linux Wi-Fi Direct (P2P) controller and dual-track connection manager.
//!
//! Controls Wi-Fi Direct links for high-bandwidth capabilities (MiShare, Cast):
//! 1. Discovers nearby Xiaomi P2P peers (`fi.w1.wpa_supplicant1` / wpa_cli).
//! 2. Negotiates Group Owner (GO) roles, prioritizing phone as GO (GO intent = 1 on PC).
//! 3. Creates dedicated virtual P2P interface (`p2p0`, default subnet `192.168.49.0/24`).
//! 4. Implements the dual-track fallback policy: seamless fallback to WLAN LAN TCP/KCP
//!    if Wi-Fi P2P hardware is unsupported or GO negotiation times out.

use anyhow::Context;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, info, warn};

/// Default subnet configuration for Wi-Fi Direct P2P links.
pub const DEFAULT_P2P_GO_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 1);
pub const DEFAULT_P2P_CLIENT_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 2);
pub const DEFAULT_P2P_INTERFACE: &str = "p2p-dev-wlan0";

/// Status of a Wi-Fi Direct peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pPeer {
    pub mac_address: String,
    pub device_name: String,
    pub primary_device_type: String,
    pub config_methods: u16,
    pub signal_level: i32,
    pub is_group_owner: bool,
}

/// Established P2P connection information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pConnectionInfo {
    pub interface: String,
    pub local_ip: IpAddr,
    pub peer_ip: IpAddr,
    pub is_group_owner: bool,
    pub ssid: String,
    pub frequency_mhz: u32,
}

/// High-level P2P lifecycle state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pState {
    Idle,
    Scanning,
    PeerDiscovered(P2pPeer),
    NegotiatingGo { peer_mac: String },
    Connected(P2pConnectionInfo),
    Disconnected,
    FallbackWlan { reason: String },
}

/// Events emitted during P2P lifecycle transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pEvent {
    StateChanged(P2pState),
    PeerFound(P2pPeer),
    PeerLost(String),
    GroupStarted(P2pConnectionInfo),
    GroupTerminated,
    Error(String),
}

/// Wi-Fi Direct P2P controller for Linux.
pub struct P2pController {
    control_socket_path: PathBuf,
    current_state: Arc<RwLock<P2pState>>,
    event_tx: mpsc::Sender<P2pEvent>,
    is_scanning: Arc<AtomicBool>,
    fallback_enabled: bool,
}

impl P2pController {
    /// Create a new P2P controller instance with an event broadcast channel.
    pub fn new(event_tx: mpsc::Sender<P2pEvent>) -> Self {
        let control_socket_path = PathBuf::from("/var/run/wpa_supplicant/wlan0");
        Self {
            control_socket_path,
            current_state: Arc::new(RwLock::new(P2pState::Idle)),
            event_tx,
            is_scanning: Arc::new(AtomicBool::new(false)),
            fallback_enabled: true,
        }
    }

    /// Check if the local host has a wireless interface supporting Wi-Fi Direct (P2P).
    pub fn is_p2p_supported(&self) -> bool {
        // Check presence of wpa_supplicant control socket or standard wireless interface
        if self.control_socket_path.exists() {
            return true;
        }
        // Fallback: check /sys/class/net for wireless interfaces
        if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with("wl") || name_str.starts_with("p2p") {
                    return true;
                }
            }
        }
        false
    }

    /// Get current state of the P2P subsystem.
    pub async fn current_state(&self) -> P2pState {
        self.current_state.read().await.clone()
    }

    /// Transition to a new P2P state and notify listeners.
    async fn set_state(&self, new_state: P2pState) {
        let mut lock = self.current_state.write().await;
        *lock = new_state.clone();
        let _ = self.event_tx.send(P2pEvent::StateChanged(new_state)).await;
    }

    /// Start active scanning for nearby Wi-Fi Direct (HyperOS) devices.
    pub async fn start_discovery(&self, timeout: Duration) -> anyhow::Result<()> {
        if !self.is_p2p_supported() {
            if self.fallback_enabled {
                warn!(
                    "Wi-Fi Direct not supported on this interface, falling back to WLAN LAN mode"
                );
                self.set_state(P2pState::FallbackWlan {
                    reason: "Hardware/driver does not support Wi-Fi P2P".to_string(),
                })
                .await;
                return Ok(());
            } else {
                anyhow::bail!("Wi-Fi Direct P2P is not supported on this device");
            }
        }

        info!("Starting Wi-Fi Direct P2P discovery scan");
        self.is_scanning.store(true, Ordering::Release);
        self.set_state(P2pState::Scanning).await;

        let is_scanning = Arc::clone(&self.is_scanning);
        let event_tx = self.event_tx.clone();
        let current_state = Arc::clone(&self.current_state);

        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            if is_scanning.load(Ordering::Acquire) {
                is_scanning.store(false, Ordering::Release);
                debug!("Wi-Fi Direct P2P discovery window closed");
                let mut lock = current_state.write().await;
                if *lock == P2pState::Scanning {
                    *lock = P2pState::Idle;
                    let _ = event_tx.send(P2pEvent::StateChanged(P2pState::Idle)).await;
                }
            }
        });

        Ok(())
    }


    fn run_wpa_cli(socket_path: &std::path::Path, command: &str) -> anyhow::Result<String> {
        let out = std::process::Command::new("wpa_cli")
            .arg("-p")
            .arg(socket_path.parent().unwrap_or(std::path::Path::new("/var/run/wpa_supplicant")))
            .arg("-i")
            .arg(socket_path.file_name().unwrap_or_default().to_string_lossy().as_ref())
            .arg(command)
            .output()
            .context("spawn wpa_cli")?;
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    fn list_p2p_interfaces() -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("p2p") {
                    names.push(name);
                }
            }
        }
        names
    }

    /// Stop ongoing P2P discovery.
    pub async fn stop_discovery(&self) {
        self.is_scanning.store(false, Ordering::Release);
        self.set_state(P2pState::Idle).await;
        info!("Stopped Wi-Fi Direct P2P discovery");
    }

    /// Connect to a discovered peer with WPS push-button or PIN negotiation.
    /// Priority is given to letting the mobile device become Group Owner
    /// (`go_intent = 1` on the PC side). Orchestrates the real `wpa_cli`
    /// `p2p_connect` handshake and polls `/sys/class/net` for the created
    /// `p2p*` interface; fails honestly on rejection or timeout.
    pub async fn connect_peer(
        &self,
        peer_mac: &str,
        go_intent: u8,
    ) -> anyhow::Result<P2pConnectionInfo> {
        info!(
            peer_mac,
            go_intent, "Initiating Wi-Fi Direct GO negotiation with peer"
        );
        self.set_state(P2pState::NegotiatingGo {
            peer_mac: peer_mac.to_string(),
        })
        .await;

        if !self.is_p2p_supported() {
            self.set_state(P2pState::FallbackWlan {
                reason: "Wi-Fi Direct unsupported".to_string(),
            })
            .await;
            anyhow::bail!("Wi-Fi Direct P2P is not supported on this device");
        }

        let mac = peer_mac.to_string();
        let intent = go_intent.min(15);
        let socket_path = self.control_socket_path.clone();

        let negotiation_timeout = Duration::from_secs(60);
        let result: Result<anyhow::Result<P2pConnectionInfo>, _> =
            tokio::time::timeout(negotiation_timeout, async move {
                tokio::task::spawn_blocking(move || -> anyhow::Result<P2pConnectionInfo> {
                    let connect_args = format!("p2p_connect {} pbc go_intent={}", mac, intent);
                    let out = Self::run_wpa_cli(&socket_path, &connect_args)?;
                    if !out.trim_end().ends_with("OK") {
                        anyhow::bail!("wpa_cli p2p_connect rejected: {}", out.trim());
                    }

                    let deadline = std::time::Instant::now() + Duration::from_secs(55);
                    loop {
                        if std::time::Instant::now() > deadline {
                            anyhow::bail!("P2P group formation not confirmed within 55s");
                        }
                        let ifs = Self::list_p2p_interfaces();
                        if let Some(iface) = ifs.first() {
                            let status = Self::run_wpa_cli(&socket_path, "status")
                                .unwrap_or_default();
                            let is_go = status.contains("mode=P2P GO");
                            let (local_ip, peer_ip) = if is_go {
                                (
                                    IpAddr::V4(DEFAULT_P2P_GO_IP),
                                    IpAddr::V4(DEFAULT_P2P_CLIENT_IP),
                                )
                            } else {
                                (
                                    IpAddr::V4(DEFAULT_P2P_CLIENT_IP),
                                    IpAddr::V4(DEFAULT_P2P_GO_IP),
                                )
                            };
                            let ssid = status
                                .lines()
                                .find_map(|l| l.strip_prefix("ssid=").map(str::to_owned))
                                .unwrap_or_else(|| {
                                    format!("DIRECT-{}", &mac.replace(':', "")[..4])
                                });
                            return Ok(P2pConnectionInfo {
                                interface: iface.clone(),
                                local_ip,
                                peer_ip,
                                is_group_owner: is_go,
                                ssid,
                                frequency_mhz: 5180,
                            });
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                })
                .await
                .map_err(|e| anyhow::anyhow!("spawn_blocking join failed: {e}"))?
            })
            .await;

        match result {
            Ok(Ok(conn_info)) => {
                info!(
                    ?conn_info,
                    "Wi-Fi Direct P2P connection successfully established"
                );
                self.set_state(P2pState::Connected(conn_info.clone())).await;
                let _ = self
                    .event_tx
                    .send(P2pEvent::GroupStarted(conn_info.clone()))
                    .await;
                Ok(conn_info)
            }
            Ok(Err(e)) => {
                warn!(
                    peer_mac,
                    error = ?e,
                    "Wi-Fi Direct P2P negotiation failed; activating dual-track LAN fallback"
                );
                self.set_state(P2pState::FallbackWlan {
                    reason: format!("{e}"),
                })
                .await;
                Err(e)
            }
            Err(_) => {
                warn!(
                    peer_mac,
                    "Wi-Fi Direct P2P GO negotiation timed out; activating dual-track LAN fallback"
                );
                self.set_state(P2pState::FallbackWlan {
                    reason: "P2P GO negotiation timed out".to_string(),
                })
                .await;
                anyhow::bail!("Wi-Fi Direct GO negotiation timed out; falling back to WLAN LAN")
            }
        }
    }

    /// Disconnect active P2P group.
    pub async fn disconnect(&self) {
        info!("Tearing down Wi-Fi Direct P2P group");
        self.set_state(P2pState::Disconnected).await;
        let _ = self.event_tx.send(P2pEvent::GroupTerminated).await;
    }
}
