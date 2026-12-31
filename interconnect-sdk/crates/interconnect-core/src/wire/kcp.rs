//! 小米 `wifi_lan1` UDP/KCP 同步传输。
//!
//! 当前 HyperOS MiLink 版本使用标准 KCP 线协议头与固定会话 ID（`0x12345678`）。
//! 动态 UDP 对端端口通过 Lyra mDNS `AppData` 链路地址 TLV 通告，mDNS SRV 端口并非 KCP 端点。
//!
//! 本模块刻意止步于可靠 KCP 消息交付。活跃的 KCP 套接字**不**等同于已认证的小米连接：
//! 应用载荷在获得信任前，仍须完成物理 NetBus 握手、逻辑通道握手与设备身份校验。

use crate::transport::p2p::TransferRateCoordinator;
use anyhow::{bail, Context};
use kcp::{get_conv, get_sn, Error as KcpError, Kcp, KCP_OVERHEAD};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod packet_info;
mod bulk_control;
mod channel_ports;
#[cfg(any(windows, test))]
mod mux;
mod telemetry;
pub(crate) use telemetry::StreamDirection;
use bulk_control::{
    BulkStreamController, BULK_STREAM_FAST_RESEND, BULK_STREAM_MIN_RTO_MS,
};
pub use bulk_control::{XiaomiKcpBulkStats, XIAOMI_KCP_STREAM_HIGH_WATERMARK};
use channel_ports::ChannelPortLease;

/// 小米原生 SDK 传入 `ikcp_create` 的固定 KCP 会话 ID。
pub const XIAOMI_KCP_CONV: u32 = 0x1234_5678;
/// 当前原生 SDK 配置的 MTU。
pub const XIAOMI_KCP_MTU: usize = 1400;
/// 小米配置的发送窗口大小。
pub const XIAOMI_KCP_SEND_WINDOW: u16 = 4096;
/// 小米配置的接收窗口大小。
pub const XIAOMI_KCP_RECEIVE_WINDOW: u16 = 4096;
/// 小米配置的最小重传超时（毫秒）。
pub const XIAOMI_KCP_MIN_RTO_MS: u32 = 190;
/// 标准 Rust KCP 兼容实现使用的轮询定时周期；因该 crate 未暴露小米的直接刷新接口，需要较短 tick。
pub const XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS: i32 = 10;
/// 还原自当前原生 SDK 的快速重传阈值参数。
pub const XIAOMI_KCP_FAST_RESEND: i32 = 10;
/// 单条重组后 NetBus 消息的防御性长度上限。
pub const MAX_XIAOMI_KCP_MESSAGE_LEN: usize = 1024 * 1024;
/// 单个 UDP 数据报的最大字节数。正常 KCP 分段不超过 MTU，但使用完整接收缓冲
/// 可避免在校验前截断异常或聚合的数据报。
const UDP_DATAGRAM_BUFFER_LEN: usize = 65_535;
/// 单次轮询最多读取的 UDP 数据报数量上限。
///
/// 达到上限时结束本轮读取以推进 KCP 定时器与消息重组，剩余数据报保留在内核接收缓冲中
/// 供下一轮继续消费，避免高速突发流量触发误报错中断会话。
const MAX_DATAGRAMS_PER_POLL: usize = 2_048;
/// 操作系统 UDP 套接字收发缓冲区目标大小（4 MiB）。
///
/// Windows Winsock 默认 UDP 缓冲区通常仅 8–64 KiB，单次 64 KiB 分片突发或窗口流水线
/// 极易触发 `WouldBlock` 退避或内核丢包（叠加 `min_rto_ms = 190` 造成长停顿）。
/// 若宿主受 `rmem_max`/`wmem_max` 等内核上限约束，设置会自动降级而不会使绑定失败。
const UDP_SOCKET_BUFFER_SIZE: usize = 4 * 1024 * 1024;
/// KCP 突发刷新时，非阻塞 UDP 套接字可能短暂返回 `EAGAIN`/`WouldBlock` 或 `ENOBUFS`（macOS XNU / Windows `WSAENOBUFS`）。
/// 若直接把该错误返回给 KCP 并不安全：crate 内部已推进刷新状态，随后会撕毁小米通道。
/// 因此在有界时间窗口内对同一原子数据报重试发送。
const UDP_SEND_RETRY_TIMEOUT: Duration = Duration::from_secs(1);
const UDP_SEND_RETRY_INTERVAL: Duration = Duration::from_millis(1);

/// 线兼容的 KCP 配置参数。
///
/// 小米私有分支额外提供了初始/最小 cwnd、最大 RTO、ssthresh、GSO 与直接刷新控制，
/// 标准 Rust crate 未暴露这些参数；相关差异在下方明确体现而非强行伪装一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XiaomiKcpConfig {
    pub mtu: usize,
    pub send_window: u16,
    pub receive_window: u16,
    pub nodelay: bool,
    pub update_interval_ms: i32,
    pub fast_resend: i32,
    pub disable_congestion_control: bool,
    pub min_rto_ms: u32,
}

impl Default for XiaomiKcpConfig {
    fn default() -> Self {
        Self {
            mtu: XIAOMI_KCP_MTU,
            send_window: XIAOMI_KCP_SEND_WINDOW,
            receive_window: XIAOMI_KCP_RECEIVE_WINDOW,
            nodelay: true,
            // 小米分支使用 interval=5000 但在发送时调用自定义直接刷新；标准 crate 需要短定时器。
            update_interval_ms: XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
            fast_resend: XIAOMI_KCP_FAST_RESEND,
            // 小米显式设置初始 cwnd=32；标准 crate 初始 cwnd 为 0 且无设置接口，
            // 关闭拥塞控制门控是发出首个数据包的最接近线兼容方案。
            disable_congestion_control: true,
            min_rto_ms: XIAOMI_KCP_MIN_RTO_MS,
        }
    }
}

fn configure_kcp<O: Write>(kcp: &mut Kcp<O>, config: XiaomiKcpConfig) -> anyhow::Result<()> {
    if config.send_window == 0 || config.receive_window == 0 {
        bail!("Xiaomi KCP windows must be non-zero");
    }
    if config.mtu <= KCP_OVERHEAD {
        bail!(
            "Xiaomi KCP MTU {} is not larger than its {}-byte header",
            config.mtu,
            KCP_OVERHEAD
        );
    }

    kcp.set_mtu(config.mtu)
        .context("configure Xiaomi KCP MTU")?;
    kcp.set_wndsize(config.send_window, config.receive_window);
    kcp.set_nodelay(
        config.nodelay,
        config.update_interval_ms,
        config.fast_resend,
        config.disable_congestion_control,
    );
    // `set_nodelay` 会覆盖 `rx_minrto`，因此必须在之后再应用小米的显式参数。
    kcp.set_rx_minrto(config.min_rto_ms);
    Ok(())
}

#[derive(Debug, Default)]
struct UdpTransportCounters {
    attempted_datagrams: AtomicU64,
    attempted_udp_bytes: AtomicU64,
    sent_datagrams: AtomicU64,
    sent_udp_bytes: AtomicU64,
    send_errors: AtomicU64,
    sent_ack_segments: AtomicU64,
    sent_push_segments: AtomicU64,
    sent_other_segments: AtomicU64,
}

/// 单条小米传输会话的脱敏 UDP/KCP 线路计数器。
///
/// 刻意排除端点地址与报文内容，使诊断输出不会泄露设备身份或局域网拓扑。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XiaomiKcpTransportStats {
    pub attempted_datagrams: u64,
    pub attempted_udp_bytes: u64,
    pub sent_datagrams: u64,
    pub sent_udp_bytes: u64,
    pub send_errors: u64,
    pub sent_ack_segments: u64,
    pub sent_push_segments: u64,
    pub sent_other_segments: u64,
    pub received_datagrams: u64,
    pub received_udp_bytes: u64,
    pub pending_send_segments: usize,
}

#[derive(Debug)]
enum UdpOutputTarget {
    Connected(UdpSocket),
    #[cfg(any(windows, test))]
    SharedTo {
        socket: Arc<UdpSocket>,
        peer: SocketAddr,
    },
}

#[derive(Debug)]
struct KcpUdpOutput {
    target: UdpOutputTarget,
    counters: Arc<UdpTransportCounters>,
}

impl Write for KcpUdpOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.counters
            .attempted_datagrams
            .fetch_add(1, Ordering::Relaxed);
        self.counters
            .attempted_udp_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        let sent = match retry_nonblocking_udp_send(|| match &self.target {
            UdpOutputTarget::Connected(socket) => socket.send(data),
            #[cfg(any(windows, test))]
            UdpOutputTarget::SharedTo { socket, peer } => socket.send_to(data, *peer),
        }) {
            Ok(sent) => sent,
            Err(error) => {
                self.counters.send_errors.fetch_add(1, Ordering::Relaxed);
                return Err(error);
            }
        };
        if sent != data.len() {
            self.counters.send_errors.fetch_add(1, Ordering::Relaxed);
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!(
                    "connected UDP socket sent only {sent} of {} KCP bytes",
                    data.len()
                ),
            ));
        }
        self.counters.sent_datagrams.fetch_add(1, Ordering::Relaxed);
        self.counters
            .sent_udp_bytes
            .fetch_add(sent as u64, Ordering::Relaxed);
        record_kcp_commands(data, &self.counters);
        Ok(sent)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 判断 UDP 发送错误是否属于内核发送缓冲短暂饱和，可通过有界退避重试恢复。
fn is_transient_udp_send_error(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ENOBUFS) {
        // macOS / BSD 在高速非阻塞 UDP 突发时返回 ENOBUFS（55）而非 WouldBlock。
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(10055) {
        // Windows Winsock WSAENOBUFS（10055）：套接字发送缓冲短暂耗尽。
        return true;
    }
    false
}

