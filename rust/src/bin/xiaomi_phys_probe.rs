//! Safe Xiaomi `wifi_lan1` physical-connection probe.
//!
//! The command loads the already enrolled PC identity, passively discovers
//! Lyra peers, sends the recovered physical device-info sync request over the
//! AppData-advertised UDP/KCP endpoint, and accepts only a canonical matching
//! sync response. It deliberately stops before logical-channel authentication.
//! No account identifier, certificate, device id, address, raw packet, or
//! clipboard content is printed.

use anyhow::{bail, Context};
use clipboard_sync_native::{
    continuity::{
        discovery::mdns as discovery,
        identity::{
            bootstrap::{load_enrolled_identity, BootstrapPaths},
            profile::{LinuxDeviceProfile, LinuxHardwareDescriptor},
        },
        wire::{
            kcp::XiaomiKcpSession,
            netbus_frame::{
                build_miconnect_physical_keep_alive_response, build_miconnect_physical_sync_request,
                decode_miconnect_frame, phys_conn_frame, DeviceInfo, NetworkInfo, OptionalBool,
                PhysConnExtOptions, PhysConnFrameType, PhysConnSyncDeviceInfoRequestFrame,
                WifiCapabilites, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
            },
            trans_packet::{decode_trans_packet, encode_trans_packet},
        },
    },
    host::config::AppConfig,
};
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::HashSet,
    fmt,
    net::SocketAddr,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

const WIFI_LAN1_MEDIUM_TYPE: u32 = 0x100;
const WIFI_LAN_MEDIUM_GROUP: u32 = 0x80;

#[derive(Debug, Clone, Copy)]
struct Options {
    scan_timeout: Duration,
    response_timeout: Duration,
    keep_alive_observation: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            scan_timeout: Duration::from_secs(5),
            response_timeout: Duration::from_secs(8),
            keep_alive_observation: Duration::from_secs(12),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailure {
    EncodeRequest,
    EncodeEnvelope,
    OpenTransport,
    SendRequest,
    ReceiveTransport,
    Timeout {
        received_datagrams: u64,
        peer_acknowledged: bool,
    },
    DecodeEnvelope,
    UnexpectedDataType,
    DecodeFrame,
    NonPhysicalFrame,
    UnknownFrameType,
    UnexpectedFrame,
    MissingDeviceInfo,
    PeerRejectedPhysicalSync(u32),
    MissingKeepAlive,
    EncodeKeepAliveResponse,
    SendKeepAliveResponse,
}

impl fmt::Display for ProbeFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EncodeRequest => formatter.write_str("无法编码物理设备信息请求"),
            Self::EncodeEnvelope => formatter.write_str("无法编码小米 TransPack 传输帧"),
            Self::OpenTransport => formatter.write_str("无法建立 UDP/KCP 传输"),
            Self::SendRequest => formatter.write_str("无法发送物理设备信息请求"),
            Self::ReceiveTransport => formatter.write_str("接收 UDP/KCP 数据时失败"),
            Self::Timeout {
                received_datagrams,
                peer_acknowledged,
            } => write!(
                formatter,
                "等待物理响应超时（收到 {received_datagrams} 个回包，KCP 已确认请求：{}）",
                if *peer_acknowledged { "是" } else { "否" }
            ),
            Self::DecodeEnvelope => formatter.write_str("收到无效的小米 TransPack 传输帧"),
            Self::UnexpectedDataType => formatter.write_str("收到非物理协议类型的数据"),
            Self::DecodeFrame => formatter.write_str("收到无效的 MiConnect 物理帧"),
            Self::NonPhysicalFrame => formatter.write_str("收到的 MiConnect 帧不含物理连接消息"),
            Self::UnknownFrameType => formatter.write_str("物理响应使用未知帧类型"),
            Self::UnexpectedFrame => formatter.write_str("物理握手阶段收到非预期帧"),
            Self::MissingDeviceInfo => formatter.write_str("物理同步响应缺少设备信息"),
            Self::PeerRejectedPhysicalSync(code) => {
                write!(formatter, "小米设备拒绝物理信息同步（结果码 {code}）")
            }
            Self::MissingKeepAlive => formatter.write_str("物理连接建立后未收到保活请求"),
            Self::EncodeKeepAliveResponse => formatter.write_str("无法编码物理保活响应"),
            Self::SendKeepAliveResponse => formatter.write_str("无法发送物理保活响应"),
        }
    }
}

