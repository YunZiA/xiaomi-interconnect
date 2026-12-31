//! 已认证 universalClipboard 数据 Socket。消息类型明确区分查询应答与文件流，
//! 同一逻辑服务仅注册一个 Stream Handler；文件/MIME/历史语义由剪贴板业务持有。

use super::history::OutboundClipboardHistory;
use crate::continuity::channel_rpc::{
    unwrap_packet_bytes, wrap_packet_bytes, wrap_packet_file_metadata, ChannelResponse,
    ClipboardSessionSink, ChannelRpcClient, ClipboardFetchTarget, ReceivedClipboardFile,
    BUSINESS_PACKET_TIMEOUT, CHANNEL_FILE_BLOCK_TIMEOUT,
};
use interconnect_core::sdk::{
    InlineBusinessHandler, InlineBusinessRegistry, InlineRouteContext, InlineTrustPolicy,
};
use interconnect_core::{
    driver_api::StopToken,
    sdk::{
        ChannelProfile, EncryptedChannelStream, MediumPolicy, ServiceRegistry, ServiceSpec,
        StreamChannelHandler, StreamContext, TrustPolicy, EngineRoutes, StreamOpenHandle,
        protocol::peer::{PeerIdentity, ShortDeviceId},
    },
};
use crate::host::lock_policy::{CriticalMutex, CriticalRwLock};
use std::{collections::HashMap, sync::Arc, time::{Duration, Instant}};

#[derive(Clone)]
struct GenerationHistory {
    history: Arc<dyn ClipboardSessionSink>,
    stop: StopToken,
}

/// Registry 注册一次；每个服务运行代次装配自己的历史。旧通道已撤销后不能访问新代次记录。
pub(crate) struct ClipboardChannelAdapter {
    generation: CriticalRwLock<Option<GenerationHistory>>,
    pending_fetches: CriticalMutex<HashMap<ShortDeviceId, PendingFetch>>,
}

impl Default for ClipboardChannelAdapter {
    fn default() -> Self {
        Self {
            generation: CriticalRwLock::new(None, "剪贴板通道运行代次"),
            pending_fetches: CriticalMutex::new(HashMap::new(), "剪贴板反向拉取队列"),
        }
    }
}

pub(crate) enum ClipboardFetchResult {
    Text(String),
    Files(Vec<ReceivedClipboardFile>),
}

type FetchCompletion = Box<dyn FnOnce(anyhow::Result<ClipboardFetchResult>) + Send>;

struct PendingFetch {
    cert_did: String,
    target: ClipboardFetchTarget,
    lease: StreamOpenHandle,
    stop: StopToken,
    deadline: Instant,
    completion: FetchCompletion,
}

const CLIPBOARD_SERVICE_NAME: &str = "com.milink.service:universalClipboard";
const CLIPBOARD_ALIASES: &[&str] = &["universalClipboard", "UniversalClipboard"];

/// 旧逻辑代理仅返回已认证的字节应答，独立文件流不会进入此兼容端口。
struct ClipboardInlineHandler {
    history: Arc<OutboundClipboardHistory>,
    stop: StopToken,
}