fn retry_nonblocking_udp_send<F>(mut send: F) -> io::Result<usize>
where
    F: FnMut() -> io::Result<usize>,
{
    let deadline = Instant::now() + UDP_SEND_RETRY_TIMEOUT;
    loop {
        match send() {
            Ok(sent) => return Ok(sent),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if is_transient_udp_send_error(&error) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "connected UDP socket remained unavailable for {:?}: {error}",
                            UDP_SEND_RETRY_TIMEOUT
                        ),
                    ));
                }
                thread::sleep(UDP_SEND_RETRY_INTERVAL.min(deadline - now));
            }
            Err(error) => return Err(error),
        }
    }
}

fn record_kcp_commands(mut datagram: &[u8], counters: &UdpTransportCounters) {
    while datagram.len() >= KCP_OVERHEAD {
        let command = datagram[4];
        let payload_len =
            u32::from_le_bytes([datagram[20], datagram[21], datagram[22], datagram[23]]) as usize;
        let Some(segment_len) = KCP_OVERHEAD.checked_add(payload_len) else {
            counters.sent_other_segments.fetch_add(1, Ordering::Relaxed);
            break;
        };
        if segment_len > datagram.len() {
            counters.sent_other_segments.fetch_add(1, Ordering::Relaxed);
            break;
        }
        match command {
            81 => counters.sent_push_segments.fetch_add(1, Ordering::Relaxed),
            82 => counters.sent_ack_segments.fetch_add(1, Ordering::Relaxed),
            _ => counters.sent_other_segments.fetch_add(1, Ordering::Relaxed),
        };
        datagram = &datagram[segment_len..];
    }
    if !datagram.is_empty() {
        counters.sent_other_segments.fetch_add(1, Ordering::Relaxed);
    }
}

/// KCP 发送等待的唤醒原因，用于在发送或排空期间即时响应对端发来的取消/错误控制帧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KcpSendWaitOutcome {
    /// 发送队列或流控槽位已满足条件，可继续发送。
    Ready,
    /// 收到了对端入站 KCP 消息，调用方应先消费并裁决控制帧。
    InboundPending,
    /// 调用方取消或通道准入已关闭。
    Cancelled,
}

enum KcpUdpInput {
    Connected {
        socket: UdpSocket,
        datagram_buffer: Vec<u8>,
        #[cfg(windows)]
        read_event: WinSockEvent,
    },
    #[cfg(any(windows, test))]
    Multiplexed {
        local_addr: SocketAddr,
        peer: SocketAddr,
        inbox: mux::SessionInboxGuard,
        drain_batch: Vec<Vec<u8>>,
    },
}

/// 已连接或分用 UDP 套接字之上的同步 KCP 状态机。
///
/// 采用同步设计，使调用方可在专用工作线程中独占状态机，无需跨 KCP 回调持有 Tokio 锁。
/// 底层套接字为非阻塞模式；等待报文或发送队列回落时通过内核就绪事件（`poll`/`WSAPoll`）
/// 或分用邮箱条件变量驱动，兼顾微秒级入站唤醒与毫秒级重传定时推进。
pub struct XiaomiKcpSession {
    input: KcpUdpInput,
    kcp: Kcp<KcpUdpOutput>,
    epoch: Instant,
    /// 本地日志专用随机号，同一会话的不同文件另有独立编号。
    pub(crate) log_id: u64,
    stream_metrics: Option<telemetry::StreamMetrics>,
    pending_messages: VecDeque<Vec<u8>>,
    transport_counters: Arc<UdpTransportCounters>,
    received_datagrams: u64,
    received_udp_bytes: u64,
    bulk_controller: Option<BulkStreamController>,
    rate_coordinator: Option<Arc<TransferRateCoordinator>>,
    receive_window: u16,
    // 在 UDP 套接字及分用路由守卫释放后才归还物理端口租约，移动业务会话也不会提前归还端口。
    _channel_port_lease: Option<Arc<ChannelPortLease>>,
}

/// 接收手机主动发起的 Xiaomi KCP 会话。
///
/// Linux / macOS 上每个对端使用独立的同端口已连接套接字隔离 KCP 状态机（IPv4 通配监听器
/// 同步保留对端联系的本机地址）；Windows 上受 Winsock `SO_REUSEADDR` 单播路由语义限制，
/// 统一由单监听套接字配合用户态分用器按对端 `SocketAddr` 隔离会话。
pub struct XiaomiKcpListener {
    socket: Arc<UdpSocket>,
    #[cfg(not(windows))]
    datagram_buffer: Vec<u8>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    capture_ipv4_destination: bool,
    #[cfg(any(windows, test))]
    demux: Option<mux::ListenerDemuxHandle>,
    // 置于 demux 与 socket 之后，确保底层套接字关闭后再归还端口租约。
    channel_port_lease: Option<Arc<ChannelPortLease>>,
}

impl XiaomiKcpListener {
    /// 绑定将写入 Lyra AppData `wifi_lan1` 链路地址 TLV 的 UDP 端点。
    pub fn bind(bind_addr: SocketAddr) -> anyhow::Result<Self> {
        Self::bind_with_reuse_timing(bind_addr, false)
    }

    fn bind_with_reuse_timing(bind_addr: SocketAddr, exclusive_initial: bool) -> anyhow::Result<Self> {
        let socket = bind_reusable_udp_with_initial_exclusivity(bind_addr, exclusive_initial)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let capture_ipv4_destination = bind_addr.is_ipv4() && bind_addr.ip().is_unspecified();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if capture_ipv4_destination {
            packet_info::enable(&socket)
                .context("enable inbound Xiaomi KCP destination-address capture")?;
        }
        socket
            .set_nonblocking(true)
            .context("make inbound Xiaomi KCP UDP socket non-blocking")?;
        Ok(Self {
            socket: Arc::new(socket),
            #[cfg(not(windows))]
            datagram_buffer: vec![0; UDP_DATAGRAM_BUFFER_LEN],
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            capture_ipv4_destination,
            #[cfg(any(windows, test))]
            demux: None,
            channel_port_lease: None,
        })
    }

    /// 通告给已认证逻辑对端的独立数据端点。保留历史优选区间，耗尽时由系统动态分配。
    /// KCP 共用端口所需的 SO_REUSEADDR 不能充当一对一 Socket 监听器的互斥条件。
    pub(crate) fn bind_channel() -> anyhow::Result<Self> {
        // Linux 在 bind 时先独占检查端口，再允许本监听器交接给逐会话套接字。
        // 如其他进程持有同一优选端口，不能让两个可复用监听器同时绑定成功。
        #[cfg(target_os = "linux")]
        for _ in 0..channel_ports::PORT_COUNT {
            let Some(lease) = ChannelPortLease::try_acquire() else { break; };
            if let Ok(mut listener) = Self::bind_with_reuse_timing(SocketAddr::from((Ipv4Addr::UNSPECIFIED, lease.port())), true) {
                listener.channel_port_lease = Some(lease);
                return Ok(listener);
            }
        }
        #[cfg(target_os = "linux")]
        return Self::bind_with_reuse_timing(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)), true);
        // 非 Linux 平台由系统分配未占用端口，仍按 ResponseOfPeerPort 公告实际端口。
        #[cfg(not(target_os = "linux"))]
        Self::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
    }

    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        self.socket
            .local_addr()
            .context("read inbound Xiaomi KCP UDP address")
    }

    /// 等待小米首个 KCP PUSH 分段，并将入站流隔离至独立的 KCP 状态机。
    /// 在超时前会忽略无效数据报，防止杂散局域网报文耗尽单次监听器。
    pub fn accept(mut self, timeout: Duration) -> anyhow::Result<XiaomiKcpSession> {
        #[cfg(windows)]
        {
            self.accept_via_demux(timeout)
        }
        #[cfg(not(windows))]
        {
            #[cfg(test)]
            if self.demux.is_some() {
                return self.accept_via_demux(timeout);
            }
            let datagram = self.recv_initial_datagram(timeout)?;
            self.session_from_datagram(datagram)
        }
    }

    /// 接收一个会话后继续监听其他连接。
    ///
    /// 手机固定通告中的服务端点，会丢弃源 IP 或端口不同的回复。
    /// Linux / macOS 上通过同端口 `SO_REUSEADDR` 已连接套接字交由内核分流；
    /// Windows 上由单监听套接字的用户态分用器按对端 `SocketAddr` 路由，避免 Winsock 饥饿。
    pub fn accept_next(&mut self, timeout: Duration) -> anyhow::Result<XiaomiKcpSession> {
        #[cfg(windows)]
        {
            self.accept_via_demux(timeout)
        }
        #[cfg(not(windows))]
        {
            #[cfg(test)]
            if self.demux.is_some() {
                return self.accept_via_demux(timeout);
            }
            let datagram = self.recv_initial_datagram(timeout)?;
            self.session_from_datagram(datagram)
        }
    }

    #[cfg(any(windows, test))]
    fn accept_via_demux(&mut self, timeout: Duration) -> anyhow::Result<XiaomiKcpSession> {
        if self.demux.is_none() {
            self.demux = Some(mux::ListenerDemuxHandle::start(Arc::clone(&self.socket))?);
        }
        let io = self
            .demux
            .as_ref()
            .expect("UDP demux handle initialized above")
            .accept_next(timeout)?;
        let mut session = XiaomiKcpSession::from_multiplexed_io(io)?;
        session._channel_port_lease = self.channel_port_lease.clone();
        Ok(session)
    }

    #[cfg(not(windows))]
    fn session_from_datagram(&self, datagram: InitialDatagram) -> anyhow::Result<XiaomiKcpSession> {
        let mut listener_addr = self
            .socket
            .local_addr()
            .context("read inbound Xiaomi KCP listener address")?;
        // 通配绑定后直接 connect() 会按路由重新选择源 IP；双网卡同网时可能
        // 偏离手机联系的地址。绑定原目标 IP 与端口，避免手机丢弃回复。
        if let Some(destination_ip) = datagram.destination_ip {
            listener_addr.set_ip(destination_ip);
        }
        let session_socket =
            bind_reusable_udp(listener_addr).context("bind per-session Xiaomi KCP UDP socket")?;
        session_socket
            .connect(datagram.peer)
            .context("pin inbound Xiaomi KCP session socket to accepted peer")?;
        let mut session = XiaomiKcpSession::from_connected_socket(session_socket, Some(&datagram.data))?;
        session._channel_port_lease = self.channel_port_lease.clone();
        Ok(session)
    }

    #[cfg(not(windows))]
    fn recv_initial_datagram(&mut self, timeout: Duration) -> anyhow::Result<InitialDatagram> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.recv_datagram() {
                Ok((length, peer, destination_ip)) => {
                    let data = self.datagram_buffer[..length].to_vec();
                    if validate_first_kcp_datagram(&data).is_err() {
                        continue;
                    }
                    return Ok(InitialDatagram {
                        peer,
                        destination_ip,
                        data,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("receive initial Xiaomi KCP UDP datagram"),
            }

            let now = Instant::now();
            if now >= deadline {
                // 使用带类型的 TimedOut 错误，便于外层接收循环把空闲轮询视为正常空转。
                return Err(anyhow::Error::new(std::io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out waiting for a phone-initiated Xiaomi KCP session after {timeout:?}"),
                )));
            }
            wait_udp_readable(&self.socket, Duration::from_millis(50).min(deadline - now));
        }
    }

    #[cfg(not(windows))]
    fn recv_datagram(&mut self) -> io::Result<(usize, SocketAddr, Option<IpAddr>)> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.capture_ipv4_destination {
            return packet_info::recv(&self.socket, &mut self.datagram_buffer)
                .map(|(length, peer, destination)| (length, peer, Some(IpAddr::V4(destination))));
        }
        self.socket
            .recv_from(&mut self.datagram_buffer)
            .map(|(length, peer)| (length, peer, None))
    }
}

