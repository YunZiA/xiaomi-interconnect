//! Temporary diagnostic: decode a captured Xiaomi initial frame and print
//! structural fields only. Never prints credential bytes or content.

use clipboard_sync_native::continuity::wire::{
    netbus_frame::{
        decode_logi_conn_inner_frame, decode_miconnect_frame, decode_sync_info_embedded_frame,
        logi_conn_inner_frame, phys_conn_frame, LogiConnInnerFrame,
    },
    trans_packet::decode_trans_packet,
};
use std::fs;

fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: tmp_inspect_syncinfo <file>"))?;
    let bytes = fs::read(&path)?;
    println!("file len = {}", bytes.len());
    let decoded: Vec<u8> = match decode_trans_packet(&bytes) {
        Ok(packet) => {
            println!(
                "TransPack: data_type={} payload.len={}",
                packet.data_type,
                packet.payload.len()
            );
            packet.payload.to_vec()
        }
        Err(_) => bytes.clone(),
    };

    if let Ok(outer) = decode_miconnect_frame(&decoded) {
        if let Some(phys) = outer
            .frame_v0
            .as_ref()
            .and_then(|v0| v0.phys_conn_frame.as_ref())
        {
            if let Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(req)) = &phys.frame {
                if let Some(info) = &req.device_info {
                    println!(
                        "physical DeviceInfo: device_id={:?} device_type={} name_hex={:?}",
                        info.device_id,
                        info.device_type,
                        info.device_name
                            .as_bytes()
                            .iter()
                            .map(|b| format!("{b:02X}"))
                            .collect::<String>()
                    );
                }
            }
        }
    }
    if let Ok(outer) = decode_miconnect_frame(&decoded) {
        let v0 = outer
            .frame_v0
            .ok_or_else(|| anyhow::anyhow!("no v0 branch"))?;
        println!(
            "MiConnectFrame: phys={} logi={}",
            v0.phys_conn_frame.is_some(),
            v0.logi_conn_frames.len()
        );
        for (i, logical) in v0.logi_conn_frames.iter().enumerate() {
            println!(
                "  logi[{i}]: local_id={} remote_id={} conn_id={:08X} encrypt={}",
                logical.local_id, logical.remote_id, logical.logi_conn_id, logical.encrypt
            );
            match decode_logi_conn_inner_frame(&logical.data) {
                Ok(inner) => print_inner(inner),
                Err(e) => println!("    inner decode failed: {e}"),
            }
        }
        return Ok(());
    }

    if let Ok(inner) = decode_logi_conn_inner_frame(&decoded) {
        print_inner(inner);
        return Ok(());
    }

    println!("raw first bytes: {:02x?}", &bytes[..8.min(bytes.len())]);
    Ok(())
}

fn print_inner(inner: LogiConnInnerFrame) {
    println!("  inner frame_type = {}", inner.frame_type);
    match &inner.frame {
        Some(logi_conn_inner_frame::Frame::SyncInfo(info)) => {
            println!(
                "    SyncInfo: timeout={} trust_level={}",
                info.timeout, info.trust_level
            );
            println!(
                "    SyncInfo: device_key={} service_name={:?}",
                info.device_key, info.service_name
            );
            println!(
                "    SyncInfo: uid_feature={} encrypted_cred.len={}",
                info.uid_feature
                    .as_ref()
                    .map(|f| f.uid_hash.len())
                    .unwrap_or(0),
                info.encrypted_cred.len()
            );
            println!(
                "    SyncInfo: field7={} field8.len={}",
                info.field7_unknown,
                info.field8_unknown.len()
            );
            if let Some(embedded) =
                decode_sync_info_embedded_frame(info)
                .ok()
                .flatten()
            {
                match embedded.frame {
                    Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                        println!(
                            "    embedded AuthHandshake: key_index={} data.len={}",
                            auth.key_index,
                            auth.data.len()
                        );
                    }
                    Some(logi_conn_inner_frame::Frame::Request(req)) => {
                        println!("    embedded Request: further_confirm={} service={:?} trust_level={} private.len={}",
                            req.further_confirm, req.service_name, req.trust_level, req.private_data.len());
                    }
                    _ => println!("    embedded frame type: {}", embedded.frame_type),
                }
            } else {
                println!("    no embedded frame parsed (quick path or unknown)");
            }
        }
        Some(logi_conn_inner_frame::Frame::Request(req)) => {
            println!(
                "    Request: further_confirm={} service={:?} trust_level={} private.len={} options={}",
                req.further_confirm,
                req.service_name,
                req.trust_level,
                req.private_data.len(),
                !req.options.is_empty()
            );
        }
        Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
            println!(
                "    AuthHandshake: key_index={} data.len={}",
                auth.key_index,
                auth.data.len()
            );
        }
        Some(other) => println!("    frame: {:?}", other),
        None => println!("    no inner frame"),
    }
}
