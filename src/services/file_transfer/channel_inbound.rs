//! MiShare（`miShareBasic` / `ExpressDataSocket`）入站 TLV 帧编解码、加解密与 TCP 接收辅助。

use crate::continuity::channel_rpc::*;
use super::FileTransferEngine;
use std::{path::{Path,PathBuf},time::Duration};
use anyhow::{bail, Context};
use aes_gcm::{Aes256Gcm,Nonce,aead::AeadInOut};

static NEXT_EXPRESS_TCP_PORT: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(14931);

/// 入站 `ExpressDataSocket` TCP 接收缓冲区大小（4 MiB）。
///
/// 必须在 `listen()` 之前设置于监听套接字上，以确保三次握手 `SYN-ACK` 协商出充足的
/// RFC 7323 窗口缩放因子（`WSOPT`）；仅在 `accept()` 之后再调大在 Windows 等平台上无法突破握手期窗口上限。
const EXPRESS_TCP_SOCKET_BUFFER_SIZE: usize = 4 * 1024 * 1024;

fn bind_express_tcp_listener_at(port: u16) -> std::io::Result<std::net::TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    #[cfg(unix)]
    let _ = socket.set_reuse_address(true);
    let _ = socket.set_recv_buffer_size(EXPRESS_TCP_SOCKET_BUFFER_SIZE);
    let bind_addr = std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        port,
    );
    socket.bind(&bind_addr.into())?;
    socket.listen(16)?;
    Ok(std::net::TcpListener::from(socket))
}

pub(crate) fn bind_express_tcp_listener() -> std::io::Result<std::net::TcpListener> {
    for _ in 0..30 {
        let port = NEXT_EXPRESS_TCP_PORT
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |cur| Some(if cur >= 14960 { 14931 } else { cur + 1 }),
            )
            .unwrap_or(14931);
        if let Ok(listener) = bind_express_tcp_listener_at(port) {
            return Ok(listener);
        }
    }
    bind_express_tcp_listener_at(0)
}


/// 处理可能封装在 `TlvExpressFrame::Bytes`（`[0x01, 0x01, 0xff, 0xff]`）中的 MiShare 控制帧。
pub fn handle_mishare_business_payload(
    context: &FileTransferEngine,
    payload: &[u8],
    authenticated_account: Option<&str>,
    alive: &mut dyn FnMut() -> bool,
) -> Option<Vec<u8>> {
    let is_express_tlv = payload.starts_with(&[0x01, 0x01, 0xff, 0xff]);
    let raw_proto_slice = if let Ok(
        crate::services::file_transfer::protocol::TlvExpressFrame::Bytes(tlv_b),
    ) = crate::services::file_transfer::protocol::TlvExpressFrame::decode(payload)
    {
        tlv_b.data
    } else if is_express_tlv {
        payload
            .windows(3)
            .position(|w| w == &[0x08, 0x01, 0x12] || w == &[0x08, 0x07, 0x12])
            .map(|pos| payload[pos..].to_vec())
            .unwrap_or_else(|| payload.to_vec())
    } else {
        payload.to_vec()
    };
    let raw_resp =
        crate::services::file_transfer::protocol::try_handle_mishare_control_frame_for_peer(
            context,
            &raw_proto_slice,
            authenticated_account,
            alive,
        )?;
    if is_express_tlv {
        Some(wrap_tlv_tag2_frame(&raw_resp))
    } else {
        Some(raw_resp)
    }
}