impl InlineBusinessHandler for ClipboardInlineHandler {
    fn on_payload(
        &self,
        _ctx: &InlineRouteContext<'_>,
        payload: &[u8],
        alive: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<u8>> {
        if self.stop.is_stopped() || !alive() {
            return None;
        }
        let response = match self.history.handle_request(payload) {
            Ok(response) => response,
            Err(error) => {
                tracing::debug!(%error, "剪贴板逻辑代理忽略无效业务请求");
                None
            }
        };
        if self.stop.is_stopped() || !alive() {
            None
        } else {
            response
        }
    }
}

pub(crate) fn register_inline(
    registry: &mut InlineBusinessRegistry,
    history: Arc<OutboundClipboardHistory>,
    stop: StopToken,
) -> anyhow::Result<()> {
    registry.register(
        CLIPBOARD_SERVICE_NAME,
        CLIPBOARD_ALIASES,
        &[],
        InlineTrustPolicy::Authenticated,
        // 现有内联代理仅在 WLAN 被业务使用；P2P 剪贴板仍通过独立 Stream。
        MediumPolicy::WlanOnly,
        Arc::new(ClipboardInlineHandler { history, stop }),
    )
}

impl ClipboardChannelAdapter {
    pub(crate) fn register(registry: &ServiceRegistry) -> anyhow::Result<Arc<Self>> {
        let adapter = Arc::new(Self::default());
        registry.register_stream(
            ServiceSpec {
                canonical_name: CLIPBOARD_SERVICE_NAME.into(),
                aliases: CLIPBOARD_ALIASES
                    .iter()
                    .map(|alias| (*alias).to_owned())
                    .collect(),
                // 剪贴板原有能力位和广告由宿主继续生成，不在此重复声明。
                capability_mask: 0,
                profile: ChannelProfile {
                    trust_policy: TrustPolicy::Authenticated,
                    medium_policy: MediumPolicy::Any,
                    idle_timeout: BUSINESS_PACKET_TIMEOUT,
                },
                mdns_extensions: Vec::new(),
            },
            adapter.clone(),
        )?;
        registry.set_wlan_profile(
            CLIPBOARD_SERVICE_NAME,
            crate::services::auxiliary_wlan_profile(0x10, false),
        )?;
        Ok(adapter)
    }

    pub(crate) fn install_generation(
        &self,
        history: Arc<dyn ClipboardSessionSink>,
        stop: StopToken,
    ) {
        self.replace_generation(Some(GenerationHistory { history, stop }));
    }

    pub(crate) fn clear_generation(&self) {
        self.replace_generation(None);
    }

    fn replace_generation(&self, next: Option<GenerationHistory>) {
        let mut pending = HashMap::new();
        self.generation.teardown(|generation| {
            self.pending_fetches.teardown(|fetches| {
                *generation = next;
                pending = std::mem::take(fetches);
            });
        });
        for fetch in pending.into_values() { fetch.lease.close(); }
    }

    pub(crate) fn has_pending_fetches(&self) -> bool {
        self.pending_fetches
            .lock()
            .is_ok_and(|pending| !pending.is_empty())
    }

    pub(crate) fn next_fetch_deadline(&self) -> Option<Instant> {
        let Ok(pending) = self.pending_fetches.lock() else {
            return None;
        };
        pending.values().map(|fetch| fetch.deadline).min()
    }

    pub(crate) fn expire_fetches(&self) {
        let expired = {
            let Ok(mut pending) = self.pending_fetches.lock() else {
                return;
            };
            let now = Instant::now();
            let keys: Vec<_> = pending.iter().filter_map(|(peer, fetch)| {
                (!fetch.lease.is_open() || fetch.stop.is_stopped() || fetch.deadline <= now).then_some(*peer)
            }).collect();
            keys.into_iter().filter_map(|peer| pending.remove(&peer)).collect::<Vec<_>>()
        };
        // 回调不在任务锁内执行；停止代次的任务只取消，不发布给下一代宿主。
        for fetch in expired {
            fetch.lease.close();
            if !fetch.stop.is_stopped() {
                (fetch.completion)(Err(anyhow::anyhow!("剪贴板数据通道关闭或协商超时")));
            }
        }
    }

    /// 同一已认证对端只允许一个正在建立的反向拉取。完成回调由流工作线程或超时回收器执行。
    pub(crate) fn request_fetch(
        &self,
        routes: &EngineRoutes,
        peer: &PeerIdentity,
        target: ClipboardFetchTarget,
        completion: FetchCompletion,
    ) -> anyhow::Result<StreamOpenHandle> {
        anyhow::ensure!(routes.resolve_peer(&peer.cert_did).as_ref().is_some_and(|verified| verified.short_id == peer.short_id && verified.cert_did == peer.cert_did), "剪贴板对端不属于当前认证会话");
        self.expire_fetches();
        let generation = self.generation.read()?;
        let stop = generation.as_ref().ok_or_else(|| anyhow::anyhow!("剪贴板历史代次未绑定"))?.stop.clone();
        stop.check()?;
        let mut pending = self.pending_fetches.lock()?;
        anyhow::ensure!(!pending.contains_key(&peer.short_id), "该对端已有剪贴板拉取请求");
        let lease = routes.open_stream_channel_with_trust(peer.short_id, CLIPBOARD_SERVICE_NAME, None)?;
        pending.insert(peer.short_id, PendingFetch {
            cert_did: peer.cert_did.clone(), target, lease: lease.clone(), stop,
            deadline: Instant::now() + Duration::from_secs(55), completion,
        });
        Ok(lease)
    }

