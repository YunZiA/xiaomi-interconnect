//! Privacy-safe structural inspector for Xiaomi Lyra mDNS TXT records.
//!
//! It never prints addresses, service instance names, device names, AppData,
//! or complete hashes. Only field names, lengths, TLV tags and template-match
//! results are emitted.

use base64::Engine;
use clipboard_sync_native::continuity::identity::bootstrap::load_enrolled_identity;
use mdns_sd::{ServiceDaemon, ServiceEvent};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SERVICE: &str = "_lyra-mdns._udp.local.";
const KNOWN_HEADER: [u8; 16] = [
    0x02, 0x41, 0x01, 0, 0, 0, 0, 0xA8, 0x6E, 0x00, 0x05, 0x19, 0x2F, 0x17, 0x30, 0x03,
];

fn main() -> anyhow::Result<()> {
    let seconds = std::env::args()
        .nth(1)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(12);
    let local_account_hash = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".local/share/clipboard-sync"))
        .and_then(|directory| load_enrolled_identity(&directory).ok())
        .map(|identity| {
            let digest = Sha256::digest(identity.uid.as_bytes());
            [digest[0], digest[1]]
        });

    let daemon = ServiceDaemon::new()?;
    let receiver = daemon.browse(SERVICE)?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut fingerprints = BTreeSet::new();
    let mut resolved = 0usize;

    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                resolved += 1;
                let mut property_shapes = Vec::new();
                for property in info.get_properties().iter() {
                    property_shapes.push(format!(
                        "{}:{}",
                        property.key(),
                        property.val().map_or(0, <[u8]>::len)
                    ));
                }
                property_shapes.sort();
                let Some(encoded) = info.get_property_val_str("AppData") else {
                    fingerprints.insert(format!(
                        "properties={} appdata=missing",
                        property_shapes.join(",")
                    ));
                    continue;
                };
                let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
                    fingerprints.insert(format!(
                        "properties={} appdata=invalid_base64",
                        property_shapes.join(",")
                    ));
                    continue;
                };
                let digest = Sha256::digest(&raw);
                let mut summary = format!(
                    "properties={} srv_port={} appdata_len={} digest_prefix={:02x}{:02x}{:02x}",
                    property_shapes.join(","),
                    info.get_port(),
                    raw.len(),
                    digest[0],
                    digest[1],
                    digest[2]
                );
                if raw.len() < KNOWN_HEADER.len() {
                    summary.push_str(" header=truncated");
                    fingerprints.insert(summary);
                    continue;
                }

                let mismatches: Vec<_> = (0..KNOWN_HEADER.len())
                    .filter(|index| !(3..7).contains(index) && raw[*index] != KNOWN_HEADER[*index])
                    .collect();
                summary.push_str(&format!(
                    " header_template_match={} header_diff_positions={mismatches:?}",
                    mismatches.is_empty()
                ));
                let account_hash_status = match local_account_hash {
                    Some(_) if raw[1] & 0x01 == 0 => "not_advertised",
                    Some(expected) if raw[7..9] == expected => "match",
                    Some(_) => "mismatch",
                    None => "local_identity_unavailable",
                };
                summary.push_str(&format!(" same_account_hash={account_hash_status}"));

                let mut offset = KNOWN_HEADER.len();
                let mut tlvs = Vec::new();
                while offset < raw.len() {
                    if raw.len() - offset < 2 {
                        tlvs.push("truncated_header".to_string());
                        break;
                    }
                    let tag = raw[offset];
                    let length = raw[offset + 1] as usize;
                    offset += 2;
                    let Some(end) = offset.checked_add(length) else {
                        tlvs.push(format!("{tag:02x}:overflow"));
                        break;
                    };
                    if end > raw.len() {
                        tlvs.push(format!("{tag:02x}:truncated({length})"));
                        break;
                    }
                    let value = &raw[offset..end];
                    let detail = match tag {
                        0x0A if value.len() == 3 => format!(
                            "/medium={}/port_nonzero={}",
                            value[0],
                            u16::from_be_bytes([value[1], value[2]]) != 0
                        ),
                        // Core Networking service flags. These two bytes are
                        // protocol capability bits, not identity material.
                        0x01 if value.len() == 2 => {
                            format!("/capability={:02x}{:02x}", value[0], value[1])
                        }
                        0x02 => format!(
                            "/utf8={}/chars={}",
                            std::str::from_utf8(value).is_ok(),
                            std::str::from_utf8(value).map_or(0, |text| text.chars().count())
                        ),
                        // MessageCenter advertises the TrustedDeviceInfo
                        // state-version through NetworkingUtils::Int16ToString.
                        // The native ByteBuffer uses little-endian order here.
                        0x23 if value.len() == 2 => format!(
                            "/state_version_le={}",
                            i16::from_le_bytes([value[0], value[1]])
                        ),
                        _ => {
                            let hash = Sha256::digest(value);
                            format!("/hash_prefix={:02x}{:02x}", hash[0], hash[1])
                        }
                    };
                    tlvs.push(format!("{tag:02x}:{length}{detail}"));
                    offset = end;
                }
                summary.push_str(&format!(" tlvs={}", tlvs.join(",")));
                fingerprints.insert(summary);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    println!("resolved_events={resolved}");
    println!("unique_shapes={}", fingerprints.len());
    for (index, fingerprint) in fingerprints.into_iter().enumerate() {
        println!("shape_{}={fingerprint}", index + 1);
    }
    let _ = daemon.stop_browse(SERVICE);
    let _ = daemon.shutdown();
    Ok(())
}
