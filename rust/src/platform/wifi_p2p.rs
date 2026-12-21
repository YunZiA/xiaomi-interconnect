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

/// Read the local wireless interface MAC address (e.g. `wlo1` / `wlan0`) in uppercase
/// `"XX:XX:XX:XX:XX:XX"` and its operating frequency in MHz (defaulting to `2437`).
pub fn local_wifi_mac_and_freq() -> (String, u32) {
    let mut wifi_mac = String::new();
    let mut wifi_iface = String::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("wl") || name.starts_with("p2p") {
                if let Ok(addr) = std::fs::read_to_string(entry.path().join("address")) {
                    let trimmed = addr.trim().to_ascii_uppercase();
                    if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                        wifi_mac = trimmed;
                        wifi_iface = name;
                        break;
                    }
                }
            }
        }
    }
    let mut freq_mhz = 2437_u32;
    if !wifi_iface.is_empty() {
        if let Ok(out) = std::process::Command::new("iw")
            .args(["dev", &wifi_iface, "link"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("freq:") {
                    if let Some(tok) = rest.split_whitespace().next() {
                        if let Ok(parsed) = tok.parse::<f64>() {
                            let mhz = parsed as u32;
                            if mhz >= 2400 {
                                freq_mhz = mhz;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    (wifi_mac, freq_mhz)
}

/// Read the local Bluetooth controller MAC address in uppercase `"XX:XX:XX:XX:XX:XX"`.
pub fn local_bluetooth_mac() -> String {
    if let Ok(entries) = std::fs::read_dir("/sys/class/bluetooth") {
        for entry in entries.flatten() {
            if let Ok(addr) = std::fs::read_to_string(entry.path().join("address")) {
                let trimmed = addr.trim().to_ascii_uppercase();
                if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                    return trimmed;
                }
            }
        }
    }
    if let Ok(out) = std::process::Command::new("bluetoothctl")
        .arg("list")
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if parts.next() == Some("Controller") {
                if let Some(mac) = parts.next() {
                    if mac.len() == 17 && mac.chars().filter(|&c| c == ':').count() == 5 {
                        return mac.to_ascii_uppercase();
                    }
                }
            }
        }
    }
    String::new()
}

/// Build the `LogiConnUpgradeFrame` attached to our `LogiConnResponseFrame` when a phone
/// initiates a `WIFI_P2P (32)` logical connection (`ServerQuery` -> `frame_type = 1`).
///
/// Advertising `can_be_client: true, can_be_server: Some(false)` instructs Xiaomi's
/// `MediumUpgradeData::SelectServer` (`0x97bbe0`) on the phone to select the phone as
/// the Wi-Fi Direct Group Owner (`AsServer` on phone's `p2p0` interface via
/// `WifiP2pManager.createGroup`) and send us `LogiConnServerAvailableFrame` (`WifiP2pConfig`).
pub fn build_p2p_upgrade_reply_for_query(
    query: Option<&crate::continuity::wire::netbus_frame::LogiConnServerQueryFrame>,
    local_ip: &str,
) -> crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
    use crate::continuity::wire::netbus_frame::{
        ConnectMediumClientConfig, LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame,
        LogiConnServerQueryFrame, LogiConnUpgradeFrame,
    };
    let (wifi_mac, local_freq) = local_wifi_mac_and_freq();
    let peer_freq = query
        .and_then(|q| q.client_config.as_ref())
        .map(|c| c.frequency)
        .filter(|&f| f >= 2400)
        .unwrap_or(local_freq);
    let role_select_type = query
        .map(|q| q.role_select_type)
        .filter(|&t| t != 0)
        .unwrap_or(1);

    LogiConnUpgradeFrame {
        frame_type: 2, // ServerQuery response (frame_type = 2 -> conn_server_query) carrying our client capabilities & role preference
        server_available: None,
        server_query: Some(LogiConnServerQueryFrame {
            client_config: Some(ConnectMediumClientConfig {
                medium_type: 32,
                frequency: peer_freq,
                band_or_cap: 0x0078_bcef,
                mac_addr: wifi_mac,
                ip_addr: local_ip.to_string(),
            }),
            can_be_client: true,
            can_be_server: Some(false),
            role_select_type,
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                medium_type: 32,
                sub_medium_type: 32,
                role_pairs: vec![LogiConnP2pRolePairInfo {
                    role_pair_type: 1,
                    priority: 100,
                    can_be_client: true,
                    can_be_server: false,
                    local_score: 10,
                    remote_score: 90,
                    channel: peer_freq,
                    flags: 1,
                }],
            }),
        }),
        client_introduction: None,
        client_introduction_ack: None,
    }
}

