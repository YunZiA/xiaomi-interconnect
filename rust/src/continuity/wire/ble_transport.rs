//! Physical transport implementation over Bluetooth Low Energy (BLE).
//!
//! Handles chunking/reassembly for BLE MTU limits and fulfills the
//! `PhysicalTransport` trait with `medium_type = 2` (ConnectMediumType.BLE).

use anyhow::{bail, Result};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tracing::debug;

use super::logical_channel::PhysicalTransport;
use crate::transport::connection::medium_type;
pub const GATT_CHAR_MAX_PAYLOAD_LEN: usize = 65023;

/// Header length for BLE fragmentation (`MsgWrapperTask.java:276-282`, `MsgPartInfo.java:30-43`):
/// - 2 bytes: message_id (BE)
/// - 2 bytes: total_chunks (BE)
/// - 2 bytes: chunk_index_1based (BE, 1..=total_chunks)
pub const FRAGMENT_HEADER_LEN: usize = 6;

/// Default MTU chunk size when not negotiated (typical BLE GATT write/notify chunk size)
pub const DEFAULT_BLE_CHUNK_SIZE: usize = 512;

/// Frame fragment transmitted over BLE characteristic
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BleFragment {
    pub message_id: u16,
    pub chunk_index: u16,
    pub total_chunks: u16,
    pub payload: Vec<u8>,
}

impl BleFragment {
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(FRAGMENT_HEADER_LEN + self.payload.len());
        buf.extend_from_slice(&self.message_id.to_be_bytes());
        buf.extend_from_slice(&self.total_chunks.to_be_bytes());
        buf.extend_from_slice(&self.chunk_index.saturating_add(1).to_be_bytes());
        buf.extend_from_slice(&self.payload);
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < FRAGMENT_HEADER_LEN {
            bail!("Fragment too short: {} bytes", bytes.len());
        }
        let message_id = u16::from_be_bytes([bytes[0], bytes[1]]);
        let total_chunks = u16::from_be_bytes([bytes[2], bytes[3]]);
        let chunk_num_1based = u16::from_be_bytes([bytes[4], bytes[5]]);
        if total_chunks == 0 || chunk_num_1based == 0 || chunk_num_1based > total_chunks {
            bail!(
                "Invalid BLE fragment header: total_chunks={}, current_part={}",
                total_chunks,
                chunk_num_1based
            );
        }
        let chunk_index = chunk_num_1based - 1;
        let payload = bytes[FRAGMENT_HEADER_LEN..].to_vec();

        Ok(Self {
            message_id,
            chunk_index,
            total_chunks,
            payload,
        })
    }
}

/// In-progress reassembly buffer for one fragmented message.
struct MessageReassembly {
    total_chunks: u16,
    received: HashMap<u16, Vec<u8>>,
}

/// Full-duplex BLE physical transport channel.
pub struct BleTransport {
    chunk_size: usize,
    alive: Arc<AtomicBool>,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    inbound_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
    reassembly: Mutex<HashMap<u16, MessageReassembly>>,
    next_msg_id: std::sync::atomic::AtomicU16,
}

impl BleTransport {
    /// Create a new pair of BLE transport endpoints (client and server side).
    pub fn create_pair(chunk_size: usize) -> (Self, Self) {
        let (tx_a, rx_a) = mpsc::channel(64);
        let (tx_b, rx_b) = mpsc::channel(64);

        let alive_a = Arc::new(AtomicBool::new(true));
        let alive_b = Arc::new(AtomicBool::new(true));

        let transport_a = Self {
            chunk_size,
            alive: alive_a,
            outbound_tx: tx_b,
            inbound_rx: Mutex::new(rx_a),
            reassembly: Mutex::new(HashMap::new()),
            next_msg_id: std::sync::atomic::AtomicU16::new(1),
        };

        let transport_b = Self {
            chunk_size,
            alive: alive_b,
            outbound_tx: tx_a,
            inbound_rx: Mutex::new(rx_b),
            reassembly: Mutex::new(HashMap::new()),
            next_msg_id: std::sync::atomic::AtomicU16::new(1),
        };

        (transport_a, transport_b)
    }

    /// Create a single transport handle connected to external GATT write/notify channels.
    pub fn from_channels(
        outbound_tx: mpsc::Sender<Vec<u8>>,
        inbound_rx: mpsc::Receiver<Vec<u8>>,
        chunk_size: usize,
    ) -> Self {
        Self {
            chunk_size,
            alive: Arc::new(AtomicBool::new(true)),
            outbound_tx,
            inbound_rx: Mutex::new(inbound_rx),
            reassembly: Mutex::new(HashMap::new()),
            next_msg_id: std::sync::atomic::AtomicU16::new(1),
        }
    }
}

