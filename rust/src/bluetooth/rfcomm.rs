//! Classic Bluetooth RFCOMM server for Xiaomi Interconnect.
//!
//! Linux/BlueZ port of `com.xiaomi.continuity.proxy.BluetoothRfcommServerStubImpl`:
//! registers the Xiaomi RFCOMM SDP profile (`98b97136-…`), accepts per-peer
//! connections (max 7), and frames bulk data with the 5-byte
//! `[flag | total_len BE16 | chunk_len BE16]` header.
#![cfg_attr(not(target_os = "linux"), allow(unused_imports, dead_code))]

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
#[cfg(target_os = "linux")]
use bluer::rfcomm::{Profile, ProfileHandle, Role, Stream};
#[cfg(target_os = "linux")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(target_os = "linux")]
use tokio_stream::StreamExt;

use super::bluez_adapter::Session;

#[cfg(target_os = "linux")]
pub use super::bluez_adapter::Address;
/// Portable stand-in for `bluer::Address` off Linux so the shared API surface
/// (queues, reassembler, event types) still type-checks on any host.
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Address(pub [u8; 6]);

#[cfg(not(target_os = "linux"))]
impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let a = self.0;
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            a[0], a[1], a[2], a[3], a[4], a[5]
        )
    }
}
use super::constants::XIAOMI_RFCOMM_UUID;

/// SDP service record names used by the Android stub.
pub const NAME_SECURE: &str = "BluetoothRfcommServerSecure";
pub const NAME_INSECURE: &str = "BluetoothRfcommServerInsecure";

/// Frame flag: first/only chunk — resets the peer reassembly buffer.
pub const RFCOMM_START: u8 = 0;
/// Frame flag: middle chunk — appends to the peer buffer.
pub const RFCOMM_CONTINUE: u8 = 1;
/// Frame flag: last chunk of a multi-chunk message.
pub const RFCOMM_END: u8 = 2;
/// Frame flag: `RFCOMM_MARK` reserved marker chunk (kept for parity).
pub const RFCOMM_MARK: u8 = 3;

/// Per-frame chunk ceiling (`RFCOMM_MAX_MTU`).
pub const RFCOMM_MAX_MTU: usize = 766;
/// Maximum total payload that can be reassembled (`RFCOMM_MAX_SIZE`).
pub const RFCOMM_MAX_SIZE: usize = 36864;
/// Wire header length (`RFCOMM_PACKET_HEADER`).
pub const RFCOMM_PACKET_HEADER: usize = 5;
/// Maximum concurrent RFCOMM sessions (`MAX_DEVICES`).
pub const MAX_DEVICES: usize = 7;

/// `PackDataHeader` — prepend `[flag, total_len BE16, chunk_len BE16]` to `data`.
pub fn pack_data_header(flag: u8, total_len: usize, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RFCOMM_PACKET_HEADER + data.len());
    out.push(flag);
    out.push(((total_len >> 8) & 0xFF) as u8);
    out.push((total_len & 0xFF) as u8);
    out.push(((data.len() >> 8) & 0xFF) as u8);
    out.push((data.len() & 0xFF) as u8);
    out.extend_from_slice(data);
    out
}

/// `ConnectedThread.write` — split `data` into MTU-sized frames.
pub fn encode_frames(data: &[u8]) -> Vec<Vec<u8>> {
    let total = data.len();
    let mut frames = Vec::new();
    if total <= RFCOMM_MAX_MTU {
        frames.push(pack_data_header(RFCOMM_START, total, data));
        return frames;
    }
    let mut offset = 0;
    while offset < total {
        let end = (offset + RFCOMM_MAX_MTU).min(total);
        let flag = if offset == 0 {
            RFCOMM_START
        } else if end == total {
            RFCOMM_END
        } else {
            RFCOMM_CONTINUE
        };
        frames.push(pack_data_header(flag, total, &data[offset..end]));
        offset = end;
    }
    frames
}