pub fn build_tlv_handshake_frame(data_port: u16, transport_key: &[u8; 32]) -> Vec<u8> {
    let mut subnodes = Vec::new();
    // 节点 0：type 3 (INT32), tag 0, len 4, val = 0 (status = 0)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&0_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&0_i32.to_be_bytes());

    // 节点 1：type 3 (INT32), tag 1, len 4, val = 1 (ab = 1, advance_channel)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&1_i32.to_be_bytes());
    // 节点 2：type 3 (INT32), tag 2, len 4, val = 0 (enable_multilinks = 0)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&2_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&0_i32.to_be_bytes());

    // 节点 3：type 3 (INT32), tag 3, len 4, val = data_port
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&i32::from(data_port).to_be_bytes());

    // 节点 4：type 5 (STRING/BYTES), tag 4, len 32, val = transport_key
    subnodes.extend_from_slice(&5_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u16.to_be_bytes());
    subnodes.extend_from_slice(&32_u32.to_be_bytes());
    subnodes.extend_from_slice(transport_key);
    // 节点 5：type 1 (INT8), tag 5, len 1, val = 1 (data_conns = 1)
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&5_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u32.to_be_bytes());
    subnodes.push(1);
    // 节点 6：type 1 (INT8), tag 6, len 1, val = 1 (use_primary = 1)
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&6_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u32.to_be_bytes());
    subnodes.push(1);
    // TlvHandshake 节点：type 0x0100 (TlvNodes), tag 1
    let handshake_len = u32::try_from(subnodes.len()).unwrap();
    let mut handshake_node = Vec::with_capacity(8 + subnodes.len());
    handshake_node.extend_from_slice(&0x0100_u16.to_be_bytes());
    handshake_node.extend_from_slice(&1_u16.to_be_bytes());
    handshake_node.extend_from_slice(&handshake_len.to_be_bytes());
    handshake_node.extend_from_slice(&subnodes);

    // TlvOneOfNodes 载荷：变体 tag (u16 BE) = 1 (TlvHandshake) + handshake_node
    let mut oneof_body = Vec::with_capacity(2 + handshake_node.len());
    oneof_body.extend_from_slice(&1_u16.to_be_bytes());
    oneof_body.extend_from_slice(&handshake_node);

    // 根级 TlvExpressFrame：type 0x0101 (TlvOneOfNodes), tag 0xffff
    let root_len = u32::try_from(oneof_body.len()).unwrap();
    let mut root_frame = Vec::with_capacity(8 + oneof_body.len());
    root_frame.extend_from_slice(&0x0101_u16.to_be_bytes());
    root_frame.extend_from_slice(&0xffff_u16.to_be_bytes());
    root_frame.extend_from_slice(&root_len.to_be_bytes());
    root_frame.extend_from_slice(&oneof_body);
    root_frame
}

pub fn wrap_tlv_tag2_frame(payload: &[u8]) -> Vec<u8> {
    crate::services::file_transfer::protocol::TlvExpressFrame::Bytes(
        crate::services::file_transfer::protocol::TlvBytes {
            version: 1,
            data: payload.to_vec(),
            msg_type: 0,
        },
    )
    .encode()
}

pub fn parse_tlv_stream_snd(data: &[u8]) -> (i32, String, String) {
    let mut pos = 18;
    let mut stream_id = 0i32;
    let mut filename = String::new();
    let mut task_id = String::new();
    while pos + 8 <= data.len() {
        let t_sub = match data[pos..pos+2].try_into() {
            Ok(b) => u16::from_be_bytes(b),
            Err(_) => break,
        };
        let tag_sub = match data[pos+2..pos+4].try_into() {
            Ok(b) => u16::from_be_bytes(b),
            Err(_) => break,
        };
        let len_sub = match data[pos+4..pos+8].try_into() {
            Ok(b) => u32::from_be_bytes(b) as usize,
            Err(_) => break,
        };
        pos += 8;
        if pos + len_sub > data.len() {
            break;
        }
        let val = &data[pos..pos+len_sub];
        pos += len_sub;
        if tag_sub == 1 && t_sub == 3 && len_sub == 4 {
            if let Ok(b) = val.try_into() {
                stream_id = i32::from_be_bytes(b);
            }
        } else if tag_sub == 4 && t_sub == 5 {
            filename = String::from_utf8_lossy(val).to_string();
        } else if tag_sub == 5 && t_sub == 5 {
            task_id = String::from_utf8_lossy(val).to_string();
        }
    }
    (stream_id, filename, task_id)
}