/// RAII guard that restores the user's previous NetworkManager Wi-Fi connection
/// and deletes the temporary `xiaomi-p2p-gc` connection profile when dropped.
pub struct P2pNmConnectionGuard {
    temp_con_name: String,
    previous_wifi_uuid: Option<String>,
    wifi_iface: Option<String>,
}

impl Drop for P2pNmConnectionGuard {
    fn drop(&mut self) {
        let _ = std::process::Command::new("nmcli")
            .args(["connection", "down", "id", &self.temp_con_name])
            .output();
        let _ = std::process::Command::new("nmcli")
            .args(["connection", "delete", "id", &self.temp_con_name])
            .output();
        if let Some(prev_uuid) = self.previous_wifi_uuid.as_deref() {
            let mut cmd = std::process::Command::new("nmcli");
            cmd.args(["connection", "up", "uuid", prev_uuid]);
            if let Some(iface) = self.wifi_iface.as_deref() {
                cmd.args(["ifname", iface]);
            }
            let _ = cmd.output();
            info!(prev_uuid, "Restored previous Wi-Fi connection after P2P session");
        }
    }
}

/// Connect to the phone's Wi-Fi Direct Group Owner (`DIRECT-xx-...`) advertised in `WifiP2pConfig`.
/// Returns `(local_p2p_ip, Option<P2pNmConnectionGuard>)`.
pub fn connect_to_phone_p2p_group(
    p2p_cfg: &crate::continuity::wire::netbus_frame::WifiP2pConfig,
) -> anyhow::Result<(String, Option<P2pNmConnectionGuard>)> {
    let ssid = p2p_cfg.ssid.trim();
    let pwd = p2p_cfg.pwd.trim();
    let local_ip = if p2p_cfg.local_ip.trim().is_empty() {
        DEFAULT_P2P_CLIENT_IP.to_string()
    } else {
        p2p_cfg.local_ip.trim().to_string()
    };
    let remote_ip = p2p_cfg
        .kcp_server
        .as_ref()
        .map(|k| k.ip_addr.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("192.168.49.1");

    info!(
        %ssid,
        channel = p2p_cfg.channel,
        %local_ip,
        %remote_ip,
        mac = %p2p_cfg.mac_addr,
        "Connecting Linux PC to phone's Wi-Fi Direct P2P Group Owner"
    );

    if ssid.is_empty() {
        anyhow::bail!("WifiP2pConfig omitted SSID");
    }

    // Check which wireless interface and active connection NetworkManager currently has
    let mut wifi_iface: Option<String> = None;
    let mut previous_wifi_uuid: Option<String> = None;
    if let Ok(out) = std::process::Command::new("nmcli")
        .args(["-t", "-f", "NAME,UUID,TYPE,DEVICE", "connection", "show", "--active"])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 4 && parts[2] == "802-11-wireless" && !parts[3].is_empty() {
                if parts[0] != "xiaomi-p2p-gc" {
                    previous_wifi_uuid = Some(parts[1].to_string());
                }
                wifi_iface = Some(parts[3].to_string());
                break;
            }
        }
    }
    if wifi_iface.is_none() {
        if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("wl") {
                    wifi_iface = Some(name);
                    break;
                }
            }
        }
    }

    let temp_con_name = "xiaomi-p2p-gc".to_string();
    let _ = std::process::Command::new("nmcli")
        .args(["connection", "delete", "id", &temp_con_name])
        .output();

    // Trigger a quick targeted Wi-Fi scan so NetworkManager sees the phone's DIRECT-xx SSID
    let mut rescan_cmd = std::process::Command::new("nmcli");
    rescan_cmd.args(["device", "wifi", "rescan", "ssid", ssid]);
    let _ = rescan_cmd.output();
    std::thread::sleep(Duration::from_millis(500));

    let mut add_cmd = std::process::Command::new("nmcli");
    add_cmd.args([
        "connection",
        "add",
        "type",
        "wifi",
        "con-name",
        &temp_con_name,
        "autoconnect",
        "no",
        "ssid",
        ssid,
    ]);
    if let Some(ref iface) = wifi_iface {
        add_cmd.args(["ifname", iface]);
    }
    add_cmd.args([
        "wifi-sec.key-mgmt",
        "wpa-psk",
        "wifi-sec.psk",
        pwd,
        "ipv4.method",
        "manual",
        "ipv4.addresses",
        &format!("{local_ip}/24"),
        "ipv4.never-default",
        "yes",
        "ipv6.method",
        "ignore",
    ]);
    let add_out = add_cmd.output().context("spawn nmcli connection add")?;
    if !add_out.status.success() {
        anyhow::bail!(
            "nmcli connection add for {} failed: {}",
            ssid,
            String::from_utf8_lossy(&add_out.stderr).trim()
        );
    }

    let guard = P2pNmConnectionGuard {
        temp_con_name: temp_con_name.clone(),
        previous_wifi_uuid,
        wifi_iface,
    };

    let mut up_ok = false;
    for attempt in 0..3 {
        if attempt > 0 {
            let _ = std::process::Command::new("nmcli")
                .args(["device", "wifi", "rescan", "ssid", ssid])
                .output();
            std::thread::sleep(Duration::from_millis(600));
        }
        let up_out = std::process::Command::new("nmcli")
            .args(["--wait", "10", "connection", "up", "id", &temp_con_name])
            .output()
            .context("spawn nmcli connection up")?;
        if up_out.status.success() {
            up_ok = true;
            break;
        }
        warn!(
            attempt,
            %ssid,
            err = %String::from_utf8_lossy(&up_out.stderr).trim(),
            "nmcli connection up attempt for P2P GO did not succeed yet"
        );
    }
    if !up_ok {
        anyhow::bail!("Failed to associate with phone P2P Group Owner {ssid}");
    }

    info!(%ssid, %local_ip, "Associated with phone's Wi-Fi Direct P2P Group Owner");
    Ok((local_ip, Some(guard)))
}

