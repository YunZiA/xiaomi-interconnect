//! DistributedFileServer 的专用元数据与历史流结束规则。通用 KCP、加密分片和代次准入由 SDK 处理。

use super::{RemoteFileService, DISTRIBUTED_FILE_DATA_SERVICE_NAME};
use crate::continuity::channel_rpc::{
    is_kcp_timeout, parse_file_stream_data,
    unwrap_packet_bytes, wrap_file_stream_state, BUSINESS_PACKET_TIMEOUT,
    CHANNEL_FILE_DATA_CHUNK_LEN,
};
use interconnect_core::sdk::protocol::channel_rpc::decode_file_packet_fields;
use interconnect_core::sdk::{
    ChannelProfile, EncryptedChannelStream, MediumPolicy, ServiceRegistry, ServiceSpec,
    StreamChannelHandler, StreamContext, TrustPolicy,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const ACTIVE_CHANNEL_LIFETIME: Duration = Duration::from_secs(600);
// 远程文件索引业务在内存中解析数据库和 JSON，未知长度流也必须有界。
const MAX_INDEX_STREAM_BYTES: usize = 512 * 1024 * 1024;

pub(crate) struct ReceivedDistributedFileMetadata {
    pub(crate) packet_id: u32,
    pub(crate) content_len: Option<usize>,
    pub(crate) content_type: String,
    pub(crate) file_name: String,
    pub(crate) tag: String,
}

pub(crate) fn parse_distributed_file_packet_metadata(
    bytes: &[u8],
) -> anyhow::Result<ReceivedDistributedFileMetadata> {
    let fields = decode_file_packet_fields(bytes, 1024)?;
    let raw_content_len = fields.raw_content_len;
    let content_len = if raw_content_len == u64::MAX || raw_content_len == 0 {
        None
    } else {
        usize::try_from(raw_content_len).ok()
    };
    // 保留远程索引的历史兼容规则：非法 UTF-8 文本按缺失字段解释。
    let content_type = String::from_utf8(fields.content_type.to_vec()).unwrap_or_default();
    let file_name = String::from_utf8(fields.file_name.to_vec()).unwrap_or_default();
    let tag = String::from_utf8(fields.tag.to_vec()).unwrap_or_default();
    Ok(ReceivedDistributedFileMetadata {
        packet_id: fields.packet_id,
        content_len,
        content_type,
        file_name,
        tag,
    })
}

fn receive_distributed_file_stream(
    stream: &mut EncryptedChannelStream<'_>,
    packet_id: u32,
    expected_len: Option<usize>,
) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        expected_len.is_none_or(|len| len <= MAX_INDEX_STREAM_BYTES),
        "DistributedFileServer 文件流超过索引缓存上限"
    );
    let mut result = Vec::with_capacity(expected_len.unwrap_or(64 * 1024).min(64 * 1024 * 1024));
    let mut empty_blocks = 0_u8;
    let mut saw_partial_block = false;
    let terminal = wrap_file_stream_state(packet_id, 3, 0xffff);
    loop {
        anyhow::ensure!(stream.is_open(), "远程文件流已撤销");
        let timeout = if !result.is_empty() && saw_partial_block {
            Duration::from_millis(800)
        } else if !result.is_empty() {
            Duration::from_millis(3000)
        } else {
            BUSINESS_PACKET_TIMEOUT
        };
        let frame = match stream.receive_packet(timeout) {
            Ok(frame) => frame,
            Err(error)
                if is_kcp_timeout(&error)
                    && !result.is_empty()
                    && (saw_partial_block
                        || expected_len.is_some_and(|expected| result.len() >= expected)) =>
            {
                // 旧 fromFileStream 会在短尾块后静默结束；只允许等待超时触发该兼容规则。
                stream.send_packet(&terminal)?;
                return Ok(result);
            }
            Err(error) => return Err(error),
        };
        if frame == terminal {
            stream.send_packet(&terminal)?;
            return Ok(result);
        }
        let block = match parse_file_stream_data(&frame) {
            Ok(block) => block,
            Err(error) => {
                // 历史 fromFileStream 的 EOF 包允许 0xffff_ffff 长度哨兵，旧客户端按短尾帧兼容。
                if !result.is_empty() && frame.len() <= 100 {
                    stream.send_packet(&terminal)?;
                    return Ok(result);
                }
                return Err(error);
            }
        };
        anyhow::ensure!(
            block.packet_id == packet_id,
            "DistributedFileServer 流标识不匹配"
        );
        if block.data.is_empty() {
            if !result.is_empty() || expected_len == Some(0) {
                stream.send_packet(&terminal)?;
                return Ok(result);
            }
            empty_blocks = empty_blocks.saturating_add(1);
            anyhow::ensure!(empty_blocks <= 4, "DistributedFileServer 空前导块过多");
            continue;
        }
        anyhow::ensure!(
            block.offset == result.len(),
            "DistributedFileServer 流偏移不连续"
        );
        anyhow::ensure!(
            block.data.len() <= MAX_INDEX_STREAM_BYTES.saturating_sub(result.len()),
            "DistributedFileServer 文件流超过索引缓存上限"
        );
        if block.data.len() < CHANNEL_FILE_DATA_CHUNK_LEN {
            saw_partial_block = true;
        }
        result.extend_from_slice(block.data);
        if expected_len.is_some_and(|expected| result.len() >= expected) {
            match stream.receive_packet(Duration::from_millis(250)) {
                Ok(next_frame) if next_frame.len() <= 100 => {
                    stream.send_packet(&terminal)?;
                }
                Ok(_) => {}
                Err(error) if is_kcp_timeout(&error) => {}
                Err(error) => return Err(error),
            }
            return Ok(result);
        }
    }
}

