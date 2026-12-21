//! Privacy-safe structural inspector for a captured Xiaomi logical protocol frame.
//!
//! The tool prints only protobuf field numbers, wire types, lengths, protocol
//! discriminators, and small integer status values. It never prints payload
//! bytes, identifiers, certificates, keys, addresses, names, or clipboard data.

use anyhow::{bail, Context};
use clipboard_sync_native::continuity::{
    auth::key_agree::HandshakeFrame,
    wire::{
        logical_channel::decode_protocol_logical_frame,
        netbus_frame::{
            decode_miconnect_frame, decode_sync_info_embedded_frame, logi_conn_inner_frame,
            phys_conn_frame, LogiConnInnerFrame, LogiConnInnerType, LogiConnRequestFrame,
            PhysConnFrameType, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        trans_packet::decode_trans_packet,
    },
};
use prost::Message;
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let path = std::env::var_os("XIAOMI_CAPTURE_FILE")
        .map(PathBuf::from)
        .context("XIAOMI_CAPTURE_FILE is not set")?;
    let bytes = std::fs::read(path).context("read Xiaomi capture")?;
    let packet = decode_trans_packet(&bytes).context("decode Xiaomi TransPack")?;
    println!(
        "传输类型：{}；消息总长度：{}。",
        packet.data_type,
        bytes.len()
    );
    if packet.data_type == TRANS_DATA_TYPE_PHYSICAL_PROTOCOL {
        let outer =
            decode_miconnect_frame(packet.payload).context("decode Xiaomi physical wrapper")?;
        let physical = outer
            .frame_v0
            .and_then(|v0| v0.phys_conn_frame)
            .context("Xiaomi physical wrapper omitted physical frame")?;
        let frame_type = PhysConnFrameType::try_from(physical.frame_type)
            .context("decode Xiaomi physical frame type")?;
        println!(
            "物理帧类型：{frame_type:?}；连接 ID 非零={}。",
            physical.phys_conn_id != 0
        );
        match physical.frame {
            Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(request)) => {
                println!(
                    "物理请求：设备信息={}，介质={}，私有数据={} 字节，网络项={}，扩展选项={}。",
                    request.device_info.is_some(),
                    request.local_medium_type,
                    request.conn_private_data.len(),
                    request.network_infos.len(),
                    request.ext_options.is_some(),
                );
                inspect_nested_logical(&request.conn_private_data)?;
            }
            Some(phys_conn_frame::Frame::SyncDeviceInfoResponse(response)) => {
                println!(
                    "物理响应：结果={}，设备信息={}，介质={}，私有数据={} 字节，网络项={}。",
                    response.result_code,
                    response.device_info.is_some(),
                    response.local_medium_type,
                    response.conn_private_data.len(),
                    response.network_infos.len(),
                );
                inspect_nested_logical(&response.conn_private_data)?;
            }
            _ => println!("物理帧不含设备信息同步内容。"),
        }
        return Ok(());
    }
    if packet.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
        bail!("capture is neither a Xiaomi physical nor logical-protocol message");
    }

    inspect_logical_outer(packet.payload)
}

fn inspect_nested_logical(bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    println!("嵌套逻辑协商：");
    inspect_logical_outer(bytes)
}

