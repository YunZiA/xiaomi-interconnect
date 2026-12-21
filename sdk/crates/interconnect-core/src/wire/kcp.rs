//! 小米 `wifi_lan1` UDP/KCP 同步传输。
//!
//! 当前 HyperOS MiLink 版本使用标准 KCP 线协议头与固定会话 ID（`0x12345678`）。
//! 动态 UDP 对端端口通过 Lyra mDNS `AppData` 链路地址 TLV 通告，mDNS SRV 端口并非 KCP 端点。
//!
//! 本模块刻意止步于可靠 KCP 消息交付。活跃的 KCP 套接字**不**等同于已认证的小米连接：
//! 应用载荷在获得信任前，仍须完成物理 NetBus 握手、逻辑通道握手与设备身份校验。

use anyhow::{bail, Context};
use kcp::{get_conv, get_sn, Error as KcpError, Kcp, KCP_OVERHEAD};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod packet_info;
mod channel_ports;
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
/// 流式大块传输的初始安全水位与单次突发门控基线（分段数）。
///
/// 单个 `ChannelImplBase::ContinueSend` 业务分块（`64_592` B 载荷 + TLV/GCM 封装）切分为
/// 48 个 KCP PUSH 分段（约 66 KiB）。Android 默认 `net.core.rmem_default = 212_992` B 且内核按
/// `skb->truesize`（每包约 2.3–2.8 KiB）记账，单个 UDP 套接字未读队列仅能容纳约 75–90 个数据报
/// （对应小米原生 SDK 设置 `initial cwnd = 32` 的原因）。初始水位固定为 `24`（首轮在途峰值 `24 + 48 = 72` 段），
/// 随后由 `BulkStreamController` 依据实测最小 RTT 与交付速率（BDP）按对端 ACK 节拍自适应扩窗。
pub const XIAOMI_KCP_STREAM_HIGH_WATERMARK: usize = 24;
/// 大块文件流自适应窗口的最大在途分段上限（约 880 KiB，6 ms RTT 下可支撑 140+ MB/s 吞吐，远低于 4096 协议窗口）。
const MAX_BULK_STREAM_WATERMARK: usize = 640;
/// 单个 `ChannelImplBase` 加密文件分块对应的标准 KCP 分段数（`65_244` B 分片 / `1376` MSS = `48` 段）。
const BULK_CHUNK_SEGMENTS: usize = 48;
/// 初始及空闲恢复后的发送令牌基线（`72 < 96`，确保无新 ACK 到达时单次最多只发出 1 个 48 段分块，同时允许首半批 ACK 立即触发下一块流水线）。
const INITIAL_BULK_SEND_BUDGET: usize = 72;
/// ACK 节拍令牌桶硬上限（严格小于 `2 * 48 = 96` 且小于 Android 85 包接收缓冲上限，从数学上杜绝无间隔双块微突发）。
const MAX_BULK_SEND_BUDGET: usize = 84;
/// 大块文件流模式下的本地快速重传跨越次数阈值（不改变线协议报文头）。
const BULK_STREAM_FAST_RESEND: i32 = 2;
/// 大块文件流模式下的本地最小重传超时（毫秒），加快无线空口偶发尾包丢失的恢复。
const BULK_STREAM_MIN_RTO_MS: u32 = 30;
/// KCP 突发刷新时，非阻塞 UDP 套接字可能短暂返回 `EAGAIN`/`WouldBlock`。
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
struct ConnectedUdpOutput {
    socket: UdpSocket,
    counters: Arc<UdpTransportCounters>,
}

