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

/// 有符号 Unix 秒；早于 epoch 的墙钟保留负值，按时间单位向下取整。
pub fn unix_seconds() -> i64 {
    signed_unix_time(std::time::SystemTime::now(), 1_000_000_000)
}

/// 有符号 Unix 毫秒，用于需要保留 epoch 前时间语义的调用方。
pub fn unix_signed_ms() -> i64 {
    signed_unix_time(std::time::SystemTime::now(), 1_000_000)
}

fn signed_unix_time(time: std::time::SystemTime, nanos_per_unit: i128) -> i64 {
    let nanos = match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    nanos.div_euclid(nanos_per_unit).clamp(i64::MIN as i128, i64::MAX as i128) as i64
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn signed_time_preserves_floor_before_epoch() {
        let before = UNIX_EPOCH - Duration::from_millis(1);
        assert_eq!(signed_unix_time(before, 1_000_000_000), -1);
        assert_eq!(signed_unix_time(before, 1_000_000), -1);
        assert_eq!(signed_unix_time(UNIX_EPOCH, 1_000_000), 0);
        assert_eq!(signed_unix_time(UNIX_EPOCH + Duration::from_millis(1500), 1_000_000_000), 1);
    }
}