impl std::error::Error for ProbeFailure {}

fn main() -> anyhow::Result<()> {
    let options = parse_options()?;
    let data_dir = default_data_dir()?;
    let config = AppConfig::load_or_default(data_dir.clone());
    let paths = BootstrapPaths::for_data_dir(&data_dir);
    let profile =
        LinuxDeviceProfile::load_or_create(&paths.profile, &LinuxHardwareDescriptor::detect())
            .context("load Linux Xiaomi device profile")?;
    let identity = load_enrolled_identity(&data_dir)
        .context("load enrolled Xiaomi PC identity before physical probe")?;
    if identity.did != profile.device_id_hash_base64() {
        bail!("local Xiaomi profile and enrolled certificate identity do not match");
    }

    println!("本机小米 PC 身份：已就绪");
    println!("正在被动发现设备（{} 秒）…", options.scan_timeout.as_secs());
    let devices = discovery::scan_once(options.scan_timeout).context("scan Xiaomi Lyra peers")?;
    let endpoints = unique_kcp_endpoints(&devices);
    println!(
        "发现 {} 台设备，得到 {} 个 KCP 候选端点。",
        devices.len(),
        endpoints.len()
    );
    if endpoints.is_empty() {
        bail!("未发现带 wifi_lan1 KCP 地址的小米设备");
    }

    let request = make_request(&config, profile.did(), identity.device_type)?;
    let mut failures = Vec::new();
    for (index, endpoint) in endpoints.into_iter().enumerate() {
        let attempt = index + 1;
        println!("正在尝试物理握手 {attempt}…");
        match probe_endpoint(
            endpoint,
            &request,
            options.response_timeout,
            options.keep_alive_observation,
        ) {
            Ok(keep_alive_count) => {
                println!("物理连接设备识别成功：已收到匹配的小米设备信息同步响应。");
                println!("物理连接保活成功：已应答 {keep_alive_count} 次小米保活请求。");
                println!("下一阶段：建立逻辑通道并执行 DeviceAuth/同账号认证。");
                return Ok(());
            }
            Err(error) => {
                // ProbeFailure never embeds endpoint, identity or payload data.
                println!("物理握手 {attempt} 未完成：{error}");
                failures.push(error);
            }
        }
    }

    bail!(
        "所有 {} 个 KCP 候选端点均未返回有效的小米物理同步响应",
        failures.len()
    )
}

fn parse_options() -> anyhow::Result<Options> {
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scan-seconds" => {
                let value = args
                    .next()
                    .context("--scan-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --scan-seconds")?;
                options.scan_timeout = Duration::from_secs(value.clamp(1, 60));
            }
            "--response-seconds" => {
                let value = args
                    .next()
                    .context("--response-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --response-seconds")?;
                options.response_timeout = Duration::from_secs(value.clamp(1, 60));
            }
            "--keep-alive-seconds" => {
                let value = args
                    .next()
                    .context("--keep-alive-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --keep-alive-seconds")?;
                options.keep_alive_observation = Duration::from_secs(value.clamp(3, 120));
            }
            "--help" | "-h" => {
                println!(
                    "用法: cargo run --bin xiaomi_phys_probe -- [--scan-seconds N] [--response-seconds N] [--keep-alive-seconds N]"
                );
                std::process::exit(0);
            }
            _ => bail!("unknown argument {arg}"),
        }
    }
    Ok(options)
}

fn default_data_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/share/clipboard-sync"))
}

fn unique_kcp_endpoints(devices: &[discovery::DiscoveredXiaomiDevice]) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    for endpoint in devices
        .iter()
        .flat_map(discovery::DiscoveredXiaomiDevice::kcp_socket_addresses)
    {
        let unusable_link_local_v6 = match endpoint {
            SocketAddr::V6(address) => {
                address.ip().is_unicast_link_local() && address.scope_id() == 0
            }
            SocketAddr::V4(_) => false,
        };
        if !unusable_link_local_v6 && seen.insert(endpoint) {
            endpoints.push(endpoint);
        }
    }
    // Prefer IPv4 because current `wifi_lan1` traces use the interface IPv4
    // address and link-local IPv6 may require a scope id unavailable in mDNS.
    endpoints.sort_by_key(|endpoint| endpoint.is_ipv6());
    endpoints
}

