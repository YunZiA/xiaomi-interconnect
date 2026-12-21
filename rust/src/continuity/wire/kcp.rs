//! Xiaomi `wifi_lan1` UDP/KCP transport.
//!
//! Current HyperOS MiLink builds use the stock KCP wire header with a fixed
//! conversation id (`0x12345678`).  The dynamic UDP peer port is advertised in
//! the Lyra mDNS `AppData` link-address TLV; the mDNS SRV port is not the KCP
//! endpoint.
//!
//! This module deliberately stops at reliable KCP message delivery.  A live
//! KCP socket is **not** an authenticated Xiaomi connection: the physical
//! NetBus handshake, logical channel handshake and device identity checks must
//! still succeed before application payloads are trusted.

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

/// Fixed KCP conversation id passed to `ikcp_create` by Xiaomi's native SDK.
pub const XIAOMI_KCP_CONV: u32 = 0x1234_5678;
/// MTU configured by the current native SDK.
pub const XIAOMI_KCP_MTU: usize = 1400;
/// Xiaomi's configured send window.
pub const XIAOMI_KCP_SEND_WINDOW: u16 = 4096;
/// Xiaomi's configured receive window.
pub const XIAOMI_KCP_RECEIVE_WINDOW: u16 = 4096;
/// Xiaomi's configured minimum retransmission timeout in milliseconds.
pub const XIAOMI_KCP_MIN_RTO_MS: u32 = 190;
/// Native Xiaomi fork's `ikcp_nodelay` interval argument. Its transport calls
/// a custom `ikcp_flush` directly, so this is evidence about the native fork,
/// not a safe timer value for the stock Rust implementation.
pub const XIAOMI_NATIVE_KCP_NODELAY_INTERVAL_ARG: i32 = 5000;
/// Timer used by the stock Rust KCP compatibility implementation. A short tick
/// is required because this crate does not expose Xiaomi's direct-flush API.
pub const XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS: i32 = 10;
/// Native fast-resend argument recovered from the current SDK.
pub const XIAOMI_KCP_FAST_RESEND: i32 = 10;
/// A defensive bound for one reassembled NetBus message.
pub const MAX_XIAOMI_KCP_MESSAGE_LEN: usize = 1024 * 1024;
/// A UDP datagram cannot exceed this size. KCP normally stays below the MTU,
/// but a full-size receive buffer avoids truncating malformed or aggregated
/// datagrams before validation.
const UDP_DATAGRAM_BUFFER_LEN: usize = 65_535;
/// Bound work per polling call so an untrusted peer cannot starve the caller.
const MAX_DATAGRAMS_PER_POLL: usize = 256;
/// A non-blocking UDP socket can briefly report `EAGAIN` when KCP flushes a
/// burst of segments.  Returning that error to KCP is unsafe: the crate has
/// already advanced its flush state and the Xiaomi channel is then torn down.
/// Retry the same atomic datagram for a bounded interval instead.
const UDP_SEND_RETRY_TIMEOUT: Duration = Duration::from_secs(1);
const UDP_SEND_RETRY_INTERVAL: Duration = Duration::from_millis(1);

/// Wire-compatible KCP knobs used by the Linux implementation.
///
/// Xiaomi's fork additionally exposes initial/minimum cwnd, max-RTO, ssthresh,
/// GSO and direct-flush controls which the stock Rust crate does not. Those
/// differences are kept explicit below rather than being represented as exact.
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
            // Xiaomi uses interval=5000 in its fork but invokes a custom
            // direct flush on send. The stock crate needs a short timer.
            update_interval_ms: XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
            fast_resend: XIAOMI_KCP_FAST_RESEND,
            // Xiaomi explicitly sets initial cwnd=32. The stock crate starts
            // at zero and exposes no cwnd setter, so disabling its cwnd gate
            // is the closest wire-compatible way to emit the first packet.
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
    // `set_nodelay` overwrites rx_minrto, so apply Xiaomi's explicit option
    // afterwards.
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

/// Privacy-safe UDP/KCP wire counters for one Xiaomi transport session.
///
/// Endpoint addresses and packet contents are deliberately excluded so this
/// value can be surfaced in diagnostics without disclosing device identity or
/// LAN topology.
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