#[cfg(not(windows))]
struct InitialDatagram {
    peer: SocketAddr,
    destination_ip: Option<IpAddr>,
    data: Vec<u8>,
}

/// 尽力扩大 UDP 套接字的操作系统收发缓冲区，避免大窗口突发触发内核丢包或 `WouldBlock`。
fn configure_udp_socket_buffers(socket: &socket2::Socket) {
    let _ = socket.set_recv_buffer_size(UDP_SOCKET_BUFFER_SIZE);
    let _ = socket.set_send_buffer_size(UDP_SOCKET_BUFFER_SIZE);
}

#[cfg(windows)]
fn ensure_winsock_initialized() {
    use std::sync::Once;
    use windows_sys::Win32::Networking::WinSock::{WSAStartup, WSADATA};
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let mut data = std::mem::MaybeUninit::<WSADATA>::zeroed();
        // SAFETY: `data` 为有效可写栈缓冲区，调用 `WSAStartup(2.2)` 确保在首个套接字创建前即可安全调用 `WSACreateEvent`。
        unsafe {
            let _ = WSAStartup(0x0202, data.as_mut_ptr());
        }
    });
}

/// Windows 平台手动重置 WinSock 事件句柄封装，析构时自动释放。
#[cfg(windows)]
struct WinSockEvent(windows_sys::Win32::Networking::WinSock::WSAEVENT);

#[cfg(windows)]
impl WinSockEvent {
    fn new() -> io::Result<Self> {
        use windows_sys::Win32::Networking::WinSock::{
            WSACreateEvent, WSAGetLastError, WSA_INVALID_EVENT,
        };
        ensure_winsock_initialized();
        // SAFETY: 已确保 WinSock 初始化完成，`WSACreateEvent` 无输入指针依赖。
        let handle = unsafe { WSACreateEvent() };
        if handle == WSA_INVALID_EVENT {
            // SAFETY: 紧随失败的 WinSock 调用读取线程局部错误码。
            let code = unsafe { WSAGetLastError() };
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(Self(handle))
    }

    fn set(&self) {
        // SAFETY: `self.0` 由 `WSACreateEvent` 创建且在 `Drop` 前始终有效。
        unsafe {
            let _ = windows_sys::Win32::Networking::WinSock::WSASetEvent(self.0);
        }
    }

    fn reset(&self) {
        // SAFETY: `self.0` 由 `WSACreateEvent` 创建且在 `Drop` 前始终有效。
        unsafe {
            let _ = windows_sys::Win32::Networking::WinSock::WSAResetEvent(self.0);
        }
    }

    fn as_handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0 as windows_sys::Win32::Foundation::HANDLE
    }
}

#[cfg(windows)]
impl Drop for WinSockEvent {
    fn drop(&mut self) {
        // SAFETY: `self.0` 由 `WinSockEvent::new` 独占创建，仅在 `Drop` 时关闭一次。
        unsafe {
            let _ = windows_sys::Win32::Networking::WinSock::WSACloseEvent(self.0);
        }
    }
}

/// KCP 等待循环的跨平台事件唤醒器。
///
/// Unix 平台维护非阻塞 `O_CLOEXEC` 管道供 `libc::poll` 与 UDP 套接字同时等待；
/// Windows 平台维护原生 `WSAEVENT` 供 `WSAWaitForMultipleEvents` 与 `WSAEventSelect(FD_READ)` 同时等待；
/// `Multiplexed` 分用路径与其他平台共用 `Mutex<u64>` + `Condvar` 序号唤醒。
pub struct KcpWaitWake {
    seq: Mutex<u64>,
    cv: Condvar,
    #[cfg(unix)]
    read_fd: libc::c_int,
    #[cfg(unix)]
    write_fd: libc::c_int,
    #[cfg(unix)]
    pipe_notified: AtomicBool,
    #[cfg(windows)]
    wake_event: WinSockEvent,
}

impl std::fmt::Debug for KcpWaitWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("KcpWaitWake");
        s.field("seq", &self.snapshot());
        #[cfg(unix)]
        s.field("pipe_notified", &self.pipe_notified.load(Ordering::Relaxed));
        s.finish()
    }
}

impl KcpWaitWake {
    /// 创建新的 KCP 事件唤醒器。
    pub fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            let mut fds: [libc::c_int; 2] = [-1, -1];
            // SAFETY: `fds` 为栈上有效的 2 元素数组指针，用于接收内核创建的管道读写端 fd。
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            for &fd in &fds {
                // SAFETY: `fd` 为刚由 `libc::pipe` 成功返回的有效文件描述符。
                let cloexec_rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
                if cloexec_rc != 0 {
                    let err = io::Error::last_os_error();
                    // SAFETY: `fds` 两个描述符由本次 `libc::pipe` 创建且尚未关闭。
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    return Err(err);
                }
                // SAFETY: `fd` 为刚由 `libc::pipe` 成功返回的有效文件描述符。
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                if flags < 0 {
                    let err = io::Error::last_os_error();
                    // SAFETY: `fds` 两个描述符由本次 `libc::pipe` 创建且尚未关闭。
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    return Err(err);
                }
                // SAFETY: `fd` 为刚由 `libc::pipe` 成功返回的有效文件描述符，保留原标志并叠加 `O_NONBLOCK`。
                let nonblock_rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
                if nonblock_rc != 0 {
                    let err = io::Error::last_os_error();
                    // SAFETY: `fds` 两个描述符由本次 `libc::pipe` 创建且尚未关闭。
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    return Err(err);
                }
            }
            Ok(Self {
                seq: Mutex::new(0),
                cv: Condvar::new(),
                read_fd: fds[0],
                write_fd: fds[1],
                pipe_notified: AtomicBool::new(false),
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                seq: Mutex::new(0),
                cv: Condvar::new(),
                wake_event: WinSockEvent::new()?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(Self {
                seq: Mutex::new(0),
                cv: Condvar::new(),
            })
        }
    }

    /// 读取当前唤醒代次序号；在每轮业务处理前捕获，用于检测处理期间并发到达的新唤醒。
    pub fn snapshot(&self) -> u64 {
        self.seq.lock().map(|guard| *guard).unwrap_or(0)
    }

    /// 递增唤醒序号并通知所有等待方（`Condvar`、Unix 唤醒管道或 Windows `WSAEVENT`）。
    pub fn notify(&self) {
        if let Ok(mut seq) = self.seq.lock() {
            *seq = seq.wrapping_add(1);
            self.cv.notify_all();
        }
        #[cfg(unix)]
        if !self.pipe_notified.swap(true, Ordering::AcqRel) {
            let byte: [u8; 1] = [1];
            // SAFETY: `self.write_fd` 由 `KcpWaitWake::new` 创建并在 `Drop` 前始终有效，
            // `byte` 为栈上 1 字节只读缓冲区，非阻塞写入失败（如缓冲已满）可安全忽略。
            unsafe {
                let _ = libc::write(self.write_fd, byte.as_ptr().cast(), 1);
            }
        }
        #[cfg(windows)]
        self.wake_event.set();
    }

    /// 排空 Unix 唤醒管道中的积压字节并重置防重复写标记；遇到 `EINTR` 自动重试。
    #[cfg(unix)]
    pub fn drain_unix_pipe(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `self.read_fd` 由 `KcpWaitWake::new` 创建并在 `Drop` 前始终有效，
            // `buf` 为栈上可写缓冲区且处于非阻塞模式，排空后返回 `EAGAIN`。
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                continue;
            }
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        self.pipe_notified.store(false, Ordering::SeqCst);
    }

    #[cfg(unix)]
    fn read_fd(&self) -> libc::c_int {
        self.read_fd
    }

    #[cfg(windows)]
    fn reset_win_event(&self) {
        self.wake_event.reset();
    }

    #[cfg(windows)]
    fn win_event_handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.wake_event.as_handle()
    }

    #[cfg(any(windows, test, not(unix)))]
    fn wait_condvar(&self, observed_seq: u64, timeout: Duration) {
        if timeout.is_zero() {
            return;
        }
        let Ok(guard) = self.seq.lock() else {
            return;
        };
        if *guard != observed_seq {
            return;
        }
        let _ = self
            .cv
            .wait_timeout_while(guard, timeout, |seq| *seq == observed_seq);
    }
}