fn make_request(
    config: &AppConfig,
    device_id: &str,
    device_type: u32,
) -> anyhow::Result<PhysConnSyncDeviceInfoRequestFrame> {
    let timestamp_ms = chrono::Utc::now().timestamp_millis();
    if timestamp_ms <= 0 {
        bail!("system clock is not valid for Xiaomi physical handshake");
    }

    Ok(PhysConnSyncDeviceInfoRequestFrame {
        timestamp_ms: timestamp_ms as u64,
        device_info: Some(DeviceInfo {
            field1_unknown: 0,
            device_id: device_id.to_owned(),
            has_temp_device_id: false,
            temp_device_id: String::new(),
            device_type,
            device_name: config.device_name.clone(),
            field7_unknown: 0,
            field8_unknown: String::new(),
            group_id: 0,
            // Native DeviceBasicInfo always materializes this nested message;
            // zero truthfully advertises no Xiaomi-specific Wi-Fi capability.
            wifi_capabilities: Some(WifiCapabilites { value: 0 }),
            field11_unknown: None,
            field12_unknown: None,
            field13_unknown: 0,
            field14_unknown: 0,
            field15_unknown: String::new(),
            field16_unknown: String::new(),
        }),
        local_medium_type: WIFI_LAN1_MEDIUM_TYPE,
        conn_private_data: Vec::new(),
        request_medium_group: WIFI_LAN_MEDIUM_GROUP,
        network_infos: vec![NetworkInfo {
            medium_type: WIFI_LAN1_MEDIUM_TYPE,
            state: 0,
            connected: true,
            is_owner: Some(OptionalBool { value: false }),
        }],
        ext_options: Some(PhysConnExtOptions {
            exclusive_conn: Some(OptionalBool { value: false }),
        }),
    })
}

fn linux_monotonic_ms() -> Option<u64> {
    // Android's `base_tools::SystemTimeMillis` uses a monotonic/boot-time
    // clock, as confirmed by live heartbeat frames. `/proc/uptime` gives the
    // equivalent Linux clock domain without adding an FFI dependency.
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds = uptime.split_whitespace().next()?.parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some((seconds * 1_000.0) as u64)
}

fn random_nonzero_u32() -> u32 {
    loop {
        let value = OsRng.next_u32();
        if value != 0 {
            return value;
        }
    }
}