impl Write for ConnectedUdpOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.counters
            .attempted_datagrams
            .fetch_add(1, Ordering::Relaxed);
        self.counters
            .attempted_udp_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        let sent = match retry_nonblocking_udp_send(|| self.socket.send(data)) {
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

fn retry_nonblocking_udp_send<F>(mut send: F) -> io::Result<usize>
where
    F: FnMut() -> io::Result<usize>,
{
    let deadline = Instant::now() + UDP_SEND_RETRY_TIMEOUT;
    loop {
        match send() {
            Ok(sent) => return Ok(sent),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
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

/// 大块文件流的本地 BDP 自适应窗口与 ACK 节拍微突发控制器（不改变任何线协议报文）。
///
/// 设计目标：在 100% 保持小米 `miShareBasic` / `ChannelImplBase` 线协议与握手不变的前提下，
/// 同时解决「固定大窗口冲爆手机 `sk_rcvbuf`」与「固定小窗口在高带宽链路上跑不满 BDP」两个矛盾：
/// 1. 初始水位固定为 [`XIAOMI_KCP_STREAM_HIGH_WATERMARK`]（24 段），首轮突发不超过 `72` 段；
/// 2. `send_budget` 令牌桶按对端 ACK 数量以最高 `2x` 慢启动速率补充，空闲时重置为单块（48 段），
///    即使本地磁盘或线程短暂暂停后恢复，也绝不一次性背靠背倾泻大批量分块；
/// 3. 按实测无重传最小 RTT（`min_rtt_us`）与双桶滑动窗口交付速率计算 `BDP`，慢速链路自动收敛在低水位避免排队溢出，
///    高速 5 GHz Wi-Fi 6 / 千兆链路自动平滑扩窗至 [`MAX_BULK_STREAM_WATERMARK`] 跑满物理带宽；
/// 4. 一旦检测到重传或显著排队时延膨胀，按 AIMD 立即收敛水位。
#[derive(Debug, Clone)]
struct BulkStreamController {
    watermark: usize,
    send_budget: usize,
    baseline_sent_push: u64,
    total_queued_segments: u64,
    last_acked_segments: u64,
    last_retransmitted_segments: u64,
    /// 当前在途单段 RTT 探针：`(发包时刻 us, 目标累计确认段序号, 发包时累计重传数)`。
    rtt_probe: Option<(u64, u64, u64)>,
    min_rtt_us: u64,
    srtt_us: u64,
    /// 双桶滑动交付速率锚点：`(采样时刻 us, 累计确认段数)`，按 RTT 周期滚动以维持 `[1, 2)` RTT 连续观测跨度。
    prev_rate_sample: Option<(u64, u64)>,
    curr_rate_sample: Option<(u64, u64)>,
    /// 最近一次发生丢包减半的时刻（微秒），用于在单个 RTT 内合并同一波重传的减半操作。
    last_loss_backoff_us: Option<u64>,
}

impl BulkStreamController {
    fn new(baseline_sent_push: u64, initial_pending: usize) -> Self {
        Self {
            watermark: XIAOMI_KCP_STREAM_HIGH_WATERMARK,
            send_budget: INITIAL_BULK_SEND_BUDGET.saturating_sub(initial_pending),
            baseline_sent_push,
            total_queued_segments: initial_pending as u64,
            last_acked_segments: 0,
            last_retransmitted_segments: 0,
            rtt_probe: None,
            min_rtt_us: u64::MAX,
            srtt_us: 0,
            prev_rate_sample: None,
            curr_rate_sample: None,
            last_loss_backoff_us: None,
        }
    }

    fn retransmitted_segments(&self, current_sent_push: u64) -> u64 {
        current_sent_push
            .saturating_sub(self.baseline_sent_push)
            .saturating_sub(self.total_queued_segments)
    }

    fn can_send(&self, current_pending: usize) -> bool {
        current_pending <= self.watermark
            && (current_pending <= XIAOMI_KCP_STREAM_HIGH_WATERMARK
                || self.send_budget >= BULK_CHUNK_SEGMENTS)
    }

    fn on_segments_queued(
        &mut self,
        now_us: u64,
        added_segments: usize,
        new_pending: usize,
        current_sent_push: u64,
    ) {
        if added_segments == 0 {
            return;
        }
        let queued_before = self.total_queued_segments;
        self.total_queued_segments = self.total_queued_segments.saturating_add(added_segments as u64);
        self.send_budget = self.send_budget.saturating_sub(added_segments);
        if self.curr_rate_sample.is_none() {
            let total_acked = self.total_queued_segments.saturating_sub(new_pending as u64);
            self.prev_rate_sample = Some((now_us, total_acked));
            self.curr_rate_sample = Some((now_us, total_acked));
        }
        if self.rtt_probe.is_none() {
            let rtx_now = self.retransmitted_segments(current_sent_push);
            // 采样本批首段的确认耗时，既能在空载首包测得真实传播 RTT，又能在满载时感知常驻排队时延。
            self.rtt_probe = Some((now_us, queued_before + 1, rtx_now));
        }
    }

    fn on_poll(&mut self, now_us: u64, current_pending: usize, current_sent_push: u64) {
        let total_acked = self
            .total_queued_segments
            .saturating_sub(current_pending as u64);
        let acked_delta = total_acked.saturating_sub(self.last_acked_segments);
        self.last_acked_segments = total_acked;

        if acked_delta > 0 {
            self.send_budget = self
                .send_budget
                .saturating_add((acked_delta as usize).saturating_mul(2))
                .min(MAX_BULK_SEND_BUDGET);
        }
        if current_pending == 0 && acked_delta == 0 {
            self.send_budget = self.send_budget.min(INITIAL_BULK_SEND_BUDGET);
        }

        let total_rtx = self.retransmitted_segments(current_sent_push);
        if let Some((sent_us, target_seq, rtx_at_send)) = self.rtt_probe {
            if total_acked >= target_seq {
                self.rtt_probe = None;
                if total_rtx == rtx_at_send {
                    let rtt_us = now_us.saturating_sub(sent_us).max(200);
                    self.min_rtt_us = self.min_rtt_us.min(rtt_us);
                    self.srtt_us = if self.srtt_us == 0 {
                        rtt_us
                    } else {
                        (self.srtt_us * 3 + rtt_us) / 4
                    };
                }
            }
        }

        if total_rtx > self.last_retransmitted_segments {
            self.last_retransmitted_segments = total_rtx;
            let cooldown_us = if self.srtt_us > 0 {
                self.srtt_us
            } else {
                10_000
            };
            if self
                .last_loss_backoff_us
                .is_none_or(|last| now_us.saturating_sub(last) >= cooldown_us)
            {
                self.last_loss_backoff_us = Some(now_us);
                self.watermark = (current_pending.min(self.watermark) / 2)
                    .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK);
                self.send_budget = self.send_budget.min(BULK_CHUNK_SEGMENTS);
            }
        }

        if self.min_rtt_us < u64::MAX {
            let base_rtt_us = self.min_rtt_us.clamp(1_000, 50_000);
            let mut rotated = false;
            if let Some((curr_us, curr_acked)) = self.curr_rate_sample {
                if now_us.saturating_sub(curr_us) >= base_rtt_us {
                    self.prev_rate_sample = Some((curr_us, curr_acked));
                    self.curr_rate_sample = Some((now_us, total_acked));
                    rotated = true;
                }
            }

            if let Some((ref_us, ref_acked)) = self.prev_rate_sample {
                let elapsed_us = now_us.saturating_sub(ref_us);
                if elapsed_us >= base_rtt_us && (acked_delta > 0 || rotated) && total_acked > ref_acked {
                    let delivered = total_acked - ref_acked;
                    let bdp = ((delivered as u128 * self.min_rtt_us as u128)
                        / (elapsed_us as u128)) as usize;
                    let queue_inflated = self.srtt_us > 0
                        && self.srtt_us > (self.min_rtt_us * 7 / 4) + 2_000;
                    let target = if queue_inflated {
                        (bdp * 5 / 4)
                            .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK)
                    } else if self.last_loss_backoff_us.is_none() {
                        (bdp * 2).clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK)
                    } else {
                        (bdp * 3 / 2 + 8)
                            .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK)
                    };
                    if target > self.watermark {
                        self.watermark = (self.watermark + 96).min(target);
                    } else if rotated && queue_inflated && target < self.watermark {
                        self.watermark = ((self.watermark * 3 + target) / 4)
                            .max(XIAOMI_KCP_STREAM_HIGH_WATERMARK);
                    }
                }
            }
        }

        if current_pending == 0 && acked_delta == 0 {
            self.prev_rate_sample = None;
            self.curr_rate_sample = None;
        }
    }
}