fn inspect_logical_outer(bytes: &[u8]) -> anyhow::Result<()> {
    let outer = decode_miconnect_frame(bytes).context("decode Xiaomi logical wrapper")?;
    let frames = outer
        .frame_v0
        .context("Xiaomi logical wrapper is missing V0")?
        .logi_conn_frames;
    println!("逻辑外层帧数：{}。", frames.len());
    for (index, frame) in frames.iter().enumerate() {
        println!(
            "帧 {}：加密={}，逻辑数据长度={}。",
            index + 1,
            frame.encrypt,
            frame.data.len()
        );
        if frame.encrypt {
            println!("  未安装会话密钥，跳过加密帧内容。");
            continue;
        }
        let (inner, strict) = match decode_protocol_logical_frame(frame, None) {
            Ok(inner) => (inner, true),
            Err(_) => (
                LogiConnInnerFrame::decode(frame.data.as_slice())
                    .context("decode Xiaomi plaintext logical frame in structural mode")?,
                false,
            ),
        };
        if !strict {
            println!("  严格校验未通过；以下仅为脱敏结构解析。");
        }
        let inner_type = LogiConnInnerType::try_from(inner.frame_type).ok();
        println!(
            "  内层类型：{}。",
            inner_type
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| format!("unknown({})", inner.frame_type))
        );
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) => {
                println!(
                    "  SyncInfo：超时={}，信任级别={}，服务名长度={}，UID 特征={}，旧凭据={} 字节，嵌入帧={} 字节。",
                    sync.timeout,
                    sync.trust_level,
                    sync.service_name.len(),
                    sync.uid_feature.is_some(),
                    sync.encrypted_cred.len(),
                    sync.field8_unknown.len(),
                );
                if let Some(feature) = sync.uid_feature.as_ref() {
                    println!(
                        "  UID 特征结构：挑战={} 字节，摘要={} 字节。",
                        feature.field1_unknown.len(),
                        feature.uid_hash.len(),
                    );
                }
                if sync.device_key == 0 && sync.encrypted_cred.is_empty() {
                    if let Some(embedded) = decode_sync_info_embedded_frame(&sync)? {
                        println!(
                            "  嵌入内层类型：{}。",
                            LogiConnInnerType::try_from(embedded.frame_type)
                                .map(|value| format!("{value:?}"))
                                .unwrap_or_else(|_| format!("unknown({})", embedded.frame_type)),
                        );
                    }
                } else if !sync.field8_unknown.is_empty() {
                    match LogiConnInnerFrame::decode(sync.field8_unknown.as_slice()) {
                        Ok(embedded) => {
                            let embedded_type = LogiConnInnerType::try_from(embedded.frame_type)
                                .map(|value| format!("{value:?}"))
                                .unwrap_or_else(|_| format!("unknown({})", embedded.frame_type));
                            println!("  快速连接扩展：明文内嵌类型={embedded_type}。");
                            if let Some(logi_conn_inner_frame::Frame::Request(request)) =
                                embedded.frame
                            {
                                println!(
                                    "  快速 Request：服务匹配={}，服务名长度={}，私有数据={} 字节，信任级别={}，超时={}，连接类型={}，确认={}，固定标志={}。",
                                    request.service_name == "00150323",
                                    request.service_name.len(),
                                    request.private_data.len(),
                                    request.trust_level,
                                    request.timeout,
                                    request.request_conn_type,
                                    request.further_confirm,
                                    request.field7_enabled,
                                );
                            }
                        }
                        Err(_) => match LogiConnRequestFrame::decode(sync.field8_unknown.as_slice()) {
                            Ok(request) => println!(
                                "  快速连接扩展：裸 Request；服务匹配={}，服务名长度={}，私有数据={} 字节，信任级别={}，超时={}，连接类型={}，确认={}，固定标志={}。",
                                request.service_name == "00150323",
                                request.service_name.len(),
                                request.private_data.len(),
                                request.trust_level,
                                request.timeout,
                                request.request_conn_type,
                                request.further_confirm,
                                request.field7_enabled,
                            ),
                            Err(_) => println!(
                                "  快速连接扩展：{} 字节，既不是逻辑内层帧也不是裸 Request。",
                                sync.field8_unknown.len()
                            ),
                        },
                    }
                }
            }
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                println!(
                    "  DeviceAuth：密钥槽={}，数据长度={}。",
                    auth.key_index,
                    auth.data.len()
                );
                match HandshakeFrame::parse(&auth.data) {
                    Ok(handshake) => {
                        println!(
                            "  握手外层：实现类型={}，消息类型={:?}，载荷字段={}，载荷长度={}。",
                            handshake.handshake_type,
                            handshake.msg_type,
                            handshake.payload_field,
                            handshake.payload.len()
                        );
                        print_proto_shape(&handshake.payload, 2, 0)?;
                    }
                    Err(_) => println!("  DeviceAuth 数据不是当前 HandshakeFrame 格式。"),
                }
            }
            Some(logi_conn_inner_frame::Frame::Disconnect(disconnect)) => {
                println!("  Disconnect 状态：{}。", disconnect.status);
            }
            Some(logi_conn_inner_frame::Frame::Request(request)) => {
                println!(
                    "  Request：服务名长度={}，私有数据={} 字节，信任级别={}，超时={}，连接类型={}，确认={}。",
                    request.service_name.len(),
                    request.private_data.len(),
                    request.trust_level,
                    request.timeout,
                    request.request_conn_type,
                    request.further_confirm,
                );
            }
            Some(logi_conn_inner_frame::Frame::Response(response)) => {
                println!(
                    "  Response：状态={}，私有数据={} 字节，启用={}，隧道能力={}。",
                    response.status,
                    response.private_data.len(),
                    response.field3_enabled,
                    response.tunnel_capacity.is_some(),
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn print_proto_shape(data: &[u8], max_depth: usize, depth: usize) -> anyhow::Result<()> {
    if data.is_empty() {
        println!("{}载荷为空。", "  ".repeat(depth + 1));
        return Ok(());
    }
    let mut offset = 0usize;
    let mut fields = 0usize;
    while offset < data.len() && fields < 32 {
        let key = read_varint(data, &mut offset).context("read protobuf field key")?;
        let field = key >> 3;
        let wire = key & 7;
        if field == 0 {
            bail!("protobuf field number is zero");
        }
        fields += 1;
        let prefix = "  ".repeat(depth + 1);
        match wire {
            0 => {
                let value = read_varint(data, &mut offset).context("read protobuf varint")?;
                if value <= 10_000 {
                    println!("{prefix}字段 {field}：varint={value}。");
                } else {
                    println!("{prefix}字段 {field}：varint（大值）。");
                }
            }
            1 => {
                take(data, &mut offset, 8)?;
                println!("{prefix}字段 {field}：fixed64。");
            }
            2 => {
                let len = usize::try_from(read_varint(data, &mut offset)?)
                    .context("protobuf length does not fit usize")?;
                let value = take(data, &mut offset, len)?;
                println!("{prefix}字段 {field}：bytes({len})。");
                if depth < max_depth && len <= 4096 && looks_like_protobuf(value) {
                    print_proto_shape(value, max_depth, depth + 1)?;
                }
            }
            5 => {
                take(data, &mut offset, 4)?;
                println!("{prefix}字段 {field}：fixed32。");
            }
            _ => bail!("unsupported protobuf wire type {wire}"),
        }
    }
    if offset != data.len() {
        println!(
            "{}剩余未解析字节：{}。",
            "  ".repeat(depth + 1),
            data.len() - offset
        );
    }
    Ok(())
}

fn looks_like_protobuf(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let mut offset = 0usize;
    let Ok(key) = read_varint(data, &mut offset) else {
        return false;
    };
    key >> 3 != 0 && matches!(key & 7, 0 | 1 | 2 | 5)
}

fn read_varint(data: &[u8], offset: &mut usize) -> anyhow::Result<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *data.get(*offset).context("truncated protobuf varint")?;
        *offset += 1;
        if shift == 63 && byte > 1 {
            bail!("protobuf varint overflow");
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    bail!("protobuf varint is too long")
}

fn take<'a>(data: &'a [u8], offset: &mut usize, len: usize) -> anyhow::Result<&'a [u8]> {
    let end = offset
        .checked_add(len)
        .context("protobuf length overflow")?;
    let value = data.get(*offset..end).context("truncated protobuf field")?;
    *offset = end;
    Ok(value)
}