#[cfg(unix)]
impl Drop for KcpWaitWake {
    fn drop(&mut self) {
        // SAFETY: `self.read_fd` 与 `self.write_fd` 由 `KcpWaitWake::new` 独占创建，仅在 `Drop` 时关闭一次。
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// 等待非阻塞 UDP 套接字可读或超时到期，入站数据/ACK 到达时立即唤醒调用线程。
///
/// 对小于 1 ms 的微突发平滑等待先执行非阻塞 `poll(0)` 检查可读事件，未就绪时再精确休眠，
/// 既避免 `poll(0)` 空转消耗 CPU，也避免亚毫秒等待被毫秒粒度向上截断。
#[cfg(unix)]
fn wait_udp_readable(socket: &UdpSocket, timeout: Duration) {
    use std::os::fd::AsRawFd;
    if timeout.is_zero() {
        return;
    }
    let mut pfd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if timeout < Duration::from_millis(1) {
        // SAFETY: `pfd` 为栈上有效的单个 `pollfd`，`socket` 在本次调用期间保持借用有效。
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        if ready <= 0 || (pfd.revents & libc::POLLIN) == 0 {
            thread::sleep(timeout);
        }
        return;
    }
    let timeout_ms = timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
    // SAFETY: `pfd` 为栈上有效的单个 `pollfd`，`socket` 在本次调用期间保持借用有效。
    unsafe {
        let _ = libc::poll(&mut pfd, 1, timeout_ms);
    }
}

/// 等待非阻塞 UDP 套接字可读或超时到期，避免受 Windows 默认定时器粒度影响而固定休眠。
#[cfg(windows)]
fn wait_udp_readable(socket: &UdpSocket, timeout: Duration) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        WSAPoll, POLLIN, WSAPOLLFD,
    };
    if timeout.is_zero() {
        return;
    }
    let mut pfd = WSAPOLLFD {
        fd: socket.as_raw_socket() as usize,
        events: POLLIN,
        revents: 0,
    };
    if timeout < Duration::from_millis(1) {
        // SAFETY: `pfd` 为栈上有效的单个 `WSAPOLLFD` 结构体，`socket` 在本次调用期间保持借用有效。
        let ready = unsafe { WSAPoll(&mut pfd, 1, 0) };
        if ready <= 0 || (pfd.revents & POLLIN) == 0 {
            thread::sleep(timeout);
        }
        return;
    }
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: `pfd` 为栈上有效的单个 `WSAPOLLFD` 结构体，`socket` 在本次调用期间保持借用有效。
    unsafe {
        let _ = WSAPoll(&mut pfd, 1, timeout_ms);
    }
}

#[cfg(not(any(unix, windows)))]
fn wait_udp_readable(_socket: &UdpSocket, timeout: Duration) {
    thread::sleep(timeout);
}