/// 已连接 UDP 套接字之上的同步 KCP 状态机。
///
/// 采用同步设计，使调用方可在专用工作线程中独占状态机，无需跨 KCP 回调持有 Tokio 锁。
/// 底层套接字为非阻塞模式；等待报文或发送队列回落时通过内核就绪事件（`poll`/`WSAPoll`）
/// 驱动，兼顾微秒级入站唤醒与毫秒级重传定时推进。
pub struct XiaomiKcpSession {
    socket: UdpSocket,
    kcp: Kcp<ConnectedUdpOutput>,
    epoch: Instant,
    datagram_buffer: Vec<u8>,
    pending_messages: VecDeque<Vec<u8>>,
    transport_counters: Arc<UdpTransportCounters>,
    received_datagrams: u64,
    received_udp_bytes: u64,
    bulk_controller: Option<BulkStreamController>,
    // 在 UDP 套接字关闭后才释放物理端口租约，移动业务会话也不会提前归还端口。
    _channel_port_lease: Option<Arc<ChannelPortLease>>,
}

/// 接收手机主动发起的 Xiaomi KCP 会话。
///
/// 每个对端使用独立的已连接套接字，端口与监听器相同；Linux 的 IPv4 通配监听器
/// 还会保留对端联系的本机地址，使多网卡主机的回复与通告端点一致。
/// 独立套接字用于隔离不同对端的 KCP 状态机。
pub struct XiaomiKcpListener {
    socket: UdpSocket,
    datagram_buffer: Vec<u8>,
    #[cfg(target_os = "linux")]
    capture_ipv4_destination: bool,
    channel_port_lease: Option<Arc<ChannelPortLease>>,
}

impl XiaomiKcpListener {
    /// 绑定将写入 Lyra AppData `wifi_lan1` 链路地址 TLV 的 UDP 端点。
    pub fn bind(bind_addr: SocketAddr) -> anyhow::Result<Self> {
        Self::bind_with_reuse_timing(bind_addr, false)
    }

