//! diagnostics responsibilities of the Xiaomi inbound service.
use super::physical::Observation;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use std::path::Path;
use std::path::PathBuf;

pub(super) fn print_transport_stats(session: &XiaomiKcpSession) {
    let stats = session.transport_stats();
    println!(
        "KCP 线级统计：接收 {} 个 UDP 数据报；尝试发送 {} 个，成功 {} 个，发送错误 {} 个；ACK 段 {}，PUSH 段 {}，待确认段 {}。",
        stats.received_datagrams,
        stats.attempted_datagrams,
        stats.sent_datagrams,
        stats.send_errors,
        stats.sent_ack_segments,
        stats.sent_push_segments,
        stats.pending_send_segments,
    );
}

pub(super) fn capture_observed(observation: &mut Observation, kind: &str, bytes: &[u8]) {
    observation.capture_sequence = observation.capture_sequence.saturating_add(1);
    capture_message(
        &format!("{kind}_s{}", observation.session_index),
        bytes,
        observation.capture_sequence,
    );
}

pub(super) fn capture_message(kind: &str, bytes: &[u8], sequence: u32) {
    let Some(directory) = std::env::var_os("XIAOMI_INBOUND_CAPTURE_DIR").map(PathBuf::from) else {
        return;
    };
    if !kind
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return;
    }
    if std::fs::create_dir_all(&directory).is_err() {
        return;
    }
    protect_directory(&directory);
    let path = directory.join(format!("{sequence:04}_{kind}.bin"));
    if std::fs::write(&path, bytes).is_ok() {
        protect_file(&path);
    }
}

pub(super) fn protect_directory(path: &Path) {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
}

pub(super) fn protect_file(path: &Path) {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}
