//! Temporary diagnostic: try every stored D2D key against a captured
//! quick-connect sync-info credential. Reports only key indices, never keys.

use anyhow::Context;
use clipboard_sync_native::continuity::{
    auth::{
        adv_key_store::AdvKeyStore, d2d_cipher::DirectionalD2dKeys, d2d_store::D2dKeyStore,
        peer_store::TrustedPeerStore,
    },
    identity::bootstrap::{load_enrolled_identity, BootstrapPaths},
    wire::{
        netbus_frame::{decode_logi_conn_inner_frame, decode_miconnect_frame, logi_conn_inner_frame},
        trans_packet::decode_trans_packet,
    },
};
use std::fs;

/// Structural protobuf summary: "field:type:len" per field, values never
/// printed. Only tags 1..=15 (varint) and length-delimited fields are read.
fn describe_proto(bytes: &[u8]) -> String {
    let mut parts = Vec::new();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let Some((tag, wire)) = read_varint_tag(bytes, &mut offset) else {
            break;
        };
        match wire {
            0 => {
                let Some((value, _)) = read_varint(bytes, &mut offset) else {
                    break;
                };
                parts.push(format!("{tag}:varint:{value}"));
            }
            2 => {
                let Some((len, _)) = read_varint(bytes, &mut offset) else {
                    break;
                };
                let end = offset.saturating_add(len as usize);
                if end > bytes.len() {
                    parts.push(format!("{tag}:bytes:truncated"));
                    break;
                }
                parts.push(format!("{tag}:bytes:{len}"));
                offset = end;
            }
            other => {
                parts.push(format!("{tag}:wire{other}"));
                break;
            }
        }
        if parts.len() >= 32 {
            break;
        }
    }
    parts.join(" ")
}

fn read_varint_tag(bytes: &[u8], offset: &mut usize) -> Option<(u64, u64)> {
    let (value, _) = read_varint(bytes, offset)?;
    if value == 0 {
        return None;
    }
    Some((value >> 3, value & 0x7))
}

fn read_varint(bytes: &[u8], offset: &mut usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let start = *offset;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*offset)?;
        *offset += 1;
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Some((value, *offset - start));
        }
    }
    None
}

fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: tmp_try_d2d_keys <captured_private_data.bin>"))?;
    let bytes = fs::read(&path)?;
    let outer = decode_miconnect_frame(&bytes).context("decode MiConnectFrame")?;
    let v0 = outer.frame_v0.context("no v0")?;
    let logical = v0.logi_conn_frames.first().context("no logical frames")?;
    let inner = decode_logi_conn_inner_frame(&logical.data).context("decode inner")?;
    let info = match &inner.frame {
        Some(logi_conn_inner_frame::Frame::SyncInfo(info)) => info,
        _ => anyhow::bail!("not a SyncInfo"),
    };
    println!(
        "target: device_key={} encrypted_cred.len={} field8.len={}",
        info.device_key,
        info.encrypted_cred.len(),
        info.field8_unknown.len()
    );

    let data_dir = std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join(".local/share/clipboard-sync"))
        .context("HOME unset")?;
    let paths = BootstrapPaths::for_data_dir(&data_dir);
    let identity = load_enrolled_identity(&data_dir).context("load identity")?;
    let trusted =
        TrustedPeerStore::load(&paths.trusted_peers, &identity).context("load trusted peers")?;
    let store = D2dKeyStore::load(&paths.d2d_keys, &identity, &trusted).context("load d2d keys")?;

    println!("local identity DID matches store: ok");
    let candidates = store.inbound_authentication_candidates(info.device_key);
    println!("inbound candidates: {} records", candidates.len());
    let mut matched_cred = None;
    let mut matched_req = None;
    for (i, stored) in candidates.iter().enumerate() {
        let cred_ok = stored.keys().open_inbound(&info.encrypted_cred).is_ok();
        let req_ok = stored.keys().open_inbound(&info.field8_unknown).is_ok();
        println!(
            "  candidate[{i}]: local_idx={} peer_idx={} cred_decrypt={} req_decrypt={}",
            stored.local_key_index(),
            stored.peer_key_index(),
            cred_ok,
            req_ok
        );
        if cred_ok && matched_cred.is_none() {
            matched_cred = Some(stored.local_key_index());
            if std::env::var_os("XIAOMI_PROBE_DUMP_CRED_SHAPE").is_some() {
                if let Ok(plaintext) = stored.keys().open_inbound(&info.encrypted_cred) {
                    println!("decrypted phone credential: {} bytes", plaintext.len());
                    println!("  protobuf shape: {}", describe_proto(&plaintext));
                }
            }
        }
        if req_ok && matched_req.is_none() {
            matched_req = Some(stored.local_key_index());
        }
    }
    println!(
        "matched: cred_by_local_idx={:?} req_by_local_idx={:?}",
        matched_cred, matched_req
    );

    // Optional second argument: a captured logical-protocol TransPack. Try
    // every stored key to open the encrypted payload and report the decrypted
    // inner frame structure (never the plaintext content).
    if let Some(proto_path) = std::env::args().nth(2) {
        let proto = fs::read(&proto_path)?;
        let packet = decode_trans_packet(&proto)?;
        println!(
            "payload: data_type={} payload.len={}",
            packet.data_type,
            packet.payload.len()
        );
        let mut owned_envelopes: Vec<Vec<u8>> = Vec::new();
        if packet.data_type == 5 {
            // payload-v2: [dest_id:1][encrypt_marker:1][D2D envelope]
            if packet.payload.len() >= 2 {
                owned_envelopes.push(packet.payload[2..].to_vec());
            }
        } else if let Ok(outer) = decode_miconnect_frame(packet.payload) {
            if let Some(v0) = outer.frame_v0 {
                for logical in v0.logi_conn_frames {
                    owned_envelopes.push(logical.data);
                }
            }
        }
        for (ei, envelope) in owned_envelopes.iter().enumerate() {
            println!("  envelope[{ei}]: {} bytes", envelope.len());
            for (i, stored) in candidates.iter().enumerate() {
                let Ok(plaintext) = stored.keys().open_inbound(envelope) else {
                    continue;
                };
                println!(
                    "    opened by candidate[{i}] (local_idx={} peer_idx={}): {} bytes, inner: {}",
                    stored.local_key_index(),
                    stored.peer_key_index(),
                    plaintext.len(),
                    describe_proto(&plaintext),
                );
            }
        }
    }

    // Hypothesis: the quick-connect credential is sealed with an advertising
    // key rather than a D2D session key. Try both stored adv keys (remote and
    // local) without printing any key material.
    let adv_store = AdvKeyStore::load_or_create(&paths.adv_keys, &identity)
    .context("load adv keys")?;
    let peer_dids = trusted
        .credentials()
        .map(|c| c.did.clone())
        .collect::<Vec<_>>();
    let remote_key = peer_dids
        .iter()
        .find_map(|did| adv_store.remote_key(did).copied());
    for (label, key) in [
        ("remote(phone) adv_key", remote_key),
        ("local adv_key", Some(*adv_store.local_key())),
    ] {
        let Some(key) = key else { continue };
        let cred_ok = DirectionalD2dKeys::new(key.to_vec(), key.to_vec())
            .open_inbound(&info.encrypted_cred)
            .is_ok();
        let req_ok = DirectionalD2dKeys::new(key.to_vec(), key.to_vec())
            .open_inbound(&info.field8_unknown)
                .is_ok();
        println!("adv-key hypothesis [{label}]: cred_decrypt={cred_ok} req_decrypt={req_ok}");
    }
    Ok(())
}