    fn fetch_outbound(&self, ctx: StreamContext, mut stream: EncryptedChannelStream<'_>) -> anyhow::Result<()> {
        self.expire_fetches();
        let fetch = {
            let mut pending = self.pending_fetches.lock()?;
            anyhow::ensure!(pending.get(&ctx.peer.short_id).is_some_and(|fetch| fetch.cert_did == ctx.peer.cert_did && fetch.lease.matches_context(&ctx) && !fetch.stop.is_stopped() && fetch.deadline > Instant::now()), "剪贴板流无匹配的当前代次拉取请求");
            pending.remove(&ctx.peer.short_id).expect("已匹配拉取请求")
        };
        let liveness = stream.liveness();
        let active = || !fetch.stop.is_stopped() && fetch.lease.is_open() && liveness.is_open();
        let client = ChannelRpcClient::new();
        let result = match fetch.target {
            ClipboardFetchTarget::Text { sequence_id, item_id, mime_code } => {
                client.fetch_text_item_from_stream(&mut stream, sequence_id, item_id, mime_code, active).map(ClipboardFetchResult::Text)
            }
            ClipboardFetchTarget::File(file) => {
                let _heavy = crate::host::memory::begin_heavy_work("clipboard_inbound_file_stream");
                client.fetch_all_files_from_stream(&mut stream, file.sequence_id, &file.file_name, &file.mime_type, active).map(ClipboardFetchResult::Files)
            }
        };
        let result = result.and_then(|result| {
            anyhow::ensure!(active(), "剪贴板拉取代次已结束");
            Ok(result)
        });
        // 完成回调可能立即触发下一条拉取，须在通知前释放对端和服务独占的租约。
        fetch.lease.close();
        (fetch.completion)(result);
        Ok(())
    }
}

impl StreamChannelHandler for ClipboardChannelAdapter {
    fn on_stream(
        &self,
        ctx: StreamContext,
        mut stream: EncryptedChannelStream<'_>,
    ) -> anyhow::Result<()> {
        if ctx.direction == interconnect_core::sdk::ChannelDirection::Outbound {
            return self.fetch_outbound(ctx, stream);
        }
        anyhow::ensure!(stream.is_open(), "剪贴板通道已失效");
        let generation = self
            .generation
            .read()?
            .clone()
            .ok_or_else(|| anyhow::anyhow!("剪贴板历史代次未绑定"))?;
        generation.stop.check()?;
        loop {
            generation.stop.check()?;
            if !stream.is_open() {
                return Ok(());
            }
            let packet = stream.receive_packet(BUSINESS_PACKET_TIMEOUT)?;
            let request = match unwrap_packet_bytes(&packet) {
                Ok(request) => request,
                Err(error) => {
                    tracing::debug!(%error, "剪贴板数据通道忽略无效线路包");
                    continue;
                }
            };
            let response = match generation.history.handle_channel_request(request) {
                Ok(Some(response)) => response,
                Ok(None) => continue,
                Err(error) => {
                    tracing::debug!(%error, "剪贴板数据通道忽略无效业务请求");
                    continue;
                }
            };
            generation.stop.check()?;
            match response {
                ChannelResponse::Bytes(bytes) => stream.send_packet(&wrap_packet_bytes(&bytes)?)?,
                ChannelResponse::File(file) => {
                    let _heavy =
                        crate::host::memory::begin_heavy_work("clipboard_outbound_file_stream");
                    let byte_len = file.byte_len();
                    stream.send_packet(&wrap_packet_file_metadata(
                        byte_len,
                        &file.mime_type,
                        &file.file_name,
                    )?)?;
                    let control = stream.receive_packet(BUSINESS_PACKET_TIMEOUT)?;
                    let mut reader = file.open_reader()?;
                    stream.send_from_reader(
                        &mut reader,
                        byte_len,
                        &control,
                        CHANNEL_FILE_BLOCK_TIMEOUT,
                        |_, _| !generation.stop.is_stopped(),
                    )?;
                }
            }
        }
    }
}

#[cfg(test)]
mod inline_tests {
    use super::*;
    use crate::continuity::channel_rpc::*;
    use crate::continuity::netbus::peer::PeerIdentity;
    use crate::services::clipboard::topic_payload::MimeCode;
    use interconnect_core::sdk::MediumKind;
    use prost::Message;