/// Unix 平台同时监听 UDP 套接字可读与 `KcpWaitWake` 唤醒管道；先排空再复核序号避免丢唤醒与旧字节伪唤醒。
#[cfg(unix)]
fn wait_udp_readable_or_wake(
    socket: &UdpSocket,
    wake: &KcpWaitWake,
    observed_seq: u64,
    timeout: Duration,
) {
    use std::os::fd::AsRawFd;
    if timeout.is_zero() {
        return;
    }
    wake.drain_unix_pipe();
    if wake.snapshot() != observed_seq {
        return;
    }
    let mut pfds = [
        libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let timeout_ms = if timeout < Duration::from_millis(1) {
        1
    } else {
        timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int
    };
    // SAFETY: `pfds` 为栈上有效的 2 元素 `pollfd` 数组，`socket` 与 `wake` 在本次调用期间保持借用有效。
    let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
    if ready > 0 && (pfds[1].revents & libc::POLLIN) != 0 {
        wake.drain_unix_pipe();
    }
}

/// Windows 平台通过 `WSAEventSelect(FD_READ)` 与 `KcpWaitWake` 的原生 `WSAEVENT` 双源等待，
/// 消除固定 20ms 轮询并在入站 UDP 或外部通知到达时立即唤醒。
#[cfg(windows)]
fn wait_udp_readable_or_wake(
    socket: &UdpSocket,
    read_event: &WinSockEvent,
    wake: &KcpWaitWake,
    observed_seq: u64,
    timeout: Duration,
) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Networking::WinSock::{
        WSAEnumNetworkEvents, WSAPoll, WSAWaitForMultipleEvents, POLLIN, WSANETWORKEVENTS,
        WSAPOLLFD,
    };
    if timeout.is_zero() {
        return;
    }
    let raw_socket = socket.as_raw_socket() as usize;
    let mut net_events = WSANETWORKEVENTS::default();
    // SAFETY: `raw_socket` 与 `read_event.0` 在本次调用期间有效，`net_events` 为栈上可写结构体。
    unsafe {
        let _ = WSAEnumNetworkEvents(raw_socket, read_event.0, &mut net_events);
    }
    let mut pfd = WSAPOLLFD {
        fd: raw_socket,
        events: POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` 为栈上有效 `WSAPOLLFD`，0ms 非阻塞探测防止遗漏清除事件前已入缓冲的数据报。
    let ready = unsafe { WSAPoll(&mut pfd, 1, 0) };
    if ready > 0 && (pfd.revents & POLLIN) != 0 {
        return;
    }
    // 先重置唤醒事件再复核序号，保证并发 `notify()` 不会在 reset 与 wait 之间丢唤醒。
    wake.reset_win_event();
    if wake.snapshot() != observed_seq {
        return;
    }
    let timeout_ms = if timeout < Duration::from_millis(1) {
        1u32
    } else {
        timeout.as_millis().min(i32::MAX as u128) as u32
    };
    let events: [HANDLE; 2] = [read_event.as_handle(), wake.win_event_handle()];
    // SAFETY: `events` 为栈上有效的 2 元素 WinSock 事件句柄数组，调用期间保持存活。
    unsafe {
        let _ = WSAWaitForMultipleEvents(2, events.as_ptr(), 0, timeout_ms, 0);
        let _ = WSAEnumNetworkEvents(raw_socket, read_event.0, &mut net_events);
    }
}

#[cfg(not(any(unix, windows)))]
fn wait_udp_readable_or_wake(
    _socket: &UdpSocket,
    wake: &KcpWaitWake,
    observed_seq: u64,
    timeout: Duration,
) {
    wake.wait_condvar(observed_seq, timeout.min(Duration::from_millis(20)));
}

/// 绑定启用 `SO_REUSEADDR`（macOS / BSD 同步启用 `SO_REUSEPORT`）的 UDP 套接字，
/// 使监听器与逐会话套接字可共享同一监听端口。
#[cfg(not(windows))]
fn bind_reusable_udp(bind_addr: SocketAddr) -> anyhow::Result<UdpSocket> {
    bind_reusable_udp_with_initial_exclusivity(bind_addr, false)
}

fn bind_reusable_udp_with_initial_exclusivity(
    bind_addr: SocketAddr,
    #[cfg_attr(windows, allow(unused_variables))] exclusive_initial: bool,
) -> anyhow::Result<UdpSocket> {
    let domain = match bind_addr {
        SocketAddr::V4(_) => socket2::Domain::IPV4,
        SocketAddr::V6(_) => socket2::Domain::IPV6,
    };
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
        .context("create Xiaomi KCP UDP socket")?;
    // Windows 使用单套接字用户态分用，不再绑定同端口第二套接字；保持默认端口独占语义，
    // 防止两个监听器静默抢占同一显式端口。
    #[cfg(not(windows))]
    if !exclusive_initial {
        socket.set_reuse_address(true)
            .context("enable Xiaomi KCP UDP socket address reuse")?;
        // macOS / BSD 仅靠 SO_REUSEADDR 不允许两个 UDP 套接字绑定到同一具体 IP:Port，
        // 必须在 bind() 前同时开启 SO_REUSEPORT，避免逐会话套接字绑定报 EADDRINUSE。
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "ios"
        ))]
        socket
            .set_reuse_port(true)
            .context("enable Xiaomi KCP UDP socket port reuse")?;
    }
    configure_udp_socket_buffers(&socket);
    socket
        .bind(&bind_addr.into())
        .with_context(|| format!("bind Xiaomi KCP UDP socket on {bind_addr}"))?;
    #[cfg(not(windows))]
    if exclusive_initial {
        socket.set_reuse_address(true)
            .context("enable Xiaomi KCP accepted-session address reuse")?;
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "ios"
        ))]
        socket
            .set_reuse_port(true)
            .context("enable Xiaomi KCP accepted-session port reuse")?;
    }
    Ok(UdpSocket::from(socket))
}

impl XiaomiKcpSession {
    /// 绑定适合 `peer` 地址族的临时通配 UDP 端口，并连接到对端 AppData 通告的 KCP 端点。
    pub fn connect(peer: SocketAddr) -> anyhow::Result<Self> {
        let bind_addr = match peer.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        Self::bind_and_connect(bind_addr, peer)
    }

    /// 与 [`Self::connect`] 类似，但允许显式指定本机绑定地址（适用于多网卡或存在 VPN/TUN 路由的主机）。
    pub fn bind_and_connect(bind_addr: SocketAddr, peer: SocketAddr) -> anyhow::Result<Self> {
        if bind_addr.is_ipv4() != peer.is_ipv4() {
            bail!("KCP bind address and peer address families do not match");
        }

        let domain = match bind_addr {
            SocketAddr::V4(_) => socket2::Domain::IPV4,
            SocketAddr::V6(_) => socket2::Domain::IPV6,
        };
        let raw_socket =
            socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
                .context("create Xiaomi KCP UDP socket")?;
        configure_udp_socket_buffers(&raw_socket);
        raw_socket
            .bind(&bind_addr.into())
            .with_context(|| format!("bind Xiaomi KCP UDP socket on {bind_addr}"))?;
        let socket = UdpSocket::from(raw_socket);
        socket
            .connect(peer)
            .with_context(|| format!("connect Xiaomi KCP UDP socket to {peer}"))?;
        socket
            .set_nonblocking(true)
            .context("make Xiaomi KCP UDP socket non-blocking")?;

        Self::from_connected_socket(socket, None)
    }

    fn from_connected_socket(
        socket: UdpSocket,
        initial_datagram: Option<&[u8]>,
    ) -> anyhow::Result<Self> {
        socket
            .set_nonblocking(true)
            .context("make Xiaomi KCP UDP socket non-blocking")?;
        let output_socket = socket
            .try_clone()
            .context("clone Xiaomi KCP UDP output socket")?;
        #[cfg(windows)]
        let read_event = {
            use std::os::windows::io::AsRawSocket;
            use windows_sys::Win32::Networking::WinSock::{
                WSAEventSelect, WSAGetLastError, FD_READ,
            };
            let event = WinSockEvent::new().context("create Windows KCP socket read event")?;
            // SAFETY: `socket` 与 `event.0` 均有效，仅绑定 `FD_READ` 非阻塞可读事件通知。
            let rc = unsafe { WSAEventSelect(socket.as_raw_socket() as usize, event.0, FD_READ as i32) };
            if rc != 0 {
                // SAFETY: 紧随失败的 `WSAEventSelect` 读取线程局部错误码。
                let code = unsafe { WSAGetLastError() };
                return Err(io::Error::from_raw_os_error(code))
                    .context("bind Windows KCP socket FD_READ event");
            }
            event
        };
        Self::from_parts(
            KcpUdpInput::Connected {
                socket,
                datagram_buffer: vec![0; UDP_DATAGRAM_BUFFER_LEN],
                #[cfg(windows)]
                read_event,
            },
            UdpOutputTarget::Connected(output_socket),
            initial_datagram,
        )
    }

    #[cfg(any(windows, test))]
    fn from_multiplexed_io(io: mux::AcceptedSessionIo) -> anyhow::Result<Self> {
        Self::from_parts(
            KcpUdpInput::Multiplexed {
                local_addr: io.local_addr,
                peer: io.peer,
                inbox: io.inbox_guard,
                drain_batch: Vec::new(),
            },
            UdpOutputTarget::SharedTo {
                socket: io.socket,
                peer: io.peer,
            },
            Some(&io.initial_datagram),
        )
    }

    fn from_parts(
        input: KcpUdpInput,
        output_target: UdpOutputTarget,
        initial_datagram: Option<&[u8]>,
    ) -> anyhow::Result<Self> {
        let transport_counters = Arc::new(UdpTransportCounters::default());
        let output = KcpUdpOutput {
            target: output_target,
            counters: Arc::clone(&transport_counters),
        };
        let mut kcp = Kcp::new(XIAOMI_KCP_CONV, output);
        configure_kcp(&mut kcp, XiaomiKcpConfig::default())?;

        let mut received_datagrams = 0;
        let mut received_udp_bytes = 0;
        if let Some(datagram) = initial_datagram {
            validate_first_kcp_datagram(datagram)?;
            kcp.input(datagram)
                .context("seed Xiaomi KCP session with initial UDP datagram")?;
            received_datagrams = 1;
            received_udp_bytes = datagram.len() as u64;
        }

        Ok(Self {
            input,
            kcp,
            epoch: Instant::now(),
            log_id: telemetry::log_id(),
            stream_metrics: None,
            pending_messages: VecDeque::new(),
            transport_counters,
            received_datagrams,
            received_udp_bytes,
            bulk_controller: None,
            rate_coordinator: None,
            receive_window: XIAOMI_KCP_RECEIVE_WINDOW,
            _channel_port_lease: None,
        })
    }

    /// 返回实际绑定的本机端点，用于核对物理网卡与局域网回退条件。
    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        match &self.input {
            KcpUdpInput::Connected { socket, .. } => {
                socket.local_addr().context("read local Xiaomi KCP UDP address")
            }
            #[cfg(any(windows, test))]
            KcpUdpInput::Multiplexed { local_addr, .. } => Ok(*local_addr),
        }
    }

    pub fn peer_addr(&self) -> anyhow::Result<SocketAddr> {
        match &self.input {
            KcpUdpInput::Connected { socket, .. } => {
                socket.peer_addr().context("read peer Xiaomi KCP UDP address")
            }
            #[cfg(any(windows, test))]
            KcpUdpInput::Multiplexed { peer, .. } => Ok(*peer),
        }
    }

    /// 在控制面握手与文件接收确认全部完成后，启用大块文件流自适应窗口与微突发平滑调度。
    ///
    /// KCP 线协议头（`conv`、`mtu`、`wnd` 等）与上层业务封包保持 100% 不变；仅在发送端本地启用
    /// `fast_resend = 5`、初始最小 RTO 为 60 毫秒，后续由 `BulkStreamController` 按在途量与重传调节。结合 ACK 实测 RTT、
    /// 对端批处理间隔与交付速率平滑扩窗，在防止手机 `sk_rcvbuf` 溢出的前提下跑满物理链路。
    pub fn enable_bulk_stream_mode(&mut self) {
        self.kcp.set_nodelay(
            true,
            XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
            BULK_STREAM_FAST_RESEND,
            true,
        );
        self.kcp.set_rx_minrto(BULK_STREAM_MIN_RTO_MS);
        let baseline_push = self
            .transport_counters
            .sent_push_segments
            .load(Ordering::Relaxed);
        let mut controller = BulkStreamController::new(baseline_push, self.kcp.wait_snd());
        controller.set_rate_coordinator(self.rate_coordinator.clone());
        self.bulk_controller = Some(controller);
    }

    /// 绑定或解除跨业务速率协调器，供大块传输在 `on_poll` 中上报 RTT/重传并受推荐水位上限约束。
    pub fn set_rate_coordinator(&mut self, coordinator: Option<Arc<TransferRateCoordinator>>) {
        self.rate_coordinator = coordinator.clone();
        if let Some(ctrl) = &mut self.bulk_controller {
            ctrl.set_rate_coordinator(coordinator);
        }
    }

    /// 动态调整 KCP 协议层通告接收窗口（钳位至 `64..=XIAOMI_KCP_RECEIVE_WINDOW`），
    /// 在入站传输期间通过协议层窗口实施平滑反压，避免写盘前阻塞导致内核 UDP 丢包。
    pub fn update_receive_window(&mut self, receive_window: u16) {
        let clamped = receive_window.clamp(64, XIAOMI_KCP_RECEIVE_WINDOW);
        if self.receive_window != clamped {
            self.receive_window = clamped;
            self.kcp.set_wndsize(XIAOMI_KCP_SEND_WINDOW, clamped);
        }
    }

    /// 返回当前 KCP 协议层生效的接收通告窗口大小。
    pub fn receive_window(&self) -> u16 {
        self.receive_window
    }

    /// 入队一条消息模式 KCP 载荷并立即刷新发送，使首个 PUSH 数据报无需等待周期性 tick。
    ///
    /// 入队前会先非阻塞吸收内核缓冲区中已到达的对端 ACK/数据报，确保 `snd_una` 及时前移并合并回执。
    pub fn send_message(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        if payload.is_empty() {
            bail!("refusing to send an empty Xiaomi KCP message");
        }
        if payload.len() > MAX_XIAOMI_KCP_MESSAGE_LEN {
            bail!(
                "Xiaomi KCP message is too large: {} > {}",
                payload.len(),
                MAX_XIAOMI_KCP_MESSAGE_LEN
            );
        }

        if self.ingest_socket_datagrams()? {
            let received = self.drain_messages()?;
            self.pending_messages.extend(received);
        }
        self.sync_bulk_controller();

        let pending_before = self.kcp.wait_snd();
        let sent = self.kcp.send(payload).context("queue Xiaomi KCP message")?;
        if sent != payload.len() {
            bail!(
                "Xiaomi KCP queued only {sent} of {} message bytes",
                payload.len()
            );
        }
        let added_segments = self.kcp.wait_snd().saturating_sub(pending_before);
        self.update_now()?;
        // 小米原生分支在入队后直接调用自定义 `ikcp_flush`；标准 `kcp` crate 的 `update`
        // 受时间片门控，此处显式 `flush` 以保持请求响应与流式分块的即时发出行为。
        self.kcp
            .flush()
            .context("flush queued Xiaomi KCP message immediately")?;
        self.note_bulk_segments_queued(added_segments);
        Ok(())
    }

    /// 非阻塞读取当前就绪的 UDP 数据报（最多 `MAX_DATAGRAMS_PER_POLL` 个）并喂入 KCP 状态机。
    fn ingest_socket_datagrams(&mut self) -> anyhow::Result<bool> {
        let mut received_any = false;
        let now_ms = self.now_ms();
        match &mut self.input {
            KcpUdpInput::Connected {
                socket,
                datagram_buffer,
                ..
            } => {
                for _ in 0..MAX_DATAGRAMS_PER_POLL {
                    match socket.recv(datagram_buffer) {
                        Ok(length) => {
                            received_any = true;
                            feed_inbound_kcp_datagram(
                                &mut self.kcp,
                                &mut self.bulk_controller,
                                &mut self.received_datagrams,
                                &mut self.received_udp_bytes,
                                now_ms,
                                &datagram_buffer[..length],
                            )?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error).context("receive Xiaomi KCP UDP datagram"),
                    }
                }
            }
            #[cfg(any(windows, test))]
            KcpUdpInput::Multiplexed {
                inbox, drain_batch, ..
            } => {
                drain_batch.clear();
                inbox
                    .drain_up_to(drain_batch, MAX_DATAGRAMS_PER_POLL)
                    .context("receive Xiaomi KCP UDP datagram")?;
                for datagram in drain_batch.drain(..) {
                    received_any = true;
                    feed_inbound_kcp_datagram(
                        &mut self.kcp,
                        &mut self.bulk_controller,
                        &mut self.received_datagrams,
                        &mut self.received_udp_bytes,
                        now_ms,
                        &datagram,
                    )?;
                }
            }
        }
        Ok(received_any)
    }

    fn wait_inbound_readable(&self, wait: Duration) {
        match &self.input {
            KcpUdpInput::Connected { socket, .. } => wait_udp_readable(socket, wait),
            #[cfg(any(windows, test))]
            KcpUdpInput::Multiplexed { inbox, .. } => inbox.wait_readable(wait),
        }
    }

    /// 读取当前就绪的 UDP 数据报（最多 `MAX_DATAGRAMS_PER_POLL` 个）喂入 KCP，
    /// 发出到期 ACK/重传并返回所有已重组完成的 KCP 消息。
    pub fn poll_messages(&mut self) -> anyhow::Result<Vec<Vec<u8>>> {
        let received_any = self.ingest_socket_datagrams()?;
        self.update_now()?;
        if received_any {
            self.kcp
                .flush()
                .context("flush KCP ACKs immediately after receiving UDP datagrams")?;
        }
        self.sync_bulk_controller();
        let received = self.drain_messages()?;
        // 发送和等待分段确认期间也会读取入站消息，轮询不能跳过这些已重组的数据。
        let mut messages: Vec<_> = self.pending_messages.drain(..).collect();
        messages.extend(received);
        Ok(messages)
    }

    /// 等待一条完整的 KCP 消息，等待期间持续消费入站报文并推进重传定时器。
    pub fn receive_message(&mut self, timeout: Duration) -> anyhow::Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(message) = self.pending_messages.pop_front() {
                return Ok(message);
            }

            let received = self.poll_messages()?;
            self.pending_messages.extend(received);
            if let Some(message) = self.pending_messages.pop_front() {
                return Ok(message);
            }

            let now = Instant::now();
            if now >= deadline {
                bail!("timed out waiting for a Xiaomi KCP message after {timeout:?}");
            }
            let wait = self.next_poll_wait(deadline - now);
            self.wait_inbound_readable(wait);
        }
    }

    pub fn pending_send_segments(&self) -> usize {
        self.kcp.wait_snd()
    }

    /// 返回当前本地入站消息缓存中是否存在尚未消费的完整 KCP 消息。
    pub fn has_pending_messages(&self) -> bool {
        !self.pending_messages.is_empty()
    }

    /// 绑定或解除会话级事件唤醒器；`Multiplexed` 分用路径在入站数据或致命错误到达时立即触发。
    pub fn set_wait_wake(&self, #[cfg_attr(not(any(windows, test)), allow(unused_variables))] wake: Option<Arc<KcpWaitWake>>) {
        #[cfg(any(windows, test))]
        if let KcpUdpInput::Multiplexed { inbox, .. } = &self.input {
            inbox.set_wake(wake);
        }
    }

    /// 判断 KCP 状态机当前是否处于静默状态（无在途待确认分段、无未消费入站消息且对端接收窗口非零）。
    ///
    /// 标准 `kcp::Kcp::check()` 在空队列时仍受 `interval=10ms` 约束，因此需通过本方法区分静默与在途态。
    pub fn is_quiescent(&self) -> bool {
        self.kcp.wait_snd() == 0 && self.pending_messages.is_empty() && self.kcp.rmt_wnd() > 0
    }

    /// 计算下次轮询前的建议等待时长：
    /// 非静默时沿用 `1~5ms` KCP 节拍以保留重传与吞吐；静默时直接返回 `max_wait` 由事件与外层截止时间驱动。
    pub fn next_idle_wait(&self, max_wait: Duration) -> Duration {
        if self.is_quiescent() {
            max_wait
        } else {
            self.next_poll_wait(max_wait)
        }
    }

    /// 等待底层入站可读、`KcpWaitWake` 通知或 `timeout` 到期。
    pub fn wait_readable_or_wake(
        &self,
        wake: &KcpWaitWake,
        observed_seq: u64,
        timeout: Duration,
    ) {
        if timeout.is_zero() || !self.pending_messages.is_empty() {
            return;
        }
        if wake.snapshot() != observed_seq {
            #[cfg(unix)]
            wake.drain_unix_pipe();
            return;
        }
        match &self.input {
            #[cfg(windows)]
            KcpUdpInput::Connected {
                socket, read_event, ..
            } => {
                wait_udp_readable_or_wake(socket, read_event, wake, observed_seq, timeout);
            }
            #[cfg(not(windows))]
            KcpUdpInput::Connected { socket, .. } => {
                wait_udp_readable_or_wake(socket, wake, observed_seq, timeout);
            }
            #[cfg(any(windows, test))]
            KcpUdpInput::Multiplexed { inbox, .. } => {
                if inbox.has_pending() {
                    return;
                }
                wake.wait_condvar(observed_seq, timeout);
            }
        }
    }

    /// 持续驱动 KCP 状态机，直到挂起发送分段数回落至 `max_pending_segments` 以下。
    ///
    /// 大块流式发送时传入 [`XIAOMI_KCP_STREAM_HIGH_WATERMARK`] 可维持滑动窗口流水线而无需逐块停等；
    /// 传入 `0` 则等待全部发送分段被对端确认。等待期间收到的完整业务消息会暂存至
    /// `pending_messages`，供后续 [`Self::receive_message`] 按序读取。
    /// `timeout` 按无 ACK 推进的空闲超时计算：只要对端持续确认待发分段，计时会自动顺延。
    pub fn wait_send_below(
        &mut self,
        max_pending_segments: usize,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        self.wait_send_below_while(max_pending_segments, timeout, || true).map(|_| ())
    }

    /// 流发送方可撤销尚未完成的 ACK 等待，`false` 表示调用方取消。
    /// 只要待发分段数严格下降（收到真实 ACK 推进），空闲超时窗口即顺延。
    pub fn wait_send_below_while(
        &mut self,
        max_pending_segments: usize,
        timeout: Duration,
        alive: impl FnMut() -> bool,
    ) -> anyhow::Result<bool> {
        match self.wait_send_below_inner(max_pending_segments, timeout, false, alive)? {
            KcpSendWaitOutcome::Ready => Ok(true),
            KcpSendWaitOutcome::Cancelled => Ok(false),
            KcpSendWaitOutcome::InboundPending => unreachable!("wake_on_inbound is false"),
        }
    }

    /// 与 [`Self::wait_send_below_while`] 相同，但在收到对端入站 KCP 消息时立即返回
    /// [`KcpSendWaitOutcome::InboundPending`]，使上层能在排空期间及时处理取消/错误帧。
    pub fn wait_send_below_or_inbound_while(
        &mut self,
        max_pending_segments: usize,
        timeout: Duration,
        alive: impl FnMut() -> bool,
    ) -> anyhow::Result<KcpSendWaitOutcome> {
        self.wait_send_below_inner(max_pending_segments, timeout, true, alive)
    }

    fn wait_send_below_inner(
        &mut self,
        max_pending_segments: usize,
        timeout: Duration,
        wake_on_inbound: bool,
        mut alive: impl FnMut() -> bool,
    ) -> anyhow::Result<KcpSendWaitOutcome> {
        let mut deadline = Instant::now() + timeout;
        let mut min_pending_seen = self.pending_send_segments();
        loop {
            if !alive() {
                return Ok(KcpSendWaitOutcome::Cancelled);
            }
            let received = self.poll_messages()?;
            self.pending_messages.extend(received);
            let pending = self.pending_send_segments();
            if pending < min_pending_seen {
                min_pending_seen = pending;
                deadline = Instant::now() + timeout;
            }
            if wake_on_inbound && !self.pending_messages.is_empty() {
                return Ok(KcpSendWaitOutcome::InboundPending);
            }
            if pending <= max_pending_segments {
                return Ok(KcpSendWaitOutcome::Ready);
            }

            let now = Instant::now();
            if now >= deadline {
                bail!(
                    "timed out waiting for Xiaomi KCP send queue <= {max_pending_segments} after {timeout:?} without ACK progress ({pending} segments remain)"
                );
            }
            let wait = self.next_poll_wait(deadline - now);
            self.wait_inbound_readable(wait);
        }
    }

    /// 按 BDP 自适应窗口与 ACK 节拍等待下一个大块文件分片的发送槽位。
    ///
    /// 未启用 [`Self::enable_bulk_stream_mode`] 时等价于 `wait_send_below(XIAOMI_KCP_STREAM_HIGH_WATERMARK, timeout)`。
    pub fn wait_for_bulk_send_slot(&mut self, timeout: Duration) -> anyhow::Result<()> {
        self.wait_for_bulk_send_slot_while(timeout, || true).map(|_| ())
    }

    pub fn wait_for_bulk_send_slot_while(
        &mut self,
        timeout: Duration,
        alive: impl FnMut() -> bool,
    ) -> anyhow::Result<bool> {
        match self.wait_for_bulk_send_slot_inner(timeout, false, alive)? {
            KcpSendWaitOutcome::Ready => Ok(true),
            KcpSendWaitOutcome::Cancelled => Ok(false),
            KcpSendWaitOutcome::InboundPending => unreachable!("wake_on_inbound is false"),
        }
    }

    /// 等待大块发送槽位，同时在收到对端入站消息时立即唤醒上层消费（如手机取消/报错帧）。
    pub fn wait_for_bulk_send_slot_or_inbound_while(
        &mut self,
        timeout: Duration,
        alive: impl FnMut() -> bool,
    ) -> anyhow::Result<KcpSendWaitOutcome> {
        self.wait_for_bulk_send_slot_inner(timeout, true, alive)
    }

    fn wait_for_bulk_send_slot_inner(
        &mut self,
        timeout: Duration,
        wake_on_inbound: bool,
        mut alive: impl FnMut() -> bool,
    ) -> anyhow::Result<KcpSendWaitOutcome> {
        let mut deadline = Instant::now() + timeout;
        let mut min_pending_seen = self.pending_send_segments();
        loop {
            if !alive() {
                return Ok(KcpSendWaitOutcome::Cancelled);
            }
            let received = self.poll_messages()?;
            self.pending_messages.extend(received);
            let pending = self.pending_send_segments();
            if pending < min_pending_seen {
                min_pending_seen = pending;
                deadline = Instant::now() + timeout;
            }
            if wake_on_inbound && !self.pending_messages.is_empty() {
                return Ok(KcpSendWaitOutcome::InboundPending);
            }
            if self.can_queue_bulk_chunk() {
                return Ok(KcpSendWaitOutcome::Ready);
            }

            let now = Instant::now();
            if now >= deadline {
                bail!(
                    "timed out waiting for Xiaomi KCP bulk send slot after {timeout:?} without ACK progress ({pending} segments remain)"
                );
            }
            let (wait, pacing) = self.next_bulk_poll_wait(deadline - now);
            if !wait.is_zero() {
                // 只累计槽位不够时的真实阻塞，排除取消回调、收包处理和文件末尾的排空。
                let blocked = Instant::now();
                self.wait_inbound_readable(wait);
                if let Some(stats) = &mut self.stream_metrics {
                    let elapsed = blocked.elapsed();
                    stats.slot_wait += elapsed;
                    if pacing {
                        stats.pacing_wait += elapsed;
                    }
                }
            }
        }
    }

    /// 驱动 KCP 直至当前全部待发分段收到对端 ACK（等价于 `wait_send_below(0, timeout)`）。
    pub fn wait_send_drained(&mut self, timeout: Duration) -> anyhow::Result<()> {
        self.wait_send_below(0, timeout)
    }

    /// 处理入站 UDP 数据报，保留完整消息供下次 [`Self::receive_message`] 读取，并立即刷新到期 KCP ACK。
    pub fn pump_keepalive(&mut self) -> anyhow::Result<()> {
        let received = self.poll_messages()?;
        self.pending_messages.extend(received);
        self.kcp
            .flush()
            .context("flush Xiaomi KCP keepalive/ACK state")
    }

    /// 保活时检查已排队的完整消息，但不消费它们。上层可以在等待用户操作期间
    /// 检测本路由关闭；拒绝后仍可按原顺序处理未关闭的其他路由消息。
    pub fn pump_keepalive_while(
        &mut self,
        mut permit: impl FnMut(&[u8]) -> bool,
    ) -> anyhow::Result<bool> {
        self.pump_keepalive()?;
        Ok(self.pending_messages.iter().all(|message| permit(message)))
    }

    pub fn transport_stats(&self) -> XiaomiKcpTransportStats {
        XiaomiKcpTransportStats {
            attempted_datagrams: self
                .transport_counters
                .attempted_datagrams
                .load(Ordering::Relaxed),
            attempted_udp_bytes: self
                .transport_counters
                .attempted_udp_bytes
                .load(Ordering::Relaxed),
            sent_datagrams: self
                .transport_counters
                .sent_datagrams
                .load(Ordering::Relaxed),
            sent_udp_bytes: self
                .transport_counters
                .sent_udp_bytes
                .load(Ordering::Relaxed),
            send_errors: self.transport_counters.send_errors.load(Ordering::Relaxed),
            sent_ack_segments: self
                .transport_counters
                .sent_ack_segments
                .load(Ordering::Relaxed),
            sent_push_segments: self
                .transport_counters
                .sent_push_segments
                .load(Ordering::Relaxed),
            sent_other_segments: self
                .transport_counters
                .sent_other_segments
                .load(Ordering::Relaxed),
            received_datagrams: self.received_datagrams,
            received_udp_bytes: self.received_udp_bytes,
            pending_send_segments: self.pending_send_segments(),
        }
    }

    /// 返回大块文件流模式下的脱敏调度统计；未启用大块模式时返回 `None`。
    pub fn bulk_stream_stats(&self) -> Option<XiaomiKcpBulkStats> {
        let ctrl = self.bulk_controller.as_ref()?;
        let sent_push = self
            .transport_counters
            .sent_push_segments
            .load(Ordering::Relaxed);
        Some(ctrl.stats(sent_push, self.kcp.rmt_wnd()))
    }

    fn now_ms(&self) -> u32 {
        // KCP 协议刻意使用回绕的 32 位毫秒时间戳。
        self.epoch.elapsed().as_millis() as u32
    }

    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn can_queue_bulk_chunk(&self) -> bool {
        let pending = self.pending_send_segments();
        match &self.bulk_controller {
            Some(ctrl) => ctrl.can_send(self.now_us(), pending, self.kcp.rmt_wnd()),
            None => pending <= XIAOMI_KCP_STREAM_HIGH_WATERMARK,
        }
    }

    fn sync_bulk_controller(&mut self) {
        let now_us = self.now_us();
        let pending = self.kcp.wait_snd();
        let rmt_wnd = self.kcp.rmt_wnd();
        let sent_push = self
            .transport_counters
            .sent_push_segments
            .load(Ordering::Relaxed);
        if let Some(ctrl) = &mut self.bulk_controller {
            ctrl.on_poll(now_us, pending, sent_push, rmt_wnd);
            self.kcp.set_rx_minrto(ctrl.min_rto_ms(now_us, pending));
        }
        self.sample_stream(now_us);
    }

    fn note_bulk_segments_queued(&mut self, added_segments: usize) {
        let now_us = self.now_us();
        let pending = self.kcp.wait_snd();
        let sent_push = self
            .transport_counters
            .sent_push_segments
            .load(Ordering::Relaxed);
        if let Some(ctrl) = &mut self.bulk_controller {
            ctrl.on_segments_queued(now_us, added_segments, pending, sent_push);
        }
    }

    fn update_now(&mut self) -> anyhow::Result<()> {
        let now = self.now_ms();
        self.kcp
            .update(now)
            .context("update Xiaomi KCP state machine")
    }

    fn next_poll_wait(&self, remaining: Duration) -> Duration {
        let check_ms = u64::from(self.kcp.check(self.now_ms())).clamp(1, 5);
        Duration::from_millis(check_ms).min(remaining)
    }

    /// 返回下次轮询前的等待上限，以及当前是否仅受分块节拍约束。
    fn next_bulk_poll_wait(&self, remaining: Duration) -> (Duration, bool) {
        let wait = self.next_poll_wait(remaining);
        if let Some(ctrl) = &self.bulk_controller {
            if let Some(pacing_us) =
                ctrl.pacing_wait_us(self.now_us(), self.kcp.wait_snd(), self.kcp.rmt_wnd())
            {
                return (wait.min(Duration::from_micros(pacing_us)), true);
            }
        }
        (wait, false)
    }

    fn drain_messages(&mut self) -> anyhow::Result<Vec<Vec<u8>>> {
        let mut messages = Vec::new();
        loop {
            let length = match self.kcp.peeksize() {
                Ok(length) => length,
                Err(KcpError::RecvQueueEmpty | KcpError::ExpectingFragment) => break,
                Err(error) => return Err(error).context("inspect Xiaomi KCP receive queue"),
            };
            if length == 0 {
                bail!("received an empty Xiaomi KCP message");
            }
            if length > MAX_XIAOMI_KCP_MESSAGE_LEN {
                bail!(
                    "received oversized Xiaomi KCP message: {length} > {MAX_XIAOMI_KCP_MESSAGE_LEN}"
                );
            }

            let mut message = vec![0; length];
            let received = self
                .kcp
                .recv(&mut message)
                .context("reassemble Xiaomi KCP message")?;
            if received != length {
                bail!("KCP reassembled {received} bytes after reporting {length}");
            }
            messages.push(message);
        }
        Ok(messages)
    }
}

impl Drop for XiaomiKcpSession {
    fn drop(&mut self) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let stats = self.transport_stats();
        if stats.attempted_datagrams == 0 && stats.received_datagrams == 0 {
            return;
        }
        // 会话可能包含控制帧、多个文件和空闲期，累计线路流量不能当作单文件吞吐。
        tracing::debug!(
            kcp_session_id = self.log_id,
            elapsed_ms = self.epoch.elapsed().as_millis() as u64,
            attempted_datagrams = stats.attempted_datagrams,
            attempted_udp_bytes = stats.attempted_udp_bytes,
            sent_datagrams = stats.sent_datagrams,
            sent_udp_bytes = stats.sent_udp_bytes,
            received_datagrams = stats.received_datagrams,
            received_udp_bytes = stats.received_udp_bytes,
            send_errors = stats.send_errors,
            sent_ack = stats.sent_ack_segments,
            sent_push = stats.sent_push_segments,
            sent_other = stats.sent_other_segments,
            pending_send_segments = stats.pending_send_segments,
            rmt_wnd = self.kcp.rmt_wnd(),
            rcv_wnd = self.receive_window,
            "KCP 会话传输统计"
        );
    }
}

/// 统一校验、记账并将单条入站 UDP 数据报喂入 KCP 状态机。
fn feed_inbound_kcp_datagram(
    kcp: &mut Kcp<KcpUdpOutput>,
    bulk_controller: &mut Option<BulkStreamController>,
    received_datagrams: &mut u64,
    received_udp_bytes: &mut u64,
    now_ms: u32,
    datagram: &[u8],
) -> anyhow::Result<()> {
    *received_datagrams = received_datagrams.saturating_add(1);
    *received_udp_bytes = received_udp_bytes.saturating_add(datagram.len() as u64);
    validate_kcp_datagram(datagram)?;
    if let Some(ctrl) = bulk_controller {
        ctrl.observe_kcp_datagram(now_ms, datagram);
    }
    kcp.input(datagram)
        .context("feed Xiaomi UDP datagram into KCP")?;
    Ok(())
}

/// 小米原生 `CheckFirstPacket` 要求至少包含一个标准 KCP 分段、固定会话 ID 且序号为 0。
/// 序号为 0 仅在物理会话建链首包校验；后续数据报自然携带递增序号/ACK，因此共享的
/// [`validate_kcp_datagram`] 仅校验基本长度与会话 ID。
pub fn validate_first_kcp_datagram(datagram: &[u8]) -> anyhow::Result<()> {
    validate_kcp_datagram(datagram)?;
    let sequence_number = get_sn(datagram);
    if sequence_number != 0 {
        bail!("initial Xiaomi KCP sequence number is {sequence_number}; expected zero");
    }
    // 81（`IKCP_CMD_PUSH`）是唯一能承载首条物理 NetBus 消息的命令；
    // ACK/WASK/WINS 无法建立会话，若放行会让杂散数据报占用端口。
    if datagram[4] != 81 {
        bail!(
            "initial Xiaomi KCP command is {}; expected PUSH (81)",
            datagram[4]
        );
    }
    Ok(())
}

pub fn validate_kcp_datagram(datagram: &[u8]) -> anyhow::Result<()> {
    if datagram.len() < KCP_OVERHEAD {
        bail!(
            "Xiaomi KCP datagram is shorter than the {KCP_OVERHEAD}-byte header: {}",
            datagram.len()
        );
    }
    let conv = get_conv(datagram);
    if conv != XIAOMI_KCP_CONV {
        bail!(
            "unexpected Xiaomi KCP conversation id 0x{conv:08x}; expected 0x{XIAOMI_KCP_CONV:08x}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wait_wake_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn quiescent_state_distinguishes_in_flight_and_idle_waits() {
        let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = XiaomiKcpSession::connect(addr).unwrap();
        assert!(client.is_quiescent());
        assert_eq!(
            client.next_idle_wait(Duration::from_millis(500)),
            Duration::from_millis(500)
        );

        client.send_message(b"quiescent-check").unwrap();
        assert!(!client.is_quiescent());
        assert!(client.next_idle_wait(Duration::from_millis(500)) <= Duration::from_millis(5));

        let mut server = listener.accept(Duration::from_secs(1)).unwrap();
        assert_eq!(
            server.receive_message(Duration::from_secs(1)).unwrap(),
            b"quiescent-check"
        );
        client.wait_send_drained(Duration::from_secs(1)).unwrap();
        assert!(client.is_quiescent());
        assert_eq!(
            client.next_idle_wait(Duration::from_millis(500)),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn idle_loopback_wakes_at_most_three_times_in_500ms_and_wakes_fast_on_inbound_or_notify() {
        let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = XiaomiKcpSession::connect(addr).unwrap();
        client.send_message(b"init").unwrap();
        let mut server = listener.accept(Duration::from_secs(1)).unwrap();
        assert_eq!(server.receive_message(Duration::from_secs(1)).unwrap(), b"init");
        client.wait_send_drained(Duration::from_secs(1)).unwrap();

        let wake = Arc::new(KcpWaitWake::new().unwrap());
        let start = Instant::now();
        let end = start + Duration::from_millis(500);
        let mut wakeups = 0usize;
        while Instant::now() < end {
            let seen = wake.snapshot();
            assert!(client.poll_messages().unwrap().is_empty());
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = client.next_idle_wait(remaining);
            client.wait_readable_or_wake(&wake, seen, wait);
            wakeups += 1;
        }
        assert!(
            wakeups <= 3,
            "500ms 空闲窗口唤醒次数过多: {wakeups}（预期 <= 3）"
        );

        // 验证入站 UDP 报文在 < 20ms 内唤醒等待。
        let seen = wake.snapshot();
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            let triggered_at = Instant::now();
            server.send_message(b"inbound-wake").unwrap();
            (server, triggered_at)
        });
        let wait_start = Instant::now();
        client.wait_readable_or_wake(&wake, seen, Duration::from_millis(500));
        let woken_at = Instant::now();
        let inbound_elapsed = woken_at.saturating_duration_since(wait_start);
        assert_eq!(
            client.receive_message(Duration::from_secs(1)).unwrap(),
            b"inbound-wake"
        );
        let (_server, triggered_at) = sender.join().unwrap();
        let inbound_wake_latency = woken_at.saturating_duration_since(triggered_at);
        assert!(
            inbound_wake_latency < Duration::from_millis(150)
                && inbound_elapsed < Duration::from_millis(250),
            "入站 UDP 唤醒耗时过长: wake={inbound_wake_latency:?}, total={inbound_elapsed:?}"
        );

        // 验证外部 notify() 在远小于 500ms 超时的时间内唤醒等待。
        let seen = wake.snapshot();
        let wake_clone = Arc::clone(&wake);
        let notifier = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            let triggered_at = Instant::now();
            wake_clone.notify();
            triggered_at
        });
        let wait_start = Instant::now();
        client.wait_readable_or_wake(&wake, seen, Duration::from_millis(500));
        let woken_at = Instant::now();
        let notify_elapsed = woken_at.saturating_duration_since(wait_start);
        let triggered_at = notifier.join().unwrap();
        let notify_wake_latency = woken_at.saturating_duration_since(triggered_at);
        assert!(
            notify_wake_latency < Duration::from_millis(150)
                && notify_elapsed < Duration::from_millis(250),
            "外部 notify 唤醒耗时过长: wake={notify_wake_latency:?}, total={notify_elapsed:?}"
        );
    }

    #[test]
    fn packet_loss_retransmission_succeeds_under_event_driven_wait() {
        // 中继代理丢弃客户端发送的第 2 个 PUSH 数据报，验证 KCP 重传在事件驱动等待下仍正常完成。
        let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let server_addr = listener.local_addr().unwrap();
        let proxy = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        proxy.set_nonblocking(true).unwrap();
        let proxy_addr = proxy.local_addr().unwrap();

        let stop_proxy = Arc::new(AtomicBool::new(false));
        let stop_proxy_bg = Arc::clone(&stop_proxy);
        let proxy_thread = thread::spawn(move || {
            let mut buf = [0u8; 65_535];
            let mut client_addr = None;
            let mut client_packets = 0usize;
            while !stop_proxy_bg.load(Ordering::Acquire) {
                match proxy.recv_from(&mut buf) {
                    Ok((len, src)) => {
                        if src == server_addr {
                            if let Some(c) = client_addr {
                                let _ = proxy.send_to(&buf[..len], c);
                            }
                        } else {
                            client_addr = Some(src);
                            client_packets += 1;
                            // 丢弃第 2 个客户端上行报文以触发重传。
                            if client_packets == 2 {
                                continue;
                            }
                            let _ = proxy.send_to(&buf[..len], server_addr);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });

        let mut client = XiaomiKcpSession::connect(proxy_addr).unwrap();
        client.send_message(b"loss-test-1").unwrap();
        let mut server = listener.accept(Duration::from_secs(2)).unwrap();
        assert_eq!(server.receive_message(Duration::from_secs(2)).unwrap(), b"loss-test-1");
        client.wait_send_drained(Duration::from_secs(2)).unwrap();

        // 发送第 2 条消息（首包将被代理丢弃），由事件驱动循环等待 ACK 确认。
        client.send_message(b"loss-test-2-retransmit").unwrap();
        let wake = Arc::new(KcpWaitWake::new().unwrap());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut server_got_second = false;
        while Instant::now() < deadline && (!server_got_second || !client.is_quiescent()) {
            let seen = wake.snapshot();
            for msg in server.poll_messages().unwrap() {
                if msg == b"loss-test-2-retransmit" {
                    server_got_second = true;
                }
            }
            let _ = client.poll_messages().unwrap();
            let wait = client.next_idle_wait(Duration::from_millis(500));
            client.wait_readable_or_wake(&wake, seen, wait);
        }
        stop_proxy.store(true, Ordering::Release);
        proxy_thread.join().unwrap();
        assert!(server_got_second, "丢包后 KCP 重传未送达第 2 条消息");
        assert!(client.is_quiescent(), "重传完成后客户端应回到静默态");
    }

    #[test]
    fn multiplexed_session_wakes_fast_on_inbound_udp_and_external_notify() {
        let mut listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = XiaomiKcpSession::connect(addr).unwrap();
        client.send_message(b"mux-init").unwrap();

        let mut server = listener.accept_via_demux(Duration::from_secs(2)).unwrap();
        assert_eq!(server.receive_message(Duration::from_secs(1)).unwrap(), b"mux-init");

        let wake = Arc::new(KcpWaitWake::new().unwrap());
        server.set_wait_wake(Some(Arc::clone(&wake)));

        // 验证 Multiplexed 路径入站 UDP 在远小于 500ms 超时的时间内唤醒。
        let seen = wake.snapshot();
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            let triggered_at = Instant::now();
            client.send_message(b"mux-inbound").unwrap();
            (client, triggered_at)
        });
        let wait_start = Instant::now();
        server.wait_readable_or_wake(&wake, seen, Duration::from_millis(500));
        let woken_at = Instant::now();
        let inbound_elapsed = woken_at.saturating_duration_since(wait_start);
        assert_eq!(
            server.receive_message(Duration::from_secs(1)).unwrap(),
            b"mux-inbound"
        );
        let (_client, triggered_at) = sender.join().unwrap();
        let inbound_wake_latency = woken_at.saturating_duration_since(triggered_at);
        assert!(
            inbound_wake_latency < Duration::from_millis(150)
                && inbound_elapsed < Duration::from_millis(250),
            "Multiplexed 入站 UDP 唤醒耗时过长: wake={inbound_wake_latency:?}, total={inbound_elapsed:?}"
        );

        // 验证 Multiplexed 路径外部 notify() 在远小于 500ms 超时的时间内唤醒。
        let seen = wake.snapshot();
        let wake_clone = Arc::clone(&wake);
        let notifier = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            let triggered_at = Instant::now();
            wake_clone.notify();
            triggered_at
        });
        let wait_start = Instant::now();
        server.wait_readable_or_wake(&wake, seen, Duration::from_millis(500));
        let woken_at = Instant::now();
        let notify_elapsed = woken_at.saturating_duration_since(wait_start);
        let triggered_at = notifier.join().unwrap();
        let notify_wake_latency = woken_at.saturating_duration_since(triggered_at);
        assert!(
            notify_wake_latency < Duration::from_millis(150)
                && notify_elapsed < Duration::from_millis(250),
            "Multiplexed 外部 notify 唤醒耗时过长: wake={notify_wake_latency:?}, total={notify_elapsed:?}"
        );
    }
}
