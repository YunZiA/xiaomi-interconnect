//! BLE 已认证 MessageCenter 的统一模块分发；不读取或持有任何物理 GATT 链路。

use crate::{
    delivery::ClaimedDelivery,
    message_center::{decode_compatible_topic_sync_records, decode_topic_records, TopicEnvelope, TopicRegistry, TopicRouteContext},
    wire::{logical_channel::{decode_typed_module_payload, PayloadModule},
        sync_frame::{build_adv_key_reply, build_device_info_reply, build_device_info_sync, parse_adv_key_exchange,
            parse_change_notify, parse_device_info_exchange, AdvKeyExchange, DeviceInfoExchange,
            ParsedChangeNotification, TrustedDeviceInfoFrame}},
};
use anyhow::{ensure, Context, Result};

pub(crate) enum BleModuleReply {
    Networking(Vec<u8>),
    Topic(ClaimedDelivery<TopicEnvelope>),
}

#[derive(Default)]
pub(crate) struct BleModuleOutcome {
    pub replies: Vec<BleModuleReply>,
    pub metadata: Option<TrustedDeviceInfoFrame>,
    pub adv_key: Option<[u8; 32]>,
}

/// 已认证的通道上下文必须由入站或出站 BLE 状态机提供。业务只处理解包后的主题正文。
/// 外设原有兼容路径在收到设备同步请求后附带本机主动同步；中心角色已主动公布，避免重复同步循环。
pub(crate) fn dispatch_ble_module(route: &TopicRouteContext, local_info: &TrustedDeviceInfoFrame, clear: &[u8],
    topics: &TopicRegistry, announce_after_request: bool, active: &dyn Fn() -> bool) -> Result<BleModuleOutcome> {
    ensure!(active(), "BLE 认证线路已失效");
    let (module, body) = decode_typed_module_payload(clear)?;
    let mut replies = Vec::new();
    let mut metadata = None;
    let mut adv_key = None;
    match module {
        PayloadModule::Networking => {
            match parse_device_info_exchange(body) {
                Ok(DeviceInfoExchange::Request { device }) => {
                    metadata = Some(device);
                    replies.push(BleModuleReply::Networking(build_device_info_reply(0, Some(local_info.clone()))?));
                    if announce_after_request {
                        replies.push(BleModuleReply::Networking(build_device_info_sync(local_info.clone())?));
                    }
                }
                Ok(DeviceInfoExchange::Reply { result: 0, device: Some(device) }) => metadata = Some(device),
                _ => match parse_adv_key_exchange(body) {
                    Ok(AdvKeyExchange::Request) => {
                        let key: [u8; 32] = local_info.adv_key.as_slice().try_into().context("本机 AdvKey 无效")?;
                        replies.push(BleModuleReply::Networking(build_adv_key_reply(0, Some(&key))?));
                    }
                    Ok(AdvKeyExchange::Reply { advertised_key }) => adv_key = Some(advertised_key),
                    _ => {
                        if let Ok(ParsedChangeNotification::DeviceInfo(device)) = parse_change_notify(body) {
                            metadata = Some(device);
                        }
                    }
                },
            }
            if let Some(device) = metadata.as_ref() {
                adv_key = device.adv_key.as_slice().try_into().ok();
            }
        }
        PayloadModule::MessageCenter => {
            // 旧 GATT 线路也可能直接携带 Topic 记录；这里只处理已由认证层放行的 D2D 正文。
            let records = decode_compatible_topic_sync_records(body).or_else(|_| decode_topic_records(body))?;
            let mut bytes = 0usize;
            for record in records {
                ensure!(active(), "BLE 认证线路已失效");
                for reply in topics.dispatch_authenticated_tracked(route, record.into(), active)? {
                    if !active() || !topics.is_enabled(&reply.payload().key) { continue; }
                    bytes = bytes.saturating_add(reply.payload().base_data.len()).saturating_add(reply.payload().extend_data.len());
                    ensure!(replies.len() < 32 && bytes <= 64 * 1024, "BLE 当前同步帧的主题应答队列已满");
                    replies.push(BleModuleReply::Topic(reply));
                }
            }
        }
    }
    if active() { Ok(BleModuleOutcome { replies, metadata, adv_key }) } else { Ok(BleModuleOutcome::default()) }
}