fn probe_endpoint(
    endpoint: SocketAddr,
    request: &PhysConnSyncDeviceInfoRequestFrame,
    response_timeout: Duration,
    keep_alive_observation: Duration,
) -> Result<u32, ProbeFailure> {
    let local_phys_conn_id = random_nonzero_u32();
    let protobuf = build_miconnect_physical_sync_request(local_phys_conn_id, request.clone())
        .map_err(|_| ProbeFailure::EncodeRequest)?;
    let packet = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &protobuf)
        .map_err(|_| ProbeFailure::EncodeEnvelope)?;
    let mut session =
        XiaomiKcpSession::connect(endpoint).map_err(|_| ProbeFailure::OpenTransport)?;
    session
        .send_message(&packet)
        .map_err(|_| ProbeFailure::SendRequest)?;

    let response_deadline = Instant::now() + response_timeout;
    let mut keep_alive_deadline = None;
    let mut keep_alive_count = 0u32;
    let mut non_physical_count = 0u32;

    loop {
        let messages = session
            .poll_messages()
            .map_err(|_| ProbeFailure::ReceiveTransport)?;
        for bytes in messages {
            let packet = decode_trans_packet(&bytes).map_err(|_| ProbeFailure::DecodeEnvelope)?;
            // Once physically connected, a peer may concurrently begin logical
            // work. Keep those messages observable for protocol recovery while
            // preserving this probe's physical-only success criterion.
            if packet.data_type != TRANS_DATA_TYPE_PHYSICAL_PROTOCOL {
                non_physical_count = non_physical_count.saturating_add(1);
                if let Ok(directory) = std::env::var("XIAOMI_PROBE_CAPTURE_DIR") {
                    let directory = PathBuf::from(directory);
                    let _ = std::fs::create_dir_all(&directory);
                    let filename = format!(
                        "packet_{non_physical_count:04}_type_{}.bin",
                        packet.data_type
                    );
                    let _ = std::fs::write(directory.join(filename), packet.payload);
                }
                if std::env::var_os("XIAOMI_PROBE_DEBUG").is_some() {
                    if packet.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                        match decode_miconnect_frame(packet.payload) {
                            Ok(frame) => {
                                let logical = frame
                                    .frame_v0
                                    .map(|v0| v0.logi_conn_frames)
                                    .unwrap_or_default();
                                eprintln!(
                                    "observed {} logical frame(s): {}",
                                    logical.len(),
                                    logical
                                        .iter()
                                        .map(|frame| format!(
                                            "local={} remote={} conn={:08X} encrypted={} bytes={}",
                                            frame.local_id,
                                            frame.remote_id,
                                            frame.logi_conn_id,
                                            frame.encrypt,
                                            frame.data.len()
                                        ))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                );
                            }
                            Err(error) => {
                                eprintln!("logical MiConnect strict decode failed: {error:#}")
                            }
                        }
                    } else {
                        eprintln!(
                            "observed Xiaomi TransPack type {} payload ({} bytes)",
                            packet.data_type,
                            packet.payload.len()
                        );
                    }
                }
                if keep_alive_deadline.is_some() {
                    continue;
                }
                return Err(ProbeFailure::UnexpectedDataType);
            }
            let frame = decode_miconnect_frame(packet.payload).map_err(|error| {
                if let Ok(path) = std::env::var("XIAOMI_PROBE_CAPTURE_BAD_FRAME") {
                    let _ = std::fs::write(path, packet.payload);
                }
                if std::env::var_os("XIAOMI_PROBE_DEBUG").is_some() {
                    eprintln!("MiConnect strict decode failed: {error:#}");
                }
                ProbeFailure::DecodeFrame
            })?;
            let physical = frame
                .frame_v0
                .and_then(|v0| v0.phys_conn_frame)
                .ok_or(ProbeFailure::NonPhysicalFrame)?;
            let frame_type = PhysConnFrameType::try_from(physical.frame_type)
                .map_err(|_| ProbeFailure::UnknownFrameType)?;
            match (frame_type, physical.frame) {
                (
                    PhysConnFrameType::SyncDeviceInfoResponse,
                    Some(phys_conn_frame::Frame::SyncDeviceInfoResponse(response)),
                ) if keep_alive_deadline.is_none() => {
                    if response.result_code != 0 {
                        return Err(ProbeFailure::PeerRejectedPhysicalSync(response.result_code));
                    }
                    if response.device_info.is_none() {
                        return Err(ProbeFailure::MissingDeviceInfo);
                    }
                    // `physical.phys_conn_id` is the peer's local id. A full
                    // logical-session implementation retains it separately
                    // from `local_phys_conn_id`; this probe only verifies the
                    // lifetime of the already established KCP session.
                    let _remote_phys_conn_id = physical.phys_conn_id;
                    keep_alive_deadline = Some(Instant::now() + keep_alive_observation);
                }
                (
                    PhysConnFrameType::KeepAliveRequest,
                    Some(phys_conn_frame::Frame::KeepAliveRequest(request)),
                ) if keep_alive_deadline.is_some() => {
                    let now_ms =
                        linux_monotonic_ms().ok_or(ProbeFailure::EncodeKeepAliveResponse)?;
                    let response = build_miconnect_physical_keep_alive_response(&request, now_ms)
                        .map_err(|_| ProbeFailure::EncodeKeepAliveResponse)?;
                    let response =
                        encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)
                            .map_err(|_| ProbeFailure::EncodeKeepAliveResponse)?;
                    session
                        .send_message(&response)
                        .map_err(|_| ProbeFailure::SendKeepAliveResponse)?;
                    keep_alive_count = keep_alive_count.saturating_add(1);
                }
                // A response can arrive if a future version of this probe also
                // emits heartbeats. It is safe to ignore while observing.
                (
                    PhysConnFrameType::KeepAliveResponse,
                    Some(phys_conn_frame::Frame::KeepAliveResponse(_)),
                ) if keep_alive_deadline.is_some() => {}
                _ => return Err(ProbeFailure::UnexpectedFrame),
            }
        }

        let now = Instant::now();
        if let Some(deadline) = keep_alive_deadline {
            if now >= deadline {
                return if keep_alive_count == 0 {
                    Err(ProbeFailure::MissingKeepAlive)
                } else {
                    Ok(keep_alive_count)
                };
            }
        } else if now >= response_deadline {
            return Err(ProbeFailure::Timeout {
                received_datagrams: session.received_datagrams(),
                peer_acknowledged: session.pending_send_segments() == 0,
            });
        }
        thread::sleep(Duration::from_millis(5));
    }
}