impl PhysicalTransport for BleTransport {
    fn medium_type(&self) -> u32 {
        medium_type::BLE
    }

    fn send_payload(&self, data: &[u8]) -> impl Future<Output = Result<()>> + Send {
        let data = data.to_vec();
        async move {
            if !self.alive.load(Ordering::Acquire) {
                bail!("BLE transport is closed");
            }
            if data.len() > GATT_CHAR_MAX_PAYLOAD_LEN {
                bail!(
                    "Payload exceeds BLE GATT max size ({} > {})",
                    data.len(),
                    GATT_CHAR_MAX_PAYLOAD_LEN
                );
            }

            let msg_id = self.next_msg_id.fetch_add(1, Ordering::Relaxed);
            let payload_chunk_cap = self.chunk_size.saturating_sub(FRAGMENT_HEADER_LEN).max(1);
            let chunks: Vec<&[u8]> = data.chunks(payload_chunk_cap).collect();
            let total_chunks = chunks.len() as u16;

            for (idx, chunk) in chunks.into_iter().enumerate() {
                let fragment = BleFragment {
                    message_id: msg_id,
                    chunk_index: idx as u16,
                    total_chunks,
                    payload: chunk.to_vec(),
                };
                self.outbound_tx
                    .send(fragment.encode())
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("Failed to deliver fragment to BLE outbound queue")
                    })?;
            }

            debug!(
                msg_id,
                total_chunks,
                bytes = data.len(),
                "Dispatched BLE payload"
            );
            Ok(())
        }
    }

    fn receive_payload(&mut self) -> impl Future<Output = Result<Vec<u8>>> + Send {
        async move {
            let mut rx = self.inbound_rx.lock().await;

            loop {
                let raw_bytes = match rx.recv().await {
                    Some(b) => b,
                    None => {
                        self.alive.store(false, Ordering::Release);
                        bail!("BLE inbound stream closed");
                    }
                };

                let fragment = BleFragment::decode(&raw_bytes)?;
                let mut reassembly_map = self.reassembly.lock().await;

                let entry = reassembly_map
                    .entry(fragment.message_id)
                    .or_insert_with(|| MessageReassembly {
                        total_chunks: fragment.total_chunks,
                        received: HashMap::new(),
                    });

                entry
                    .received
                    .insert(fragment.chunk_index, fragment.payload);

                if entry.received.len() == entry.total_chunks as usize {
                    let mut complete = Vec::new();
                    for idx in 0..entry.total_chunks {
                        if let Some(part) = entry.received.get(&idx) {
                            complete.extend_from_slice(part);
                        } else {
                            bail!("Missing chunk {} during reassembly", idx);
                        }
                    }
                    let msg_id = fragment.message_id;
                    reassembly_map.remove(&msg_id);
                    debug!(
                        msg_id,
                        bytes = complete.len(),
                        "Reassembled complete BLE payload"
                    );
                    return Ok(complete);
                }
            }
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
        async move {
            self.alive.store(false, Ordering::Release);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn transmits_and_reassembles_payload_over_ble_transport() {
        let (client, mut server) = BleTransport::create_pair(64);
        assert_eq!(client.medium_type(), 2);
        assert_eq!(server.medium_type(), 2);

        let large_text = "This is a test payload for BLE fragment reassembly across HyperOS interconnect channels."
            .repeat(3);
        let original_bytes = large_text.into_bytes();
        let bytes_to_send = original_bytes.clone();

        let client_task = tokio::spawn(async move {
            client.send_payload(&bytes_to_send).await.expect("send ok");
        });
        let received = server.receive_payload().await.expect("receive ok");
        client_task.await.unwrap();

        assert_eq!(received, original_bytes);
    }

    #[test]
    fn ble_fragment_wire_header_matches_msg_part_info() {
        let frag = BleFragment {
            message_id: 7,
            chunk_index: 0,
            total_chunks: 3,
            payload: vec![0xAA, 0xBB],
        };
        let encoded = frag.encode();
        // [msg_id=7 (0x0007), total_chunks=3 (0x0003), chunk_index_1based=1 (0x0001)]
        assert_eq!(&encoded[..6], &[0x00, 0x07, 0x00, 0x03, 0x00, 0x01]);
        assert_eq!(BleFragment::decode(&encoded).unwrap(), frag);
    }
}