pub fn build_stream_rcv_begin(stream_id: i32, mode: i32) -> Vec<u8> {
    let mut subnodes = Vec::with_capacity(48);
    // 子节点 0：tag 0, type 3 (INT32), len 4, val = 0 (status = success)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&0_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&0_i32.to_be_bytes());

    // 子节点 1：tag 1, type 3 (INT32), len 4, val = stream_id
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&stream_id.to_be_bytes());

    // 子节点 2：tag 2, type 3 (INT32), len 4, val = mode (3 = file)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&2_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&mode.to_be_bytes());
    // 节点 4：type 0x0100 (TlvNodes), tag 4
    let node_len = u32::try_from(subnodes.len()).unwrap_or(0);
    let mut node = Vec::with_capacity(8 + subnodes.len());
    node.extend_from_slice(&0x0100_u16.to_be_bytes());
    node.extend_from_slice(&4_u16.to_be_bytes());
    node.extend_from_slice(&node_len.to_be_bytes());
    node.extend_from_slice(&subnodes);

    // 根帧：type 0x0101 (TlvOneOfNodes), tag 0xffff
    let mut oneof_body = Vec::with_capacity(2 + node.len());
    oneof_body.extend_from_slice(&4_u16.to_be_bytes()); // variant_tag = 4 (STREAM_RCV_BEGIN)
    oneof_body.extend_from_slice(&node);

    let root_len = u32::try_from(oneof_body.len()).unwrap_or(0);
    let mut root_frame = Vec::with_capacity(8 + oneof_body.len());
    root_frame.extend_from_slice(&0x0101_u16.to_be_bytes());
    root_frame.extend_from_slice(&0xffff_u16.to_be_bytes());
    root_frame.extend_from_slice(&root_len.to_be_bytes());
    root_frame.extend_from_slice(&oneof_body);

    root_frame
}

pub fn build_stream_rcv_end(stream_id: i32, result_code: i32) -> Vec<u8> {
    let mut subnodes = Vec::with_capacity(48);
    // 子节点 0：tag 0, type 3 (INT32), len 4, val = 0 (status = success)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&0_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&0_i32.to_be_bytes());

    // 子节点 1：tag 1, type 3 (INT32), len 4, val = stream_id
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&stream_id.to_be_bytes());

    // 子节点 2：tag 2, type 3 (INT32), len 4, val = result_code (0 = success)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&2_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&result_code.to_be_bytes());

    // 节点 5：type 0x0100 (TlvNodes), tag 5
    let node_len = u32::try_from(subnodes.len()).unwrap_or(0);
    let mut node = Vec::with_capacity(8 + subnodes.len());
    node.extend_from_slice(&0x0100_u16.to_be_bytes());
    node.extend_from_slice(&5_u16.to_be_bytes());
    node.extend_from_slice(&node_len.to_be_bytes());
    node.extend_from_slice(&subnodes);

    // 根帧：type 0x0101 (TlvOneOfNodes), tag 0xffff
    let mut oneof_body = Vec::with_capacity(2 + node.len());
    oneof_body.extend_from_slice(&5_u16.to_be_bytes()); // variant_tag = 5 (STREAM_RCV_END)
    oneof_body.extend_from_slice(&node);

    let root_len = u32::try_from(oneof_body.len()).unwrap_or(0);
    let mut root_frame = Vec::with_capacity(8 + oneof_body.len());
    root_frame.extend_from_slice(&0x0101_u16.to_be_bytes());
    root_frame.extend_from_slice(&0xffff_u16.to_be_bytes());
    root_frame.extend_from_slice(&root_len.to_be_bytes());
    root_frame.extend_from_slice(&oneof_body);
    root_frame
}

/// 使用预初始化的 [`Aes256Gcm`] 原地解密 `ExpressDataSocket` 载荷（`nonce[12] || tag[16] || ciphertext`）。
///
/// 解密成功后返回输入缓冲区内的明文切片（`&payload[28..]`），避免逐帧分配临时密文拷贝缓冲。
pub fn decrypt_express_data_payload_in_place<'a>(
    cipher: &Aes256Gcm,
    payload: &'a mut [u8],
) -> anyhow::Result<&'a [u8]> {
    if payload.len() < 12 + 16 {
        bail!("ExpressData payload too short for AES-GCM");
    }
    let (header, ciphertext) = payload.split_at_mut(28);
    let nonce = Nonce::try_from(&header[..12]).expect("12-byte AES-GCM nonce");
    let tag = aes_gcm::Tag::try_from(&header[12..28]).expect("16-byte AES-GCM tag");
    cipher
        .decrypt_inout_detached(&nonce, &[], ciphertext.into(), &tag)
        .map_err(|e| anyhow::anyhow!("AES-GCM decrypt error: {e}"))?;
    Ok(ciphertext)
}

pub fn decrypt_express_data_payload(key: &[u8; 32], payload: &[u8]) -> anyhow::Result<Vec<u8>> {
    let cipher = new_channel_cipher(key);
    let mut buf = payload.to_vec();
    let decrypted = decrypt_express_data_payload_in_place(&cipher, &mut buf)?;
    Ok(decrypted.to_vec())
}