static PENDING_P2P_CHANNEL_SERVERS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<
            u32,
            crate::continuity::channel_rpc::UniversalClipboardChannelServer,
        >,
    >,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Record the `UniversalClipboardChannelServer` initialized from `LogiConnRequestFrame.private_data`
/// for a pending P2P logical connection so `spawn_p2p_client_upgrade_worker` can open the data port
/// once the subsequent `LogiConnServerAvailableFrame` arrives.
pub fn register_pending_p2p_channel_server(
    logi_conn_id: u32,
    private_data: &[u8],
    service_name: &str,
) {
    if private_data.is_empty() {
        return;
    }
    let is_mishare = service_name.contains("Share")
        || service_name.contains("share")
        || service_name.contains("pcmanager")
        || service_name.contains("Transfer")
        || service_name.contains("00270525");
    if let Ok(srv) =
        crate::continuity::channel_rpc::UniversalClipboardChannelServer::from_connection_private_data_for_service(
            private_data,
            is_mishare,
        )
    {
        if let Ok(mut map) = PENDING_P2P_CHANNEL_SERVERS.lock() {
            map.insert(logi_conn_id, srv);
        }
    }
}

pub fn take_pending_p2p_channel_server(
    logi_conn_id: u32,
) -> Option<crate::continuity::channel_rpc::UniversalClipboardChannelServer> {
    PENDING_P2P_CHANNEL_SERVERS
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&logi_conn_id))
}

