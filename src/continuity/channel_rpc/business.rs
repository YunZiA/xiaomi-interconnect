//! Socket-Proxy 的业务注入契约：通道不拥有剪贴板历史或具体服务实现。

use super::ChannelResponse;
use crate::continuity::netbus::session_registry::PluginRouteGuard;
use interconnect_core::sdk::{TopicEnvelope, TopicRegistry, TopicRouteContext};

/// 过渡应用会话只保留业务解析后的拉取参数，不拥有 MIME 表或 Topic 载荷模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFileOffer {
    pub sequence_id: u8,
    pub mime_type: String,
    pub file_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardFetchTarget {
    File(ClipboardFileOffer),
    Text { sequence_id: u8, item_id: i32, mime_code: u8 },
}

impl ClipboardFetchTarget {
    pub fn sequence_id(&self) -> u8 {
        match self {
            Self::File(file) => file.sequence_id,
            Self::Text { sequence_id, .. } => *sequence_id,
        }
    }
}

pub(crate) enum ClipboardTopicAction {
    InlineText { sequence_id: u8, text: String },
    Fetch(ClipboardFetchTarget),
    Unsupported { diagnostic: &'static str },
}

/// 共享剪贴板发布状态与 RPC 响应能力。调用方按物理会话传入具体实现。
pub(crate) trait ClipboardSessionSink: Send + Sync {
    fn next_sequences(&self) -> (u8, u8);
    fn record_text(&self, sequence_id: u8, text: &str);
    /// 业务负责生成完整 MessageCenter 同步帧，协议会话只发送原始字节。
    fn prepare_text_for_command(&self, command_seq: u64, text: &str) -> anyhow::Result<Vec<u8>>;
    fn prepare_probe_text(&self, message_sequence: u8, topic_sequence: u8, text: &str) -> anyhow::Result<Vec<u8>>;
    fn prepare_file_for_command(
        &self,
        command_seq: u64,
        mime_type: &str,
        file_name: &str,
        data: Vec<u8>,
        thumbnail: Vec<u8>,
    ) -> anyhow::Result<Vec<u8>>;
    fn prepare_files_for_command(
        &self,
        command_seq: u64,
        files: Vec<(String, String, Vec<u8>, Vec<u8>)>,
    ) -> anyhow::Result<Vec<u8>>;
    /// 旧线路在已认证物理循环内消费业务 Handler 的分类结果，保留反向数据通道开通时机。
    fn dispatch_topic(&self, topics: &TopicRegistry, route: &TopicRouteContext,
        sync_frame: &[u8], active: &dyn Fn() -> bool) -> anyhow::Result<Option<ClipboardTopicAction>>;
    fn dispatch_topic_record(&self, topics: &TopicRegistry, route: &TopicRouteContext,
        record: TopicEnvelope, active: &dyn Fn() -> bool) -> anyhow::Result<Option<ClipboardTopicAction>>;
    fn handle_channel_request(&self, bytes: &[u8]) -> anyhow::Result<Option<ChannelResponse>>;
}

/// 已绑定宿主的业务服务路由能力。通用 Socket 工作线程只按服务名投递消息、维护邮箱。
pub(crate) trait SocketBusinessDispatch: Send + Sync {
    /// 已协商的 Stream 服务不得在注册失败时回退到旧的猜测式分发。
    fn serve_registered_stream(
        &self,
        _connection: super::ChannelSocketConnection,
        _stop: &interconnect_core::driver_api::StopToken,
    ) -> anyhow::Result<()> {
        anyhow::bail!("Stream 服务未绑定")
    }

    fn is_registered_stream(&self, _service: &str) -> bool {
        false
    }

    fn serve_registered_client_stream(
        &self,
        _channel: crate::continuity::session::client_handlers::ClientChannel<'_>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("客户端 Stream 服务未绑定")
    }

    /// 迁入 SDK Registry 的服务须通过已认证上下文打开，不允许回退到旧分发。
    fn open_registered_rpc(
        &self,
        _service: &str,
        _peer: &str,
        _authenticated_peer: Option<&crate::continuity::netbus::peer::PeerIdentity>,
        _channel_id: u32,
        _direction: interconnect_core::sdk::ChannelDirection,
        _sender: Option<interconnect_core::sdk::ChannelSender>,
    ) -> anyhow::Result<Option<interconnect_core::sdk::RpcChannel>> {
        Ok(None)
    }

    fn dispatch(&self, _service: &str, _peer: &str, _payload: &[u8]) -> Vec<Vec<u8>> {
        Vec::new()
    }
    fn register_route_sender(&self, _peer: &str, _service: &str) -> Option<PluginRouteGuard> {
        None
    }
    fn flush_route(&self, _peer: &str, _service: &str) {}
    fn observe_endpoint(&self, _peer: &str, _endpoint_ip: &str) {}
    fn service_enabled(&self, _service: &str) -> bool {
        true
    }
}

impl SocketBusinessDispatch for () {}

/// 未绑定剪贴板业务时不自行解释或生成业务发布。
impl ClipboardSessionSink for () {
    fn next_sequences(&self) -> (u8, u8) {
        (0, 0)
    }
    fn record_text(&self, _sequence_id: u8, _text: &str) {}
    fn prepare_text_for_command(&self, _command_seq: u64, _text: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("clipboard topic provider unavailable")
    }
    fn prepare_probe_text(&self, _message_sequence: u8, _topic_sequence: u8, _text: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("clipboard topic provider unavailable")
    }
    fn prepare_file_for_command(
        &self,
        _command_seq: u64,
        _mime_type: &str,
        _file_name: &str,
        _data: Vec<u8>,
        _thumbnail: Vec<u8>,
    ) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("clipboard history provider unavailable")
    }
    fn prepare_files_for_command(
        &self,
        _command_seq: u64,
        _files: Vec<(String, String, Vec<u8>, Vec<u8>)>,
    ) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("clipboard history provider unavailable")
    }
    fn handle_channel_request(&self, _bytes: &[u8]) -> anyhow::Result<Option<ChannelResponse>> {
        Ok(None)
    }
    fn dispatch_topic(&self, _topics: &TopicRegistry, _route: &TopicRouteContext,
        _sync_frame: &[u8], _active: &dyn Fn() -> bool) -> anyhow::Result<Option<ClipboardTopicAction>> {
        Ok(None)
    }
    fn dispatch_topic_record(&self, _topics: &TopicRegistry, _route: &TopicRouteContext,
        _record: TopicEnvelope, _active: &dyn Fn() -> bool) -> anyhow::Result<Option<ClipboardTopicAction>> {
        Ok(None)
    }
}