/// 在用户下载目录中构造入站临时 `.part` 文件路径，使传输完成时可直接同盘原子 `rename`；
/// 仅当下载目录尚不可创建时回退到系统临时目录。
pub(crate) fn prepare_inbound_part_path(context: &FileTransferEngine, tag_suffix: &str) -> PathBuf {
    let downloads_dir = context.download_dir();
    if std::fs::create_dir_all(&downloads_dir).is_ok() {
        downloads_dir.join(format!(".mishare_inbound_{tag_suffix}.part"))
    } else {
        std::env::temp_dir().join(format!("mishare_inbound_{tag_suffix}.part"))
    }
}

/// 线路文件名只能是一个文件名分量，目录由本机选择。两类分隔符在所有宿主上均拒绝。
pub(super) fn validate_inbound_name(name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !name.trim().is_empty() && !name.contains(['/', '\\', '\0'])
            && Path::new(name).file_name() == Some(std::ffi::OsStr::new(name)),
        "互传文件名无效"
    );
    Ok(())
}

/// 将已刷盘关闭的 `.part` 临时文件提交到目标目录（优先零拷贝 `rename`，跨挂载点时回退为 `copy` + 删除）。
pub(crate) fn finalize_inbound_part_file_into_dir(
    part_path: &Path,
    downloads_dir: &Path,
    file_name: &str,
) -> anyhow::Result<(PathBuf, i64)> {
    validate_inbound_name(file_name)?;
    std::fs::create_dir_all(downloads_dir).context("create MiShare downloads directory")?;
    let target = crate::services::file_transfer::engine::unique_destination_path(
        &downloads_dir.join(file_name),
    );
    let final_sz = std::fs::metadata(part_path)
        .map(|m| m.len() as i64)
        .context("stat MiShare inbound temporary file")?;
    if std::fs::rename(part_path, &target).is_err() {
        std::fs::copy(part_path, &target).context("copy MiShare inbound file across mounts")?;
        let _ = std::fs::remove_file(part_path);
    }
    Ok((target, final_sz))
}

pub(crate) fn finalize_inbound_part_file(
    context: &FileTransferEngine,
    part_path: &Path,
    file_name: &str,
) -> anyhow::Result<(PathBuf, i64)> {
    let downloads_dir = context.download_dir();
    finalize_inbound_part_file_into_dir(part_path, &downloads_dir, file_name)
}

/// 互传入站通道的异常退出守卫：若通道在完成前断开，负责清理残留 `.part` 文件并将任务标为失败。
pub(crate) struct MishareInboundFinalizer {
    pub(crate) context: std::sync::Arc<FileTransferEngine>,
    pub(crate) shared_meta: std::sync::Arc<std::sync::Mutex<(String, String, usize)>>,
    pub(crate) received_bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// 只有兼容 TCP 通道使用外置临时文件，原生流自行管理下载目录中的文件。
    pub(crate) temp_file_path: Option<PathBuf>,
    pub(crate) active: std::sync::atomic::AtomicBool,
}