/// Synchronous KCP state machine over a connected UDP socket.
///
/// It is intentionally synchronous so callers can own it in a dedicated
/// worker without holding a Tokio runtime lock across KCP callbacks.  The
/// socket itself is non-blocking; `receive_message` only adds a bounded sleep
/// loop around `poll_messages`.
pub struct XiaomiKcpSession {
    socket: UdpSocket,
    kcp: Kcp<ConnectedUdpOutput>,
    epoch: Instant,
    datagram_buffer: Vec<u8>,
    pending_messages: VecDeque<Vec<u8>>,
    transport_counters: Arc<UdpTransportCounters>,
    received_datagrams: u64,
    received_udp_bytes: u64,
}

/// One-shot UDP listener for a phone-initiated Xiaomi KCP session.
///
/// UDP `connect(2)` changes the state of the bound socket itself, so accepting
/// a peer consumes this listener.  A caller that needs to accept another
/// physical session should bind a new listener (normally on a newly advertised
/// port) after the returned session closes.  This matches Lyra's dynamic
/// AppData-advertised endpoint model and, importantly, prevents packets from a
/// second unauthenticated source being mixed into an established KCP state
/// machine.
pub struct XiaomiKcpListener {
    socket: UdpSocket,
    datagram_buffer: Vec<u8>,
}

impl XiaomiKcpListener {
    /// Binds the UDP endpoint that will be placed in the Lyra AppData
    /// `wifi_lan1` link-address TLV.
    pub fn bind(bind_addr: SocketAddr) -> anyhow::Result<Self> {
        let socket = bind_reusable_udp(bind_addr)?;
        socket
            .set_nonblocking(true)
            .context("make inbound Xiaomi KCP UDP socket non-blocking")?;
        Ok(Self {
            socket,
            datagram_buffer: vec![0; UDP_DATAGRAM_BUFFER_LEN],
        })
    }

    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        self.socket
            .local_addr()
            .context("read inbound Xiaomi KCP UDP address")
    }

    /// Waits for Xiaomi's first KCP PUSH segment, pins the UDP socket to that
    /// source, and seeds a new KCP state machine with the already-received
    /// datagram.  Invalid datagrams are ignored until the timeout rather than
    /// allowing a stray LAN packet to consume the one-shot listener.
    pub fn accept(mut self, timeout: Duration) -> anyhow::Result<XiaomiKcpSession> {
        let datagram = self.recv_initial_datagram(timeout)?;
        self.socket
            .connect(datagram.peer)
            .context("pin inbound Xiaomi KCP UDP socket to accepted peer")?;
        XiaomiKcpSession::from_connected_socket(self.socket, Some(&datagram.data))
    }

    /// One-session variant of [`Self::accept`] that keeps this listener usable
    /// for further connections.
    ///
    /// The per-session socket must answer from the SAME local address as the
    /// listener: the phone's client pins the server endpoint from the
    /// advertisement and drops responses from any other source port (KCP is
    /// conv-addressed but the session layer still checks the peer address).
    /// Both sockets bind the same address with `SO_REUSEADDR`; once the session
    /// socket is connected to its peer, the kernel routes that peer's
    /// datagrams to it while the listener keeps receiving new peers.
    pub fn accept_next(&mut self, timeout: Duration) -> anyhow::Result<XiaomiKcpSession> {
        let datagram = self.recv_initial_datagram(timeout)?;
        let listener_addr = self
            .socket
            .local_addr()
            .context("read inbound Xiaomi KCP listener address")?;
        let session_socket =
            bind_reusable_udp(listener_addr).context("bind per-session Xiaomi KCP UDP socket")?;
        session_socket
            .connect(datagram.peer)
            .context("pin inbound Xiaomi KCP session socket to accepted peer")?;
        XiaomiKcpSession::from_connected_socket(session_socket, Some(&datagram.data))
    }

    fn recv_initial_datagram(&mut self, timeout: Duration) -> anyhow::Result<InitialDatagram> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.socket.recv_from(&mut self.datagram_buffer) {
                Ok((length, peer)) => {
                    let data = self.datagram_buffer[..length].to_vec();
                    if validate_first_kcp_datagram(&data).is_err() {
                        continue;
                    }
                    return Ok(InitialDatagram { peer, data });
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error).context("receive initial Xiaomi KCP UDP datagram"),
            }

            let now = Instant::now();
            if now >= deadline {
                bail!(
                    "timed out waiting for a phone-initiated Xiaomi KCP session after {timeout:?}"
                );
            }
            thread::sleep(Duration::from_millis(5).min(deadline - now));
        }
    }
}