/// Inbound frame reassembler — port of `ConnectedThread.lambda$run$0`.
///
/// Feed raw stream chunks with [`Self::feed`]; completed messages come out in
/// order. A `START` frame resets the accumulation buffer, `CONTINUE`/`END`
/// append. Buffers are bounded by `RFCOMM_MAX_SIZE`.
#[derive(Default)]
pub struct PacketReassembler {
    /// Unconsumed stream bytes (< one complete frame).
    stream_buf: Vec<u8>,
    /// Accumulated message payload for the current sequence.
    msg_buf: Vec<u8>,
}

impl PacketReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Consume a raw read; returns every message completed by this chunk.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.stream_buf.extend_from_slice(chunk);
        let mut done = Vec::new();
        loop {
            if self.stream_buf.len() < RFCOMM_PACKET_HEADER {
                break;
            }
            let flag = self.stream_buf[0];
            let total_len =
                ((self.stream_buf[1] as usize) << 8) | self.stream_buf[2] as usize;
            let chunk_len =
                ((self.stream_buf[3] as usize) << 8) | self.stream_buf[4] as usize;
            if total_len > RFCOMM_MAX_SIZE || chunk_len > RFCOMM_MAX_MTU {
                warn!(
                    total_len,
                    chunk_len,
                    "RFCOMM peer declared oversize message or chunk; resetting reassembler"
                );
                self.stream_buf.clear();
                self.msg_buf.clear();
                break;
            }
            if self.stream_buf.len() < RFCOMM_PACKET_HEADER + chunk_len {
                break;
            }
            match flag {
                RFCOMM_START => self.msg_buf.clear(),
                RFCOMM_CONTINUE | RFCOMM_END => {}
                RFCOMM_MARK => {
                    self.stream_buf.drain(..RFCOMM_PACKET_HEADER + chunk_len);
                    continue;
                }
                _ => {
                    warn!(flag, "RFCOMM unknown frame flag; dropping frame");
                    self.stream_buf.drain(..RFCOMM_PACKET_HEADER + chunk_len);
                    continue;
                }
            }
            self.msg_buf
                .extend_from_slice(&self.stream_buf[RFCOMM_PACKET_HEADER..RFCOMM_PACKET_HEADER + chunk_len]);
            self.stream_buf.drain(..RFCOMM_PACKET_HEADER + chunk_len);
            if self.msg_buf.len() >= total_len {
                if self.msg_buf.len() == total_len {
                    done.push(std::mem::take(&mut self.msg_buf));
                } else {
                    // Over-accumulated (missing START) — resync.
                    self.msg_buf.clear();
                }
            }
        }
        done
    }
}

/// Queue entry delivered to the IDM layer for each completed peer message.
#[derive(Debug)]
pub struct RfcommInbound {
    pub peer: Address,
    pub data: Vec<u8>,
}

/// Events emitted per accepted session (mirrors `CALL_BACK_*` constants).
#[derive(Debug)]
pub enum RfcommEvent {
    Connected(Address),
    DataReceived(Address, Vec<u8>),
    Disconnected(Address),
}

/// Linux RFCOMM server — BlueZ `Profile1` registration + accept/dispatch loop.
#[cfg(target_os = "linux")]
pub struct RfcommServer {
    profile: Option<ProfileHandle>,
    worker: Option<JoinHandle<()>>,
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    sessions: Arc<tokio::sync::Mutex<HashMap<Address, mpsc::Sender<Vec<u8>>>>>,
}