impl MishareInboundFinalizer {
    pub(crate) fn begin(&self) {
        self.active
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn finish(&self) {
        self.active
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for MishareInboundFinalizer {
    fn drop(&mut self) {
        if !self.active.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let (tid, fname, expected) = self
            .shared_meta
            .lock()
            .map(|guard| (guard.0.clone(), guard.1.clone(), guard.2))
            .unwrap_or_else(|_| (String::new(), String::new(), 0));
        let received = self
            .received_bytes
            .load(std::sync::atomic::Ordering::SeqCst);
        if let Some(path) = &self.temp_file_path {
            let _ = std::fs::remove_file(path);
        }
        if tid.is_empty()
            || self.context.is_cancelled(&tid)
            || self.context.get_progress(&tid).is_some_and(|p| p.phase.is_terminal())
        {
            return;
        }
        self.context.report_failure(
            &tid,
            &fname,
            received as i64,
            expected.max(1) as i64,
            "对方取消发送，传输未完成",
        );
        tracing::info!(
            %tid,
            received,
            expected,
            "MiShare inbound channel closed before completion; transfer marked as failed"
        );
    }
}

/// 启动 `ExpressDataSocket` 入站 TCP 接收线程。
///
/// 关键约束：在置位 `eof_reached` 前必须先 `flush` 并关闭底层文件句柄，否则在 Windows NTFS 上
/// 控制线程随后执行 `std::fs::rename` 会触发句柄共享冲突（`ERROR_SHARING_VIOLATION`），或读到未刷盘长度。
pub(crate) fn spawn_express_data_socket_receiver(
    context: std::sync::Arc<FileTransferEngine>,
    tcp_listener: std::net::TcpListener,
    data_port: u16,
    transport_key: [u8; 32],
    temp_file_path: PathBuf,
    shared_meta: std::sync::Arc<std::sync::Mutex<(String, String, usize)>>,
    stream_id_store: std::sync::Arc<std::sync::atomic::AtomicI32>,
    eof_reached: std::sync::Arc<std::sync::atomic::AtomicBool>,
    received_bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    admission: std::sync::Arc<super::receive_gate::ExpressReceiveGate>,
    alive: impl Fn() -> bool + Send + 'static,
) -> anyhow::Result<std::thread::JoinHandle<()>> {
    const READ_CHUNK_LEN: usize = 256 * 1024;
    const RECV_COMPACT_WATERMARK: usize = 256 * 1024;
    const FILE_WRITER_CAPACITY: usize = 1024 * 1024;

    std::thread::Builder::new()
        .name("xiaomi-data-socket".into())
        .spawn(move || {
            use std::io::{BufWriter, Read, Write};
            tracing::info!(data_port, "Waiting for phone ExpressDataSocket TCP connection...");
            if tcp_listener.set_nonblocking(true).is_err() {
                return;
            }
            let deadline = std::time::Instant::now() + BUSINESS_PACKET_TIMEOUT;
            let (mut stream, peer_addr) = loop {
                if admission.closed() || !alive() || !context.is_inbound_enabled() || std::time::Instant::now() >= deadline {
                    return;
                }
                match tcp_listener.accept() {
                    Ok(pair) => break pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
                    Err(e) => {
                        tracing::warn!(data_port, "ExpressDataSocket accept error: {e}");
                        return;
                    }
                }
            };
            // 对端可先建立 TCP，但必须等控制端确认当前流并发出 RCV_BEGIN。
            while !admission.accepted() {
                if admission.closed() || !alive() || !context.is_inbound_enabled() || std::time::Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if stream.set_nonblocking(false).is_err()
                || stream.set_read_timeout(Some(Duration::from_millis(250))).is_err()
            {
                return;
            }
            let _ = stream.set_nodelay(true);
            let sock_ref = socket2::SockRef::from(&stream);
            let _ = sock_ref.set_recv_buffer_size(EXPRESS_TCP_SOCKET_BUFFER_SIZE);
            tracing::info!(data_port, %peer_addr, "Phone ExpressDataSocket TCP connected!");

            let cipher = new_channel_cipher(&transport_key);
            let mut extracted_file: Option<BufWriter<std::fs::File>> = None;
            let mut total_bytes = 0usize;
            let mut extracted_bytes = 0usize;
            let mut last_report_at = std::time::Instant::now();
            let mut recv_buf = Vec::with_capacity(READ_CHUNK_LEN * 2);
            let mut read_offset = 0usize;
            let mut buf = vec![0u8; READ_CHUNK_LEN];

            let flush_and_close = |writer_slot: &mut Option<BufWriter<std::fs::File>>| {
                if let Some(mut writer) = writer_slot.take() {
                    let _ = writer.flush();
                }
            };

            loop {
                if !admission.accepted() || !alive() || !context.is_inbound_enabled() {
                    flush_and_close(&mut extracted_file);
                    let _ = std::fs::remove_file(&temp_file_path);
                    break;
                }
                let cancelled = shared_meta
                    .lock()
                    .map(|guard| {
                        context.is_cancelled(&guard.0)
                    })
                    .unwrap_or(false);
                if cancelled {
                    tracing::info!(
                        %peer_addr,
                        extracted_bytes,
                        "MiShare inbound transfer cancelled by user; closing ExpressDataSocket"
                    );
                    flush_and_close(&mut extracted_file);
                    let _ = std::fs::remove_file(&temp_file_path);
                    break;
                }
                match stream.read(&mut buf) {
                    Ok(0) => {
                        flush_and_close(&mut extracted_file);
                        tracing::info!(
                            %peer_addr,
                            total_bytes,
                            extracted_bytes,
                            "Phone ExpressDataSocket TCP connection closed! File transfer completed!"
                        );
                        if extracted_bytes > 0 {
                            eof_reached.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        break;
                    }
                    Ok(n) => {
                        total_bytes += n;
                        recv_buf.extend_from_slice(&buf[..n]);
                        tracing::trace!(%peer_addr, bytes = n, total_bytes, "ExpressDataSocket read TCP bytes");

                        while recv_buf.len().saturating_sub(read_offset) >= 10 {
                            let hdr = &recv_buf[read_offset..read_offset + 10];
                            let pl_sz = u32::from_be_bytes(hdr[6..10].try_into().unwrap()) as usize;
                            if pl_sz == 0 || pl_sz > 20 * 1024 * 1024 {
                                admission.close();
                                flush_and_close(&mut extracted_file);
                                let _ = std::fs::remove_file(&temp_file_path);
                                return;
                            }
                            let total_packet_sz = 10 + pl_sz;
                            if recv_buf.len().saturating_sub(read_offset) < total_packet_sz {
                                break;
                            }
                            let encrypted_payload =
                                &mut recv_buf[read_offset + 10..read_offset + total_packet_sz];
                            match decrypt_express_data_payload_in_place(&cipher, encrypted_payload) {
                                Ok(decrypted) => {
                                    if !admission.accepted() || !alive() || !context.is_inbound_enabled() {
                                        flush_and_close(&mut extracted_file);
                                        let _ = std::fs::remove_file(&temp_file_path);
                                        return;
                                    }
                                    tracing::trace!(%peer_addr, decrypted_len = decrypted.len(), "Decrypted ExpressData payload frame");
                                    if let Some(pos) = decrypted
                                        .windows(4)
                                        .rposition(|w| w == &[0x01, 0x01, 0xff, 0xff])
                                    {
                                        let chunk = &decrypted[..pos];
                                        if !chunk.is_empty() {
                                            eof_reached.store(false, std::sync::atomic::Ordering::SeqCst);
                                            if extracted_file.is_none() {
                                                extracted_file = std::fs::OpenOptions::new()
                                                    .create(true)
                                                    .write(true)
                                                    .truncate(true)
                                                    .open(&temp_file_path)
                                                    .ok()
                                                    .map(|f| BufWriter::with_capacity(FILE_WRITER_CAPACITY, f));
                                            }
                                            if let Some(ef) = &mut extracted_file {
                                                let _ = ef.write_all(chunk);
                                            }
                                            extracted_bytes += chunk.len();
                                            received_bytes.store(
                                                extracted_bytes,
                                                std::sync::atomic::Ordering::SeqCst,
                                            );
                                            if last_report_at.elapsed() >= Duration::from_millis(50) {
                                                last_report_at = std::time::Instant::now();
                                                if let Ok(guard) = shared_meta.lock() {
                                                    let (tid, fname, tot) = &*guard;
                                                    context.report_progress(
                                                        tid,
                                                        fname,
                                                        extracted_bytes as i64,
                                                        (*tot).max(extracted_bytes) as i64,
                                                        false,
                                                    );
                                                }
                                            }
                                            tracing::trace!(%peer_addr, chunk_len = chunk.len(), extracted_bytes, "Wrote ExpressData streamlet chunk");
                                        } else {
                                            flush_and_close(&mut extracted_file);
                                            if let Ok(guard) = shared_meta.lock() {
                                                let (tid, fname, tot) = &*guard;
                                                context.report_progress(
                                                    tid,
                                                    fname,
                                                    extracted_bytes as i64,
                                                    (*tot).max(extracted_bytes) as i64,
                                                    false,
                                                );
                                            }
                                            let stream_id = stream_id_store
                                                .load(std::sync::atomic::Ordering::SeqCst);
                                            tracing::info!(
                                                %peer_addr,
                                                stream_id,
                                                extracted_bytes,
                                                "Received EOF streamlet! Flushed part file and marking EOF flag..."
                                            );
                                            eof_reached.store(true, std::sync::atomic::Ordering::SeqCst);
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(%peer_addr, pl_sz, "Failed to decrypt ExpressData payload: {e}");
                                }
                            }
                            read_offset += total_packet_sz;
                        }

                        if read_offset == recv_buf.len() {
                            recv_buf.clear();
                            read_offset = 0;
                        } else if read_offset >= RECV_COMPACT_WATERMARK {
                            let remaining = recv_buf.len() - read_offset;
                            recv_buf.copy_within(read_offset.., 0);
                            recv_buf.truncate(remaining);
                            read_offset = 0;
                        }
                    }
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                    Err(e) => {
                        flush_and_close(&mut extracted_file);
                        tracing::warn!(%peer_addr, total_bytes, "Phone ExpressDataSocket read error: {e}");
                        if extracted_bytes > 0 {
                            eof_reached.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        break;
                    }
                }
            }
        })
        .context("spawn ExpressDataSocket accept thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_express_data_before_confirmation_never_reaches_disk() {
        use std::io::Write;
        use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicI32, AtomicUsize}};
        let root = std::env::temp_dir().join(format!("express-admission-fixture-{}", uuid::Uuid::new_v4()));
        let engine = Arc::new(FileTransferEngine::new(&root, &root));
        let part = root.join("fixture.part");
        let gate = Arc::new(super::super::receive_gate::ExpressReceiveGate::default());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let key = [0x42u8; 32];
        let worker = spawn_express_data_socket_receiver(
            engine, listener, addr.port(), key, part.clone(),
            Arc::new(Mutex::new(("fixture".into(), "fixture.bin".into(), 13))),
            Arc::new(AtomicI32::new(1)), Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)), gate.clone(), || true,
        ).unwrap();
        let cipher = new_channel_cipher(&key);
        let nonce = [0x17u8; 12];
        let mut ciphertext = b"fixture-bytes\x01\x01\xff\xff\x00\x00\x00\x04test".to_vec();
        let tag = cipher.encrypt_inout_detached(
            &Nonce::try_from(&nonce[..]).unwrap(),
            &[], ciphertext.as_mut_slice().into(),
        ).unwrap();
        let mut frame = vec![0u8; 10];
        let len = nonce.len() + tag.len() + ciphertext.len();
        frame[6..10].copy_from_slice(&(len as u32).to_be_bytes());
        frame.extend_from_slice(&nonce);
        frame.extend_from_slice(tag.as_slice());
        frame.extend_from_slice(&ciphertext);
        let mut socket = std::net::TcpStream::connect(addr).unwrap();
        socket.write_all(&frame).unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        gate.close();
        worker.join().unwrap();
        assert!(!part.exists());
        assert!(!gate.accept());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn express_data_in_place_decrypt_matches_reference_layout() {
        let key = [0x42u8; 32];
        let cipher = new_channel_cipher(&key);
        let nonce_bytes = [0x11u8; 12];
        let plaintext = b"express-streamlet-payload\x01\x01\xff\xff\x00\x00\x00\x04test";

        let mut ciphertext = plaintext.to_vec();
        let tag = cipher
            .encrypt_inout_detached(
                &Nonce::try_from(&nonce_bytes[..]).unwrap(),
                &[],
                ciphertext.as_mut_slice().into(),
            )
            .unwrap();

        let mut wire = Vec::with_capacity(12 + 16 + ciphertext.len());
        wire.extend_from_slice(&nonce_bytes);
        wire.extend_from_slice(tag.as_slice());
        wire.extend_from_slice(&ciphertext);

        let legacy = decrypt_express_data_payload(&key, &wire).unwrap();
        assert_eq!(legacy, plaintext);

        let mut in_place = wire.clone();
        let dec = decrypt_express_data_payload_in_place(&cipher, &mut in_place).unwrap();
        assert_eq!(dec, plaintext);

        let mut tampered = wire;
        tampered[28] ^= 0xff;
        assert!(decrypt_express_data_payload_in_place(&cipher, &mut tampered).is_err());
    }

    #[test]
    fn finalize_inbound_part_file_renames_in_place_without_leaving_part() {
        let test_dir = std::env::temp_dir().join(format!(
            "mishare_finalize_test_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&test_dir).unwrap();
        let part_path = test_dir.join(".mishare_inbound_test.part");
        let payload = vec![0xab; 128 * 1024];
        std::fs::write(&part_path, &payload).unwrap();

        let (final_path, sz) =
            finalize_inbound_part_file_into_dir(&part_path, &test_dir, "demo_video.mp4").unwrap();
        assert_eq!(sz, payload.len() as i64);
        assert!(!part_path.exists());
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn bind_express_tcp_listener_accepts_loopback_connection() {
        use std::io::{Read, Write};

        let listener = bind_express_tcp_listener().unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port > 0);

        let client_handle = std::thread::spawn(move || {
            let mut client =
                std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
            client.write_all(b"express-ping").unwrap();
        });

        let (mut accepted, _) = listener.accept().unwrap();
        let mut buf = [0u8; 12];
        accepted.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"express-ping");
        client_handle.join().unwrap();
    }
}