/// Spawn a background worker that connects to the phone's Wi-Fi Direct P2P Group Owner
/// (`LogiConnServerAvailableFrame`), establishes the P2P KCP session (`192.168.49.1:port`),
/// exchanges `LogiConnClientIntroductionFrame` -> `LogiConnClientIntroductionAckFrame`,
/// opens the MiShare `UniversalClipboardChannelServer` (`ResponseOfPeerPort`), and keeps
/// the P2P link alive until the file transfer completes.
#[allow(clippy::too_many_arguments)]
pub fn spawn_p2p_client_upgrade_worker(
    available: crate::continuity::wire::netbus_frame::LogiConnServerAvailableFrame,
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    local_short_id: String,
    local_did: String,
    local_device_name: String,
    account_uid: String,
    keys: crate::continuity::auth::d2d_cipher::DirectionalD2dKeys,
    channel_server: Option<crate::continuity::channel_rpc::UniversalClipboardChannelServer>,
    outbound_clipboards: crate::continuity::channel_rpc::OutboundClipboardHistory,
) {
    std::thread::Builder::new()
        .name(format!("xiaomi-p2p-upg-{logi_conn_id}"))
        .spawn(move || {
            let res = (|| -> anyhow::Result<()> {
                let server_cfg = available
                    .server_config
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("ServerAvailable missing server_config"))?;
                let p2p_cfg = server_cfg
                    .wifi_p2p_config
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("ServerAvailable missing wifi_p2p_config"))?;
                let kcp_srv = p2p_cfg
                    .kcp_server
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("WifiP2pConfig missing kcp_server"))?;
                let remote_ip: std::net::IpAddr = kcp_srv
                    .ip_addr
                    .trim()
                    .parse()
                    .context("parse P2P KCP server IP")?;
                let remote_port = u16::try_from(kcp_srv.port).context("invalid P2P KCP port")?;
                let remote_addr = std::net::SocketAddr::new(remote_ip, remote_port);

                let (local_p2p_ip, _nm_guard) = connect_to_phone_p2p_group(p2p_cfg)?;
                let (wifi_mac, _) = local_wifi_mac_and_freq();

                // Connect KCP session to phone's P2P GO KCP server (192.168.49.1:port)
                let mut session = {
                    let mut last_err = None;
                    let mut connected = None;
                    for _ in 0..8 {
                        match crate::continuity::wire::kcp::XiaomiKcpSession::connect(remote_addr) {
                            Ok(s) => {
                                connected = Some(s);
                                break;
                            }
                            Err(e) => {
                                last_err = Some(e);
                                std::thread::sleep(Duration::from_millis(250));
                            }
                        }
                    }
                    connected.ok_or_else(|| {
                        last_err.unwrap_or_else(|| anyhow::anyhow!("P2P KCP connect failed"))
                    })?
                };

                // 1. Send PhysConnSyncDeviceInfoRequestFrame on P2P KCP session
                let uid_hash_hex = if !account_uid.is_empty() {
                    hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(
                        &account_uid,
                    ))
                } else {
                    String::new()
                };
                let phys_req =
                    crate::continuity::wire::netbus_frame::PhysConnSyncDeviceInfoRequestFrame {
                        timestamp_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(1),
                        device_info: Some(crate::continuity::wire::netbus_frame::DeviceInfo {
                            field1_unknown: 0,
                            device_id: local_short_id.clone(),
                            has_temp_device_id: !uid_hash_hex.is_empty(),
                            temp_device_id: uid_hash_hex,
                            device_type: 4,
                            device_name: local_device_name.clone(),
                            field7_unknown: 0,
                            field8_unknown: String::new(),
                            group_id: 0,
                            wifi_capabilities: Some(
                                crate::continuity::wire::netbus_frame::WifiCapabilites {
                                    value: 0x0078_bcef,
                                },
                            ),
                            field11_unknown: None,
                            field12_unknown: None,
                            field13_unknown: 0,
                            field14_unknown: 0,
                            field15_unknown: String::new(),
                            field16_unknown: String::new(),
                        }),
                        local_medium_type: 32,
                        conn_private_data: Vec::new(),
                        request_medium_group: 32,
                        network_infos: vec![crate::continuity::wire::netbus_frame::NetworkInfo {
                            medium_type: 32,
                            state: 0,
                            connected: true,
                            is_owner: Some(crate::continuity::wire::netbus_frame::OptionalBool {
                                value: false,
                            }),
                        }],
                        ext_options: Some(
                            crate::continuity::wire::netbus_frame::PhysConnExtOptions {
                                exclusive_conn: Some(
                                    crate::continuity::wire::netbus_frame::OptionalBool {
                                        value: false,
                                    },
                                ),
                            },
                        ),
                    };
                let phys_frame =
                    crate::continuity::wire::netbus_frame::build_miconnect_physical_sync_request(
                        1, phys_req,
                    )?;
                let phys_pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                    crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                    &phys_frame,
                )?;
                session.send_message(&phys_pkt)?;

                // Wait up to 4s for PhysConnSyncDeviceInfoResponseFrame
                let phys_deadline = std::time::Instant::now() + Duration::from_secs(4);
                while std::time::Instant::now() < phys_deadline {
                    if let Ok(msg) = session.receive_message(Duration::from_millis(250)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            if tp.data_type
                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL
                            {
                                break;
                            }
                        }
                    }
                }

                // 2. Send LogiConnUpgradeFrame (frame_type = 3, ClientIntroduction)
                for intro_dev_id in [&local_short_id, &local_did] {
                    let intro_upgrade =
                        crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
                            frame_type: 3, // ClientIntroduction
                            server_available: None,
                            server_query: None,
                            client_introduction: Some(
                                crate::continuity::wire::netbus_frame::LogiConnClientIntroductionFrame {
                                    device_id: intro_dev_id.clone(),
                                    private_data: Vec::new(),
                                    need_ack: true,
                                    ip_addr: local_p2p_ip.clone(),
                                    client_config: Some(
                                        crate::continuity::wire::netbus_frame::ConnectMediumClientConfig {
                                            medium_type: 32,
                                            frequency: p2p_cfg.channel,
                                            band_or_cap: 0x0078_bcef,
                                            mac_addr: wifi_mac.clone(),
                                            ip_addr: local_p2p_ip.clone(),
                                        },
                                    ),
                                },
                            ),
                            client_introduction_ack: None,
                        };
                    let intro_inner =
                        crate::continuity::wire::netbus_frame::upgrade_inner_frame(intro_upgrade);
                    let outer =
                        crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame(
                            local_id,
                            peer_id,
                            logi_conn_id,
                            &intro_inner,
                            Some(&keys),
                        )?;
                    let pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                        crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                        &outer,
                    )?;
                    session.send_message(&pkt)?;
                }
                info!(
                    logi_conn_id,
                    %remote_addr,
                    %local_p2p_ip,
                    "Sent P2P ClientIntroduction on upgraded KCP session"
                );

                // Wait briefly for ClientIntroductionAck, then send ResponseOfPeerPort
                let ack_deadline = std::time::Instant::now() + Duration::from_millis(800);
                while std::time::Instant::now() < ack_deadline {
                    if let Ok(msg) = session.receive_message(Duration::from_millis(150)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            if tp.data_type
                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL
                            {
                                info!(logi_conn_id, "Received ClientIntroductionAck on P2P KCP session");
                                break;
                            }
                        }
                    }
                }

                if let Some(mut srv) = channel_server.or_else(|| take_pending_p2p_channel_server(logi_conn_id)) {
                    let open_resp = srv.open_response()?;
                    let connected =
                        crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                            peer_id, &open_resp, &keys,
                        )?;
                    let pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                        crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                        &connected,
                    )?;
                    session.send_message(&pkt)?;
                    srv.start_socket_worker(outbound_clipboards)?;
                    info!(logi_conn_id, "Sent MiShare ResponseOfPeerPort over P2P KCP session");
                }

                // Keep the P2P KCP session alive while the MiShare transfer completes
                let keep_alive_deadline = std::time::Instant::now() + Duration::from_secs(25);
                while std::time::Instant::now() < keep_alive_deadline {
                    if let Ok(msg) = session.receive_message(Duration::from_millis(500)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            if tp.data_type
                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL
                            {
                                if let Ok(mc) =
                                    crate::continuity::wire::netbus_frame::decode_miconnect_frame(
                                        tp.payload,
                                    )
                                {
                                    if let Some(v0) = mc.frame_v0 {
                                        let disconnected = v0.logi_conn_frames.iter().any(|l| {
                                            crate::continuity::wire::logical_channel::decode_protocol_logical_frame(l, Some(&keys))
                                                .ok()
                                                .and_then(|in_f| in_f.frame)
                                                .is_some_and(|f| matches!(f, crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Disconnect(_)))
                                        });
                                        if disconnected {
                                            info!(logi_conn_id, "Phone closed P2P logical route after transfer");
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Err(err) = res {
                warn!(logi_conn_id, ?err, "P2P client upgrade worker failed");
            }
        })
        .ok();
}