    fn bind_with_reuse_timing(bind_addr: SocketAddr, exclusive_initial: bool) -> anyhow::Result<Self> {
        let socket = bind_reusable_udp_with_initial_exclusivity(bind_addr, exclusive_initial)?;
        #[cfg(target_os = "linux")]
        let capture_ipv4_destination = bind_addr.is_ipv4() && bind_addr.ip().is_unspecified();
        #[cfg(target_os = "linux")]
        if capture_ipv4_destination {
            packet_info::enable(&socket)
                .context("enable inbound Xiaomi KCP destination-address capture")?;
        }
        socket
            .set_nonblocking(true)
            .context("make inbound Xiaomi KCP UDP socket non-blocking")?;
        Ok(Self {
            socket,
            datagram_buffer: vec![0; UDP_DATAGRAM_BUFFER_LEN],
            #[cfg(target_os = "linux")]
            capture_ipv4_destination,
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
        // Winsock 等平台不依赖 bind 后才开启 SO_REUSEADDR 的语义；由系统选择未占用端口，
        // 仍按 ResponseOfPeerPort 公告实际端口，逐会话套接字保留原有复用行为。
        #[cfg(not(target_os = "linux"))]
        Self::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
    }

    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        self.socket
            .local_addr()
            .context("read inbound Xiaomi KCP UDP address")
    }

    /// 等待小米首个 KCP PUSH 分段，将 UDP 套接字固定到该源地址，并以首包初始化新的 KCP 状态机。
    /// 在超时前会忽略无效数据报，防止杂散局域网报文耗尽单次监听器。
    pub fn accept(mut self, timeout: Duration) -> anyhow::Result<XiaomiKcpSession> {
        let datagram = self.recv_initial_datagram(timeout)?;
        self.session_from_datagram(datagram)
    }

    /// 接收一个会话后继续监听其他连接。
    ///
    /// 手机固定通告中的服务端点，会丢弃源 IP 或端口不同的回复。
    /// 会话套接字通过 `SO_REUSEADDR` 绑定到被联系的地址和端口后连接对端，
    /// 内核将该对端的后续报文投递给会话套接字，监听器继续接收其他对端。
    pub fn accept_next(&mut self, timeout: Duration) -> anyhow::Result<XiaomiKcpSession> {
        let datagram = self.recv_initial_datagram(timeout)?;
        self.session_from_datagram(datagram)
    }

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

    fn recv_datagram(&mut self) -> io::Result<(usize, SocketAddr, Option<IpAddr>)> {
        #[cfg(target_os = "linux")]
        if self.capture_ipv4_destination {
            return packet_info::recv(&self.socket, &mut self.datagram_buffer)
                .map(|(length, peer, destination)| (length, peer, Some(IpAddr::V4(destination))));
        }
        self.socket
            .recv_from(&mut self.datagram_buffer)
            .map(|(length, peer)| (length, peer, None))
    }
}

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

/// 等待非阻塞 UDP 套接字可读或超时到期，入站数据/ACK 到达时立即唤醒调用线程。
#[cfg(unix)]
fn wait_udp_readable(socket: &UdpSocket, timeout: Duration) {
    use std::os::fd::AsRawFd;
    let timeout_ms = timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
    let mut pfd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` 为栈上有效的单个 `pollfd`，`socket` 在本次调用期间保持借用有效。
    unsafe {
        let _ = libc::poll(&mut pfd, 1, timeout_ms);
    }
}

/// 等待非阻塞 UDP 套接字可读或超时到期，避免受 Windows 默认定时器粒度影响而固定休眠。
#[cfg(windows)]
fn wait_udp_readable(socket: &UdpSocket, timeout: Duration) {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{
        WSAPoll, POLLIN, SOCKET, WSAPOLLFD, WSAPOLL_EVENT_FLAGS,
    };
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let mut pfd = WSAPOLLFD {
        fd: SOCKET(socket.as_raw_socket() as usize),
        events: POLLIN,
        revents: WSAPOLL_EVENT_FLAGS::default(),
    };
    // SAFETY: `pfd` 为栈上有效的单个 `WSAPOLLFD` 结构体，`socket` 在本次调用期间保持借用有效。
    unsafe {
        let _ = WSAPoll(&mut pfd, 1, timeout_ms);
    }
}

#[cfg(not(any(unix, windows)))]
fn wait_udp_readable(_socket: &UdpSocket, timeout: Duration) {
    thread::sleep(timeout);
}

/// 绑定启用 `SO_REUSEADDR` 的 UDP 套接字，使监听器与逐会话套接字可共享监听端口。
fn bind_reusable_udp(bind_addr: SocketAddr) -> anyhow::Result<UdpSocket> {
    bind_reusable_udp_with_initial_exclusivity(bind_addr, false)
}

fn bind_reusable_udp_with_initial_exclusivity(bind_addr: SocketAddr, exclusive_initial: bool) -> anyhow::Result<UdpSocket> {
    let domain = match bind_addr {
        SocketAddr::V4(_) => socket2::Domain::IPV4,
        SocketAddr::V6(_) => socket2::Domain::IPV6,
    };
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
        .context("create Xiaomi KCP UDP socket")?;
    if !exclusive_initial {
        socket.set_reuse_address(true)
            .context("enable Xiaomi KCP UDP socket address reuse")?;
    }
    configure_udp_socket_buffers(&socket);
    socket
        .bind(&bind_addr.into())
        .with_context(|| format!("bind Xiaomi KCP UDP socket on {bind_addr}"))?;
    if exclusive_initial {
        socket.set_reuse_address(true)
            .context("enable Xiaomi KCP accepted-session address reuse")?;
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
        let transport_counters = Arc::new(UdpTransportCounters::default());
        let output = ConnectedUdpOutput {
            socket: socket
                .try_clone()
                .context("clone Xiaomi KCP UDP output socket")?,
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
            socket,
            kcp,
            epoch: Instant::now(),
            datagram_buffer: vec![0; UDP_DATAGRAM_BUFFER_LEN],
            pending_messages: VecDeque::new(),
            transport_counters,
            received_datagrams,
            received_udp_bytes,
            bulk_controller: None,
            _channel_port_lease: None,
        })
    }

    /// 返回实际绑定的本机端点，用于核对物理网卡与局域网回退条件。
    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        self.socket.local_addr().context("read local Xiaomi KCP UDP address")
    }

    pub fn peer_addr(&self) -> anyhow::Result<SocketAddr> {
        self.socket
            .peer_addr()
            .context("read peer Xiaomi KCP UDP address")
    }

    /// 在控制面握手与文件接收确认全部完成后，启用大块文件流自适应窗口与快速重传调度。
    ///
    /// KCP 线协议头（`conv`、`mtu`、`wnd` 等）与上层业务封包保持 100% 不变；仅在发送端本地启用
    /// `fast_resend = 2`、`min_rto_ms = 30` 及 `BulkStreamController`，按对端 ACK 节拍与实测 BDP
    /// 平滑扩展在途窗口，在防止手机 `sk_rcvbuf` 溢出的前提下尽量跑满物理链路。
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
        self.bulk_controller = Some(BulkStreamController::new(
            baseline_push,
            self.kcp.wait_snd(),
        ));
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
        for _ in 0..MAX_DATAGRAMS_PER_POLL {
            match self.socket.recv(&mut self.datagram_buffer) {
                Ok(length) => {
                    received_any = true;
                    self.received_datagrams = self.received_datagrams.saturating_add(1);
                    self.received_udp_bytes = self.received_udp_bytes.saturating_add(length as u64);
                    let datagram = &self.datagram_buffer[..length];
                    validate_kcp_datagram(datagram)?;
                    self.kcp
                        .input(datagram)
                        .context("feed Xiaomi UDP datagram into KCP")?;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("receive Xiaomi KCP UDP datagram"),
            }
        }
        Ok(received_any)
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
            wait_udp_readable(&self.socket, wait);
        }
    }

    pub fn pending_send_segments(&self) -> usize {
        self.kcp.wait_snd()
    }

    /// 持续驱动 KCP 状态机，直到挂起发送分段数回落至 `max_pending_segments` 以下。
    ///
    /// 大块流式发送时传入 [`XIAOMI_KCP_STREAM_HIGH_WATERMARK`] 可维持滑动窗口流水线而无需逐块停等；
    /// 传入 `0` 则等待全部发送分段被对端确认。等待期间收到的完整业务消息会暂存至
    /// `pending_messages`，供后续 [`Self::receive_message`] 按序读取。
    pub fn wait_send_below(
        &mut self,
        max_pending_segments: usize,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        self.wait_send_below_while(max_pending_segments, timeout, || true).map(|_| ())
    }

    /// 流发送方可撤销尚未完成的 ACK 等待，false 表示调用方取消。
    pub fn wait_send_below_while(
        &mut self,
        max_pending_segments: usize,
        timeout: Duration,
        mut alive: impl FnMut() -> bool,
    ) -> anyhow::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            if !alive() { return Ok(false); }
            let received = self.poll_messages()?;
            self.pending_messages.extend(received);
            if self.pending_send_segments() <= max_pending_segments {
                return Ok(true);
            }

            let now = Instant::now();
            if now >= deadline {
                bail!(
                    "timed out waiting for Xiaomi KCP send queue <= {max_pending_segments} after {timeout:?} ({} segments remain)",
                    self.pending_send_segments()
                );
            }
            let wait = self.next_poll_wait(deadline - now);
            wait_udp_readable(&self.socket, wait);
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
        mut alive: impl FnMut() -> bool,
    ) -> anyhow::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            if !alive() { return Ok(false); }
            let received = self.poll_messages()?;
            self.pending_messages.extend(received);
            if self.can_queue_bulk_chunk() {
                return Ok(true);
            }

            let now = Instant::now();
            if now >= deadline {
                bail!(
                    "timed out waiting for Xiaomi KCP bulk send slot after {timeout:?} ({} segments remain)",
                    self.pending_send_segments()
                );
            }
            let wait = self.next_poll_wait(deadline - now);
            wait_udp_readable(&self.socket, wait);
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
            Some(ctrl) => ctrl.can_send(pending),
            None => pending <= XIAOMI_KCP_STREAM_HIGH_WATERMARK,
        }
    }

    fn sync_bulk_controller(&mut self) {
        let now_us = self.now_us();
        let pending = self.kcp.wait_snd();
        let sent_push = self
            .transport_counters
            .sent_push_segments
            .load(Ordering::Relaxed);
        if let Some(ctrl) = &mut self.bulk_controller {
            ctrl.on_poll(now_us, pending, sent_push);
        }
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
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct CaptureOutput(Arc<Mutex<Vec<Vec<u8>>>>);

    impl Write for CaptureOutput {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().push(data.to_vec());
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn default_configuration_matches_recovered_xiaomi_values() {
        assert_eq!(
            XiaomiKcpConfig::default(),
            XiaomiKcpConfig {
                mtu: 1400,
                send_window: 4096,
                receive_window: 4096,
                nodelay: true,
                update_interval_ms: 10,
                fast_resend: 10,
                disable_congestion_control: true,
                min_rto_ms: 190,
            }
        );
    }

    #[test]
    fn first_wire_packet_is_standard_kcp_push_with_xiaomi_conv_and_sn_zero() {
        let capture = CaptureOutput::default();
        let observed = capture.0.clone();
        let mut kcp = Kcp::new(XIAOMI_KCP_CONV, capture);
        configure_kcp(&mut kcp, XiaomiKcpConfig::default()).unwrap();

        let payload = b"physical-handshake";
        assert_eq!(kcp.send(payload).unwrap(), payload.len());
        kcp.update(0).unwrap();

        let datagrams = observed.lock().unwrap();
        assert_eq!(datagrams.len(), 1);
        let packet = &datagrams[0];
        assert_eq!(get_conv(packet), XIAOMI_KCP_CONV);
        assert_eq!(get_sn(packet), 0);
        assert_eq!(packet[4], 81, "first KCP segment must be PUSH");
        assert_eq!(packet[5], 0, "single-segment KCP message has frg=0");
        assert_eq!(u16::from_le_bytes([packet[6], packet[7]]), 4096);
        assert_eq!(
            u32::from_le_bytes(packet[20..24].try_into().unwrap()) as usize,
            payload.len()
        );
        assert_eq!(&packet[KCP_OVERHEAD..], payload);
    }

    #[test]
    fn first_wire_packet_matches_native_xiaomi_reference_vector() {
        // 通过本地协议对照程序取得 HyperOS 原生 ikcp_* 的输出向量，确认
        // 小米选项仅影响本地调度，UDP 载荷仍是 24 字节 KCP 头和 MiConnect 正文。
        let capture = CaptureOutput::default();
        let observed = capture.0.clone();
        let mut kcp = Kcp::new(XIAOMI_KCP_CONV, capture);
        configure_kcp(&mut kcp, XiaomiKcpConfig::default()).unwrap();

        assert_eq!(kcp.send(&[1, 2, 3, 4]).unwrap(), 4);
        kcp.update(1010).unwrap();

        let datagrams = observed.lock().unwrap();
        assert_eq!(datagrams.len(), 1);
        assert_eq!(
            hex::encode(&datagrams[0]),
            "7856341251000010f203000000000000000000000400000001020304"
        );
    }

    #[test]
    fn datagram_validation_is_strict() {
        assert!(validate_kcp_datagram(&[0; KCP_OVERHEAD - 1]).is_err());

        let mut wrong_conv = vec![0; KCP_OVERHEAD];
        wrong_conv[..4].copy_from_slice(&0x0102_0304_u32.to_le_bytes());
        assert!(validate_kcp_datagram(&wrong_conv).is_err());

        let mut valid = vec![0; KCP_OVERHEAD];
        valid[..4].copy_from_slice(&XIAOMI_KCP_CONV.to_le_bytes());
        assert!(validate_kcp_datagram(&valid).is_ok());
        assert!(validate_first_kcp_datagram(&valid).is_err());

        valid[4] = 81;
        assert!(validate_first_kcp_datagram(&valid).is_ok());
        valid[12..16].copy_from_slice(&1_u32.to_le_bytes());
        assert!(validate_first_kcp_datagram(&valid).is_err());
    }

    #[test]
    fn nonblocking_udp_send_retries_transient_errors() {
        let mut attempts = 0;
        let sent = retry_nonblocking_udp_send(|| {
            attempts += 1;
            match attempts {
                1 => Err(io::Error::from(io::ErrorKind::Interrupted)),
                2 | 3 => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                _ => Ok(1379),
            }
        })
        .unwrap();

        assert_eq!(sent, 1379);
        assert_eq!(attempts, 4);
    }

    #[test]
    fn nonblocking_udp_send_preserves_terminal_errors() {
        let error = retry_nonblocking_udp_send(|| {
            Err(io::Error::new(
                io::ErrorKind::NetworkUnreachable,
                "test network failure",
            ))
        })
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NetworkUnreachable);
    }

    #[test]
    fn one_shot_listener_accepts_and_seeds_phone_initiated_session() {
        let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let listener_addr = listener.local_addr().unwrap();
        let mut client = XiaomiKcpSession::connect(listener_addr).unwrap();
        client
            .send_message(b"phone-initiated-physical-sync")
            .unwrap();

        let mut accepted = listener.accept(Duration::from_secs(1)).unwrap();
        assert_eq!(accepted.received_datagrams, 1);
        assert_eq!(
            accepted.receive_message(Duration::from_secs(1)).unwrap(),
            b"phone-initiated-physical-sync"
        );
        let accepted_after_request = accepted.transport_stats();
        assert_eq!(accepted_after_request.received_datagrams, 1);
        assert_eq!(accepted_after_request.sent_ack_segments, 1);
        assert_eq!(accepted_after_request.sent_push_segments, 0);
        assert_eq!(accepted_after_request.send_errors, 0);

        accepted.send_message(b"linux-physical-response").unwrap();
        let accepted_after_response = accepted.transport_stats();
        assert_eq!(accepted_after_response.sent_ack_segments, 1);
        assert_eq!(accepted_after_response.sent_push_segments, 1);
        assert_eq!(accepted_after_response.sent_datagrams, 2);
        assert!(accepted_after_response.sent_udp_bytes > KCP_OVERHEAD as u64);
        assert_eq!(
            client.receive_message(Duration::from_secs(1)).unwrap(),
            b"linux-physical-response"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wildcard_one_shot_listener_replies_from_contacted_ip() {
        let listener = XiaomiKcpListener::bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
        // Linux 默认经 127.0.0.1 回复该客户端，而客户端固定联系 127.0.0.2，
        // 模拟手机联系 Wi-Fi 地址但主机优先从以太网地址回复的情况。
        let target = SocketAddr::from((
            Ipv4Addr::new(127, 0, 0, 2),
            listener.local_addr().unwrap().port(),
        ));
        let mut client = XiaomiKcpSession::connect(target).unwrap();
        client.send_message(b"request").unwrap();
        let mut accepted = listener.accept(Duration::from_secs(1)).unwrap();
        assert_eq!(accepted.local_addr().unwrap(), target);
        assert_eq!(
            accepted.receive_message(Duration::from_secs(1)).unwrap(),
            b"request"
        );
        accepted.send_message(b"reply").unwrap();
        assert_eq!(
            client.receive_message(Duration::from_secs(1)).unwrap(),
            b"reply"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wildcard_listener_keeps_each_sessions_contacted_ip_and_port() {
        let mut listener = XiaomiKcpListener::bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut sessions = Vec::new();
        for last_octet in [2, 3] {
            let target = SocketAddr::from((Ipv4Addr::new(127, 0, 0, last_octet), port));
            let mut client = XiaomiKcpSession::connect(target).unwrap();
            client.send_message(b"request").unwrap();
            let mut accepted = listener.accept_next(Duration::from_secs(1)).unwrap();
            assert_eq!(accepted.local_addr().unwrap(), target);
            assert_eq!(
                accepted.receive_message(Duration::from_secs(1)).unwrap(),
                b"request"
            );
            sessions.push((client, accepted));
        }
        // 同时保留两个会话，确认后续报文仍会投递到对应的会话套接字。
        for (mut client, mut accepted) in sessions {
            accepted.send_message(b"reply").unwrap();
            assert_eq!(
                client.receive_message(Duration::from_secs(1)).unwrap(),
                b"reply"
            );
            client.send_message(b"follow-up").unwrap();
            assert_eq!(
                accepted.receive_message(Duration::from_secs(1)).unwrap(),
                b"follow-up"
            );
        }
    }

    #[test]
    fn accepted_channel_retains_port_while_other_listeners_fill_the_preferred_range() {
        let listener = XiaomiKcpListener::bind_channel().unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut sender = XiaomiKcpSession::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).unwrap();
        sender.send_message(b"fixture-port-lease").unwrap();
        let mut receiver = listener.accept(Duration::from_secs(1)).unwrap();
        assert_eq!(receiver.receive_message(Duration::from_secs(1)).unwrap(), b"fixture-port-lease");
        let mut ports = std::collections::HashSet::from([port]);
        let mut listeners = Vec::new();
        for _ in 0..channel_ports::PORT_COUNT {
            let next = XiaomiKcpListener::bind_channel().unwrap();
            assert!(ports.insert(next.local_addr().unwrap().port()));
            listeners.push(next);
        }
        assert_eq!(receiver.local_addr().unwrap().port(), port);
        // 其他监听器不得顶替已交付连接，即使优选区间耗尽。
        sender.send_message(b"fixture-retained").unwrap();
        assert_eq!(receiver.receive_message(Duration::from_secs(1)).unwrap(), b"fixture-retained");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn channel_initial_bind_refuses_another_reusable_listener_port() {
        let other = XiaomiKcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).unwrap();
        let addr = other.local_addr().unwrap();
        // 模拟不受本进程端口表管理的另一个实例。
        assert!(XiaomiKcpListener::bind_with_reuse_timing(addr, true).is_err());
        drop(other);
        assert!(XiaomiKcpListener::bind_with_reuse_timing(addr, true).is_ok());
    }

    #[test]
    fn local_udp_sessions_preserve_kcp_message_boundaries() {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server_addr = server.local_addr().unwrap();
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client_addr = client.local_addr().unwrap();
        server.connect(client_addr).unwrap();
        client.connect(server_addr).unwrap();
        server.set_nonblocking(true).unwrap();
        client.set_nonblocking(true).unwrap();

        fn session(socket: UdpSocket) -> XiaomiKcpSession {
            let transport_counters = Arc::new(UdpTransportCounters::default());
            let output = ConnectedUdpOutput {
                socket: socket.try_clone().unwrap(),
                counters: Arc::clone(&transport_counters),
            };
            let mut kcp = Kcp::new(XIAOMI_KCP_CONV, output);
            configure_kcp(&mut kcp, XiaomiKcpConfig::default()).unwrap();
            XiaomiKcpSession {
                socket,
                kcp,
                epoch: Instant::now(),
                datagram_buffer: vec![0; UDP_DATAGRAM_BUFFER_LEN],
                pending_messages: VecDeque::new(),
                transport_counters,
                received_datagrams: 0,
                received_udp_bytes: 0,
                bulk_controller: None,
                _channel_port_lease: None,
            }
        }

        let mut sender = session(client);
        let mut receiver = session(server);
        let expected = vec![0x5a; XIAOMI_KCP_MTU * 2];
        // 模拟发送路径已接收并缓存了一条消息；后续纯轮询不得丢失或重排它。
        let previously_received = b"cached-before-poll".to_vec();
        receiver.pending_messages.push_back(previously_received.clone());
        sender.send_message(&expected).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut actual = Vec::new();
        while actual.len() < 2 {
            actual.extend(receiver.poll_messages().unwrap());
            assert!(Instant::now() < deadline, "loopback KCP receive timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(actual, vec![previously_received, expected]);
        assert!(receiver.poll_messages().unwrap().is_empty());
    }

    #[test]
    fn poll_messages_handles_burst_exceeding_legacy_datagram_cap() {
        let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let listener_addr = listener.local_addr().unwrap();
        let mut sender = XiaomiKcpSession::connect(listener_addr).unwrap();
        sender.send_message(b"handshake").unwrap();
        let mut receiver = listener.accept(Duration::from_secs(1)).unwrap();
        assert_eq!(
            receiver.receive_message(Duration::from_secs(1)).unwrap(),
            b"handshake"
        );

        const BURST_MESSAGES: u32 = 320;
        for seq in 0..BURST_MESSAGES {
            sender.send_message(&seq.to_be_bytes()).unwrap();
        }

        let sender_handle = thread::spawn(move || {
            sender.wait_send_drained(Duration::from_secs(5)).unwrap();
            sender
        });

        for seq in 0..BURST_MESSAGES {
            let msg = receiver.receive_message(Duration::from_secs(5)).unwrap();
            assert_eq!(msg, seq.to_be_bytes());
        }
        let _sender = sender_handle.join().unwrap();
    }

    #[test]
    fn wait_send_below_pipelines_multi_chunk_stream_intact() {
        let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let listener_addr = listener.local_addr().unwrap();
        let mut sender = XiaomiKcpSession::connect(listener_addr).unwrap();
        sender.send_message(b"stream-init").unwrap();
        let mut receiver = listener.accept(Duration::from_secs(1)).unwrap();
        assert_eq!(
            receiver.receive_message(Duration::from_secs(1)).unwrap(),
            b"stream-init"
        );
        sender.enable_bulk_stream_mode();

        const CHUNK_COUNT: usize = 16;
        const CHUNK_LEN: usize = 64_592;
        let sender_handle = thread::spawn(move || {
            for idx in 0..CHUNK_COUNT {
                let mut chunk = vec![(idx as u8).wrapping_mul(17); CHUNK_LEN];
                chunk[..4].copy_from_slice(&(idx as u32).to_be_bytes());
                sender
                    .wait_for_bulk_send_slot(Duration::from_secs(5))
                    .unwrap();
                sender.send_message(&chunk).unwrap();
            }
            sender.wait_send_drained(Duration::from_secs(5)).unwrap();
            assert_eq!(sender.pending_send_segments(), 0);
        });

        for idx in 0..CHUNK_COUNT {
            let received = receiver.receive_message(Duration::from_secs(5)).unwrap();
            assert_eq!(received.len(), CHUNK_LEN);
            assert_eq!(
                u32::from_be_bytes(received[..4].try_into().unwrap()) as usize,
                idx
            );
            assert!(received[4..].iter().all(|&b| b == (idx as u8).wrapping_mul(17)));
        }
        sender_handle.join().unwrap();
    }

    #[test]
    fn bulk_stream_avoids_bounded_receiver_overflow_and_recovers_single_loss() {
        // 模拟慢速受限瓶颈（手机每毫秒仅消费 6 个包 ≈ 8.5 MB/s，未读队列硬上限 85 个包）
        // 以及一次空口单包丢失，验证 `BulkStreamController` 在慢速链路上自动收敛水位、零缓冲区溢出且快速恢复。
        const MAX_RECEIVER_QUEUE_DATAGRAMS: usize = 85;
        const DRAIN_PER_MS: usize = 6;
        const CHUNK_COUNT: usize = 16;
        const CHUNK_LEN: usize = 64_592;

        let s2r_wire = CaptureOutput::default();
        let s2r_buf = Arc::clone(&s2r_wire.0);
        let r2s_wire = CaptureOutput::default();
        let r2s_buf = Arc::clone(&r2s_wire.0);

        let mut sender = Kcp::new(XIAOMI_KCP_CONV, s2r_wire);
        configure_kcp(&mut sender, XiaomiKcpConfig::default()).unwrap();
        sender.set_nodelay(
            true,
            XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
            BULK_STREAM_FAST_RESEND,
            true,
        );
        sender.set_rx_minrto(BULK_STREAM_MIN_RTO_MS);
        let mut ctrl = BulkStreamController::new(0, 0);

        let mut receiver = Kcp::new(XIAOMI_KCP_CONV, r2s_wire);
        configure_kcp(&mut receiver, XiaomiKcpConfig::default()).unwrap();

        let mut in_flight_s2r: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut in_flight_r2s: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut rx_socket_queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut overflow_drops = 0usize;
        let mut injected_loss = false;
        let mut s2r_emitted_push = 0u64;
        let mut peak_rx_queue = 0usize;

        let mut next_chunk_idx = 0usize;
        let mut received_chunks = Vec::with_capacity(CHUNK_COUNT);
        let mut now_ms = 0u32;

        while received_chunks.len() < CHUNK_COUNT && now_ms < 2_000 {
            let now_us = u64::from(now_ms) * 1_000;
            while in_flight_r2s.front().is_some_and(|(deliver_at, _)| *deliver_at <= now_ms) {
                let (_, pkt) = in_flight_r2s.pop_front().unwrap();
                sender.input(&pkt).unwrap();
            }
            sender.update(now_ms).unwrap();
            sender.flush().unwrap();
            for pkt in s2r_buf.lock().unwrap().drain(..) {
                if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                    s2r_emitted_push += 1;
                }
                in_flight_s2r.push_back((now_ms + 1, pkt));
            }
            ctrl.on_poll(now_us, sender.wait_snd(), s2r_emitted_push);

            while next_chunk_idx < CHUNK_COUNT && ctrl.can_send(sender.wait_snd()) {
                let mut chunk = vec![(next_chunk_idx as u8).wrapping_mul(29); CHUNK_LEN];
                chunk[..4].copy_from_slice(&(next_chunk_idx as u32).to_be_bytes());
                let before = sender.wait_snd();
                assert_eq!(sender.send(&chunk).unwrap(), CHUNK_LEN);
                let added = sender.wait_snd() - before;
                sender.update(now_ms).unwrap();
                sender.flush().unwrap();
                for pkt in s2r_buf.lock().unwrap().drain(..) {
                    if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                        s2r_emitted_push += 1;
                        if s2r_emitted_push == 120 && !injected_loss {
                            injected_loss = true;
                            continue;
                        }
                    }
                    in_flight_s2r.push_back((now_ms + 1, pkt));
                }
                ctrl.on_segments_queued(now_us, added, sender.wait_snd(), s2r_emitted_push);
                next_chunk_idx += 1;
            }

            while in_flight_s2r.front().is_some_and(|(deliver_at, _)| *deliver_at <= now_ms) {
                let (_, pkt) = in_flight_s2r.pop_front().unwrap();
                if rx_socket_queue.len() >= MAX_RECEIVER_QUEUE_DATAGRAMS {
                    overflow_drops += 1;
                } else {
                    rx_socket_queue.push_back(pkt);
                    peak_rx_queue = peak_rx_queue.max(rx_socket_queue.len());
                }
            }

            let mut rx_any = false;
            for _ in 0..DRAIN_PER_MS {
                let Some(pkt) = rx_socket_queue.pop_front() else {
                    break;
                };
                receiver.input(&pkt).unwrap();
                rx_any = true;
            }
            receiver.update(now_ms).unwrap();
            if rx_any {
                receiver.flush().unwrap();
            }
            for pkt in r2s_buf.lock().unwrap().drain(..) {
                in_flight_r2s.push_back((now_ms + 1, pkt));
            }

            while let Ok(sz) = receiver.peeksize() {
                let mut msg = vec![0u8; sz];
                let n = receiver.recv(&mut msg).unwrap();
                msg.truncate(n);
                received_chunks.push(msg);
            }

            now_ms += 1;
        }

        assert!(injected_loss, "test must exercise single-packet loss");
        assert_eq!(
            overflow_drops, 0,
            "bounded slow receiver buffer overflowed (peak_rx_queue={peak_rx_queue}, watermark={})",
            ctrl.watermark
        );
        assert_eq!(received_chunks.len(), CHUNK_COUNT);
        assert!(
            now_ms < 220,
            "1 MiB over ~8.5 MB/s simulated link took too long: {now_ms} ms"
        );
    }

    #[test]
    fn bulk_stream_scales_window_to_saturate_high_bdp_link() {
        // 模拟高带宽时延积 Wi-Fi 6 链路（RTT = 6 ms，物理带宽 75 包/ms ≈ 100 MB/s，BDP = 450 段），
        // 同时手机内核未读套接字缓冲仍严格限制为 85 包：验证自适应窗口能够突破静态 24 段上限跑满链路且零溢出。
        const MAX_RECEIVER_QUEUE_DATAGRAMS: usize = 85;
        const LINK_PKTS_PER_TICK_250US: usize = 19; // 76 包/ms ≈ 102 MB/s
        const ONE_WAY_TICKS: u32 = 12; // 12 * 250 us = 3 ms 单向 -> 6 ms RTT
        const CHUNK_COUNT: usize = 64; // 约 4 MiB
        const CHUNK_LEN: usize = 64_592;

        let s2r_wire = CaptureOutput::default();
        let s2r_buf = Arc::clone(&s2r_wire.0);
        let r2s_wire = CaptureOutput::default();
        let r2s_buf = Arc::clone(&r2s_wire.0);

        let mut sender = Kcp::new(XIAOMI_KCP_CONV, s2r_wire);
        configure_kcp(&mut sender, XiaomiKcpConfig::default()).unwrap();
        sender.set_nodelay(
            true,
            XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
            BULK_STREAM_FAST_RESEND,
            true,
        );
        sender.set_rx_minrto(BULK_STREAM_MIN_RTO_MS);
        let mut ctrl = BulkStreamController::new(0, 0);

        let mut receiver = Kcp::new(XIAOMI_KCP_CONV, r2s_wire);
        configure_kcp(&mut receiver, XiaomiKcpConfig::default()).unwrap();

        let mut tx_air_queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut in_flight_s2r: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut in_flight_r2s: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut rx_socket_queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut overflow_drops = 0usize;
        let mut s2r_emitted_push = 0u64;
        let mut peak_watermark = 0usize;

        let mut next_chunk_idx = 0usize;
        let mut received_chunks = 0usize;
        let mut tick = 0u32; // 每 tick = 250 us

        while received_chunks < CHUNK_COUNT && tick < 2_000 {
            let now_us = u64::from(tick) * 250;
            let now_ms = (now_us / 1_000) as u32;

            while in_flight_r2s.front().is_some_and(|(deliver_tick, _)| *deliver_tick <= tick) {
                let (_, pkt) = in_flight_r2s.pop_front().unwrap();
                sender.input(&pkt).unwrap();
            }
            sender.update(now_ms).unwrap();
            sender.flush().unwrap();
            for pkt in s2r_buf.lock().unwrap().drain(..) {
                if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                    s2r_emitted_push += 1;
                }
                tx_air_queue.push_back(pkt);
            }
            ctrl.on_poll(now_us, sender.wait_snd(), s2r_emitted_push);
            peak_watermark = peak_watermark.max(ctrl.watermark);

            while next_chunk_idx < CHUNK_COUNT && ctrl.can_send(sender.wait_snd()) {
                let chunk = vec![0xa5u8; CHUNK_LEN];
                let before = sender.wait_snd();
                assert_eq!(sender.send(&chunk).unwrap(), CHUNK_LEN);
                let added = sender.wait_snd() - before;
                sender.update(now_ms).unwrap();
                sender.flush().unwrap();
                for pkt in s2r_buf.lock().unwrap().drain(..) {
                    if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                        s2r_emitted_push += 1;
                    }
                    tx_air_queue.push_back(pkt);
                }
                ctrl.on_segments_queued(now_us, added, sender.wait_snd(), s2r_emitted_push);
                peak_watermark = peak_watermark.max(ctrl.watermark);
                next_chunk_idx += 1;
            }

            // 物理空口串行化发送（每 250us 最多承载 19 个数据包 ≈ 102 MB/s）
            for _ in 0..LINK_PKTS_PER_TICK_250US {
                let Some(pkt) = tx_air_queue.pop_front() else {
                    break;
                };
                in_flight_s2r.push_back((tick + ONE_WAY_TICKS, pkt));
            }

            while in_flight_s2r.front().is_some_and(|(deliver_tick, _)| *deliver_tick <= tick) {
                let (_, pkt) = in_flight_s2r.pop_front().unwrap();
                if rx_socket_queue.len() >= MAX_RECEIVER_QUEUE_DATAGRAMS {
                    overflow_drops += 1;
                } else {
                    rx_socket_queue.push_back(pkt);
                }
            }

            // 手机接收线程消费（每 0.5 ms 唤醒一次读取套接字缓冲并回发 ACK）
            if tick % 2 == 0 {
                let mut rx_any = false;
                while let Some(pkt) = rx_socket_queue.pop_front() {
                    receiver.input(&pkt).unwrap();
                    rx_any = true;
                }
                receiver.update(now_ms).unwrap();
                if rx_any {
                    receiver.flush().unwrap();
                }
                for pkt in r2s_buf.lock().unwrap().drain(..) {
                    in_flight_r2s.push_back((tick + ONE_WAY_TICKS, pkt));
                }
                while let Ok(sz) = receiver.peeksize() {
                    let mut msg = vec![0u8; sz];
                    let _ = receiver.recv(&mut msg).unwrap();
                    received_chunks += 1;
                }
            }

            tick += 1;
        }

        let elapsed_ms = (tick as f64) * 0.25;
        let throughput_mb_s = ((CHUNK_COUNT * CHUNK_LEN) as f64 / (1024.0 * 1024.0))
            / (elapsed_ms / 1_000.0);
        assert_eq!(overflow_drops, 0, "high-BDP stream overflowed 85-pkt rx socket");
        assert_eq!(received_chunks, CHUNK_COUNT);
        assert!(
            peak_watermark >= 200,
            "adaptive watermark failed to scale up on high-BDP link: peak_watermark={peak_watermark}"
        );
        // 静态 24 段水位在 6 ms RTT 下理论上限仅 ~11 MB/s；自适应扩窗后应远超该上限（实测仿真 > 55 MB/s，含慢启动阶段）。
        assert!(
            throughput_mb_s > 55.0,
            "expected high-BDP link saturation (> 55 MB/s including slow-start), got {throughput_mb_s:.1} MB/s in {elapsed_ms:.1} ms"
        );
    }
}