struct InitialDatagram {
    peer: SocketAddr,
    data: Vec<u8>,
}

/// Bind a UDP socket with `SO_REUSEADDR` so several sockets may share the
/// listener port (listener + per-session sockets).
fn bind_reusable_udp(bind_addr: SocketAddr) -> anyhow::Result<UdpSocket> {
    let domain = match bind_addr {
        SocketAddr::V4(_) => socket2::Domain::IPV4,
        SocketAddr::V6(_) => socket2::Domain::IPV6,
    };
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
        .context("create Xiaomi KCP UDP socket")?;
    socket
        .set_reuse_address(true)
        .context("enable Xiaomi KCP UDP socket address reuse")?;
    socket
        .bind(&bind_addr.into())
        .with_context(|| format!("bind Xiaomi KCP UDP socket on {bind_addr}"))?;
    Ok(UdpSocket::from(socket))
}

impl XiaomiKcpSession {
    /// Binds an ephemeral wildcard UDP port appropriate for `peer` and connects
    /// it to the peer's AppData-advertised KCP endpoint.
    pub fn connect(peer: SocketAddr) -> anyhow::Result<Self> {
        let bind_addr = match peer.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        Self::bind_and_connect(bind_addr, peer)
    }

    /// Same as [`Self::connect`] while allowing an explicit local address or
    /// interface address.  This is useful on hosts with VPN/TUN routes.
    pub fn bind_and_connect(bind_addr: SocketAddr, peer: SocketAddr) -> anyhow::Result<Self> {
        if bind_addr.is_ipv4() != peer.is_ipv4() {
            bail!("KCP bind address and peer address families do not match");
        }

        let socket = UdpSocket::bind(bind_addr)
            .with_context(|| format!("bind Xiaomi KCP UDP socket on {bind_addr}"))?;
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
        })
    }

    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        self.socket
            .local_addr()
            .context("read local Xiaomi KCP UDP address")
    }

    pub fn peer_addr(&self) -> anyhow::Result<SocketAddr> {
        self.socket
            .peer_addr()
            .context("read peer Xiaomi KCP UDP address")
    }

    /// Queues one message-mode KCP payload and immediately drives the state
    /// machine so the first KCP PUSH datagram is emitted without waiting for a
    /// periodic tick.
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

        let sent = self.kcp.send(payload).context("queue Xiaomi KCP message")?;
        if sent != payload.len() {
            bail!(
                "Xiaomi KCP queued only {sent} of {} message bytes",
                payload.len()
            );
        }
        self.update_now()?;
        // Xiaomi's native fork calls its direct `ikcp_flush` after enqueueing.
        // The stock crate's `update` is timer-gated after the first tick, so an
        // explicit flush is required to preserve that behavior for responses
        // sent immediately after receiving a request.
        self.kcp
            .flush()
            .context("flush queued Xiaomi KCP message immediately")
    }

    /// Feeds all currently available UDP datagrams into KCP, emits due ACKs or
    /// retransmissions, and returns every complete KCP message now available.
    pub fn poll_messages(&mut self) -> anyhow::Result<Vec<Vec<u8>>> {
        for index in 0..MAX_DATAGRAMS_PER_POLL {
            match self.socket.recv(&mut self.datagram_buffer) {
                Ok(length) => {
                    self.received_datagrams = self.received_datagrams.saturating_add(1);
                    self.received_udp_bytes = self.received_udp_bytes.saturating_add(length as u64);
                    let datagram = &self.datagram_buffer[..length];
                    validate_kcp_datagram(datagram)?;
                    self.kcp
                        .input(datagram)
                        .context("feed Xiaomi UDP datagram into KCP")?;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error).context("receive Xiaomi KCP UDP datagram"),
            }

            if index + 1 == MAX_DATAGRAMS_PER_POLL {
                bail!(
                    "Xiaomi KCP poll exceeded {MAX_DATAGRAMS_PER_POLL} datagrams; refusing unbounded work"
                );
            }
        }

        self.update_now()?;
        self.drain_messages()
    }

    /// Waits for one complete KCP message while continuing to service incoming
    /// packets and retransmission timers.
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
            thread::sleep(Duration::from_millis(5).min(deadline - now));
        }
    }

    pub fn pending_send_segments(&self) -> usize {
        self.kcp.wait_snd()
    }

    /// Drives KCP until every currently queued send segment has been
    /// acknowledged by the peer.
    ///
    /// Xiaomi's native Channel SDK performs each large stream write through a
    /// synchronous send operation.  Waiting between stream blocks avoids
    /// filling the phone's UDP receive buffer with an entire file at once,
    /// while still servicing retransmissions for dropped datagrams.  Complete
    /// application messages received while waiting are retained for the next
    /// [`Self::receive_message`] call.
    pub fn wait_send_drained(&mut self, timeout: Duration) -> anyhow::Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let received = self.poll_messages()?;
            self.pending_messages.extend(received);
            if self.pending_send_segments() == 0 {
                return Ok(());
            }

            let now = Instant::now();
            if now >= deadline {
                bail!(
                    "timed out waiting for Xiaomi KCP send queue to drain after {timeout:?} ({} segments remain)",
                    self.pending_send_segments()
                );
            }
            thread::sleep(Duration::from_millis(5).min(deadline - now));
        }
    }

    /// Services incoming UDP datagrams, retains any complete messages for the
    /// next [`Self::receive_message`] call, and flushes due KCP ACKs immediately.
    pub fn pump_keepalive(&mut self) -> anyhow::Result<()> {
        let received = self.poll_messages()?;
        self.pending_messages.extend(received);
        self.kcp
            .flush()
            .context("flush Xiaomi KCP keepalive/ACK state")
    }

    /// Number of UDP datagrams accepted from the connected peer. Exposing only
    /// counters keeps diagnostics useful without leaking endpoint or payload
    /// contents into the UI/logs.
    pub fn received_datagrams(&self) -> u64 {
        self.received_datagrams
    }

    pub fn received_udp_bytes(&self) -> u64 {
        self.received_udp_bytes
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
        // KCP deliberately uses wrapping 32-bit millisecond timestamps.
        self.epoch.elapsed().as_millis() as u32
    }

    fn update_now(&mut self) -> anyhow::Result<()> {
        let now = self.now_ms();
        self.kcp
            .update(now)
            .context("update Xiaomi KCP state machine")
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

/// Xiaomi's native `CheckFirstPacket` requires at least one standard KCP
/// segment, the fixed conversation id and sequence number zero.  Sequence zero
/// is checked by the physical session at connection establishment; subsequent
/// datagrams naturally carry later sequence/ACK values, so this shared parser
/// only validates structure and conversation id.
pub fn validate_first_kcp_datagram(datagram: &[u8]) -> anyhow::Result<()> {
    validate_kcp_datagram(datagram)?;
    let sequence_number = get_sn(datagram);
    if sequence_number != 0 {
        bail!("initial Xiaomi KCP sequence number is {sequence_number}; expected zero");
    }
    // 81 (`IKCP_CMD_PUSH`) is the only command that can carry the first
    // physical NetBus message. ACK/WASK/WINS packets cannot establish a
    // session and accepting one would let a stray datagram consume the port.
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
        // Captured from the current HyperOS native `ikcp_*` implementation
        // through a local protobuf/transport oracle. This proves that the
        // Xiaomi-specific options are local scheduling metadata and that the
        // actual UDP payload is an ordinary 24-byte KCP header followed by the
        // MiConnect message bytes.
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
        assert_eq!(accepted.received_datagrams(), 1);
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
            }
        }

        let mut sender = session(client);
        let mut receiver = session(server);
        let expected = vec![0x5a; XIAOMI_KCP_MTU * 2];
        sender.send_message(&expected).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        let actual = loop {
            let messages = receiver.poll_messages().unwrap();
            if let Some(message) = messages.into_iter().next() {
                break message;
            }
            assert!(Instant::now() < deadline, "loopback KCP receive timed out");
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(actual, expected);
    }
}