#[cfg(target_os = "linux")]
impl RfcommServer {
    /// Register the Xiaomi profile and start accepting connections.
    ///
    /// `secure = true` mirrors `listenUsingRfcommWithServiceRecord`
    /// (RequireAuthentication), `false` mirrors the insecure record.
    /// `event_tx` receives connect/disconnect/data callbacks.
    pub async fn start(
        session: &Session,
        secure: bool,
        event_tx: mpsc::Sender<RfcommEvent>,
    ) -> Result<Self> {
        let profile = Profile {
            uuid: XIAOMI_RFCOMM_UUID,
            name: Some(if secure { NAME_SECURE } else { NAME_INSECURE }.to_string()),
            role: Some(Role::Server),
            require_authentication: Some(secure),
            require_authorization: Some(false),
            auto_connect: Some(true),
            ..Default::default()
        };
        let handle = session
            .register_profile(profile)
            .await
            .context("Failed to register Xiaomi RFCOMM profile with BlueZ")?;
        info!(secure, "Registered Xiaomi RFCOMM profile (SDP record up)");

        let sessions: Arc<tokio::sync::Mutex<HashMap<Address, mpsc::Sender<Vec<u8>>>>> =
            Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let worker_sessions = sessions.clone();

        let worker = tokio::spawn(async move {
            let mut handle = handle;
            loop {
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    req = handle.next() => {
                        match req {
                            Some(req) => {
                                let peer = req.device();
                                let count = worker_sessions.lock().await.len();
                                if count >= MAX_DEVICES {
                                    warn!(%peer, "RFCOMM max devices reached; rejecting");
                                    drop(req);
                                    continue;
                                }
                                match req.accept() {
                                    Ok(stream) => {
                                        let _ = event_tx.send(RfcommEvent::Connected(peer)).await;
                                        let (tx, rx) = mpsc::channel::<Vec<u8>>(16);
                                        worker_sessions.lock().await.insert(peer, tx);
                                        tokio::spawn(Self::session_loop(
                                            peer,
                                            stream,
                                            rx,
                                            event_tx.clone(),
                                            worker_sessions.clone(),
                                        ));
                                    }
                                    Err(err) => warn!(%peer, ?err, "RFCOMM accept failed"),
                                }
                            }
                            None => {
                                warn!("BlueZ profile handle stream ended");
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            profile: None, // moved into worker task
            worker: Some(worker),
            stop_tx: Some(stop_tx),
            sessions,
        })
    }

    async fn session_loop(
        peer: Address,
        mut stream: Stream,
        mut outbox: mpsc::Receiver<Vec<u8>>,
        event_tx: mpsc::Sender<RfcommEvent>,
        sessions: Arc<tokio::sync::Mutex<HashMap<Address, mpsc::Sender<Vec<u8>>>>>,
    ) {
        let mut reasm = PacketReassembler::new();
        let mut buf = vec![0u8; RFCOMM_MAX_SIZE.min(64 * 1024)];
        loop {
            tokio::select! {
                msg = outbox.recv() => {
                    match msg {
                        Some(data) => {
                            for frame in encode_frames(&data) {
                                if let Err(err) = stream.write_all(&frame).await {
                                    warn!(%peer, ?err, "RFCOMM write failed");
                                    break;
                                }
                            }
                        }
                        None => break,
                    }
                }
                res = stream.read(&mut buf) => {
                    match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            for msg in reasm.feed(&buf[..n]) {
                                let _ = event_tx
                                    .send(RfcommEvent::DataReceived(peer, msg))
                                    .await;
                            }
                        }
                    }
                }
            }
        }
        sessions.lock().await.remove(&peer);
        let _ = event_tx.send(RfcommEvent::Disconnected(peer)).await;
        debug!(%peer, "RFCOMM session closed");
    }

    /// Send payload to a connected peer (queued per-session, `sendData` in Java).
    pub async fn send_to(&self, peer: &Address, data: Vec<u8>) -> Result<()> {
        let tx = {
            let sessions = self.sessions.lock().await;
            sessions.get(peer).cloned()
        };
        match tx {
            Some(tx) => tx
                .send(data)
                .await
                .context("RFCOMM peer session closed"),
            None => anyhow::bail!("No RFCOMM session for peer {}", peer),
        }
    }

    /// Stop accepting and tear down the profile registration.
    pub async fn stop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(true);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub struct RfcommServer;

#[cfg(not(target_os = "linux"))]
impl RfcommServer {
    pub async fn start(
        _session: &Session,
        _secure: bool,
        _event_tx: mpsc::Sender<RfcommEvent>,
    ) -> Result<Self> {
        anyhow::bail!("RFCOMM is only supported on Linux")
    }
    pub async fn send_to(&self, _peer: &Address, _data: Vec<u8>) -> Result<()> {
        anyhow::bail!("RFCOMM is only supported on Linux")
    }
    pub async fn stop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_data_header_layout() {
        let framed = pack_data_header(RFCOMM_START, 0x1234, &[0xAA, 0xBB]);
        assert_eq!(&framed[..5], &[0x00, 0x12, 0x34, 0x00, 0x02]);
        assert_eq!(&framed[5..], &[0xAA, 0xBB]);
    }

    #[test]
    fn encode_frames_single_chunk() {
        let frames = encode_frames(&[1, 2, 3]);
        assert_eq!(frames.len(), 1);
        assert_eq!(&frames[0][..5], &[RFCOMM_START, 0, 3, 0, 3]);
    }

    #[test]
    fn encode_frames_multi_chunk_flags() {
        let data = vec![0xAB; RFCOMM_MAX_MTU * 2 + 1];
        let frames = encode_frames(&data);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0][0], RFCOMM_START);
        assert_eq!(frames[1][0], RFCOMM_CONTINUE);
        assert_eq!(frames[2][0], RFCOMM_END);
        // All frames carry the same declared total.
        let total = ((frames[0][1] as usize) << 8) | frames[0][2] as usize;
        assert_eq!(total, data.len());
    }

    #[test]
    fn reassembler_roundtrip_single_and_multi() {
        // Single-chunk message.
        let mut reasm = PacketReassembler::new();
        let frames = encode_frames(b"hello");
        let flat: Vec<u8> = frames.concat();
        let out = reasm.feed(&flat);
        assert_eq!(out, vec![b"hello".to_vec()]);

        // Multi-chunk message split across arbitrary read boundaries.
        let payload = vec![0x5Au8; RFCOMM_MAX_MTU + 10];
        let frames = encode_frames(&payload);
        let flat: Vec<u8> = frames.concat();
        let mut reasm = PacketReassembler::new();
        let mut out = Vec::new();
        for piece in flat.chunks(97) {
            out.extend(reasm.feed(piece));
        }
        assert_eq!(out, vec![payload]);
    }

    #[test]
    fn reassembler_pipelined_messages() {
        let f1 = encode_frames(b"one");
        let f2 = encode_frames(b"two-two");
        let mut flat = f1.concat();
        flat.extend(f2.concat());
        let mut reasm = PacketReassembler::new();
        let out = reasm.feed(&flat);
        assert_eq!(out, vec![b"one".to_vec(), b"two-two".to_vec()]);
    }

    #[test]
    fn reassembler_rejects_oversize_and_ignores_mark_frames() {
        let mut reasm = PacketReassembler::new();
        // Oversize header should be rejected before waiting for chunk_len bytes
        let oversize_hdr = [RFCOMM_START, 0xFF, 0xFF, 0x10, 0x00];
        assert!(reasm.feed(&oversize_hdr).is_empty());

        // RFCOMM_MARK and unknown flags should be drained without polluting msg_buf
        let mut stream = Vec::new();
        stream.extend(pack_data_header(RFCOMM_START, 4, b"ab"));
        stream.extend(pack_data_header(RFCOMM_MARK, 4, b"XX"));
        stream.extend(pack_data_header(99, 4, b"YY"));
        stream.extend(pack_data_header(RFCOMM_END, 4, b"cd"));
        assert_eq!(reasm.feed(&stream), vec![b"abcd".to_vec()]);
    }
}