struct DataHandler(Arc<RemoteFileService>);

struct ReadyGuard<'a> {
    service: &'a RemoteFileService,
    peer: String,
    ready_at: Instant,
}

impl Drop for ReadyGuard<'_> {
    fn drop(&mut self) {
        self.service
            .clear_data_channel_ready(&self.peer, self.ready_at);
    }
}

impl StreamChannelHandler for DataHandler {
    fn on_stream(
        &self,
        ctx: StreamContext,
        mut stream: EncryptedChannelStream<'_>,
    ) -> anyhow::Result<()> {
        let peer = ctx.peer.short_id.to_string();
        anyhow::ensure!(stream.is_open(), "远程文件数据通道已关闭");
        let _ready = ReadyGuard {
            service: self.0.as_ref(),
            ready_at: self.0.mark_data_channel_ready(&peer),
            peer: peer.clone(),
        };
        let start = Instant::now();
        while stream.is_open() && start.elapsed() < ACTIVE_CHANNEL_LIFETIME {
            let packet =
                match stream.receive_packet_with_negotiated_fallback(Duration::from_millis(200)) {
                    Ok(packet) => packet,
                    Err(error) if is_kcp_timeout(&error) => continue,
                    Err(error) => return Err(error),
                };
            if let Ok(meta) = parse_distributed_file_packet_metadata(&packet) {
                // 数据分块仍只使用主 transportKey，与历史数据面的协商密钥约束一致。
                stream.send_packet(&wrap_file_stream_state(meta.packet_id, 2, 0xffff))?;
                match receive_distributed_file_stream(&mut stream, meta.packet_id, meta.content_len)
                {
                    Ok(bytes) => {
                        anyhow::ensure!(stream.is_open(), "远程文件数据通道已撤销");
                        let tag = if meta.tag.is_empty() {
                            &meta.content_type
                        } else {
                            &meta.tag
                        };
                        self.0.handle_data_channel_packet(&peer, tag, &bytes);
                    }
                    Err(error) => {
                        tracing::warn!(%peer, packet_id = meta.packet_id, %error, "远程文件流接收失败");
                        if !stream.is_open() {
                            return Err(error);
                        }
                    }
                }
            } else {
                anyhow::ensure!(stream.is_open(), "远程文件数据通道已撤销");
                self.0.handle_data_channel_packet(
                    &peer,
                    "",
                    unwrap_packet_bytes(&packet).unwrap_or(&packet),
                );
            }
        }
        Ok(())
    }
}

pub(crate) fn register(
    registry: &ServiceRegistry,
    service: Arc<RemoteFileService>,
) -> anyhow::Result<()> {
    registry.register_stream(
        ServiceSpec {
            canonical_name: DISTRIBUTED_FILE_DATA_SERVICE_NAME.into(),
            aliases: vec!["DistributedFileServer".into()],
            capability_mask: 0,
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::WlanOnly,
                idle_timeout: ACTIVE_CHANNEL_LIFETIME,
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(DataHandler(service)),
    )?;
    registry.set_wlan_profile(DISTRIBUTED_FILE_DATA_SERVICE_NAME, super::channel_adapter::wlan_profile())
}
