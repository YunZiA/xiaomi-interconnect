//! 宿主时间来源。墙钟与启动后的单调时间不是同一时间域。

/// Unix 毫秒，系统时钟早于 Unix epoch 时回退为零。
pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

pub fn unix_ms_i64() -> i64 {
    unix_ms().min(i64::MAX as u64) as i64
}

/// 标准线路时间戳拒绝无效系统时钟，不使用零时间哨兵。
pub fn protocol_unix_ms() -> anyhow::Result<u64> {
    let now = unix_ms();
    anyhow::ensure!(
        now > 0,
        "system clock is invalid for Xiaomi protocol timestamp"
    );
    Ok(now)
}

pub fn linux_monotonic_ms() -> Option<u64> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds = uptime.split_whitespace().next()?.parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some((seconds * 1000.0) as u64)
}