    #[test]
    fn inline_clipboard_only_replies_with_authenticated_wlan_bytes_and_is_generation_scoped() {
        let services = Arc::new(ServiceRegistry::default());
        let _stream_adapter = ClipboardChannelAdapter::register(&services).unwrap();
        let history = Arc::new(OutboundClipboardHistory::new());
        let (file_sequence, _, _) = history
            .prepare_file_for_command(
                1,
                MimeCode::OctetStream,
                "application/octet-stream",
                "fixture.bin",
                vec![1, 2, 3],
                Vec::new(),
            )
            .unwrap();
        let text_sequence = (file_sequence + 1) % 127;
        history.record_text(text_sequence, "fixture clipboard");
        let stop = StopToken::default();
        let mut inline = InlineBusinessRegistry::new(services.clone());
        register_inline(&mut inline, history, stop.clone()).unwrap();
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-certificate", None)
            .unwrap();
        let ctx = |peer, medium| InlineRouteContext {
            service_name: "pcmanager:UniversalClipboard",
            peer,
            channel_id: 7,
            medium,
            authenticated_account: None,
        };
        let request = encode_request_text_content(i32::from(text_sequence), 0, TEXT_MIME_CODE);
        let response = inline
            .dispatch(ctx(Some(&peer), MediumKind::Wlan), &request, || true)
            .unwrap();
        assert_eq!(
            decode_clipboard_response_text(&response).unwrap(),
            Some("fixture clipboard".into())
        );
        assert!(inline
            .dispatch(ctx(None, MediumKind::Wlan), &request, || true)
            .is_none());
        assert!(inline
            .dispatch(ctx(Some(&peer), MediumKind::WifiP2p), &request, || true)
            .is_none());
        let file_request = ChannelMessage {
            message_type: MessageType::RequestFileContent as i32,
            body: Some(channel_message::Body::RequestFileContent(
                RequestFileContent {
                    sequence_id: i32::from(file_sequence),
                    item_id: 0,
                },
            )),
        }
        .encode_to_vec();
        assert!(inline
            .dispatch(ctx(Some(&peer), MediumKind::Wlan), &file_request, || true)
            .is_none());
        let second_history = Arc::new(OutboundClipboardHistory::new());
        second_history.record_text(text_sequence, "new fixture clipboard");
        let mut second = InlineBusinessRegistry::new(services.clone());
        register_inline(&mut second, second_history, Default::default()).unwrap();
        stop.request_stop();
        assert!(inline
            .dispatch(ctx(Some(&peer), MediumKind::Wlan), &request, || true)
            .is_none());
        let result = second
            .dispatch(ctx(Some(&peer), MediumKind::Wlan), &request, || true)
            .unwrap();
        assert_eq!(
            decode_clipboard_response_text(&result).unwrap(),
            Some("new fixture clipboard".into())
        );
        services.set_enabled("UniversalClipboard", false).unwrap();
        assert!(second.contains("pcmanager:UniversalClipboard"));
        assert!(second
            .dispatch(ctx(Some(&peer), MediumKind::Wlan), &request, || true)
            .is_none());
    }
}
