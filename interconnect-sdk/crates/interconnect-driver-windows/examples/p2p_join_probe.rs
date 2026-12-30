//! Windows Wi-Fi Direct 手动入组探针（会临时写入并清理本机 WLAN Profile 存储）。
//!
//! 用法（在 `interconnect-sdk/` 目录执行）：
//! `cargo run -p interconnect-driver-windows --example p2p_join_probe`

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("p2p_join_probe 仅支持在 Windows 宿主上运行");
}

#[cfg(target_os = "windows")]
fn main() -> anyhow::Result<()> {
    use interconnect_core::driver_api::wifi_p2p::{P2pJoinConfig, P2pJoinResult, WifiP2pDriver};
    use interconnect_core::driver_api::StopToken;
    use interconnect_driver_windows::wifi_p2p::WindowsWifiP2pDriver;
    use std::time::{Duration, Instant};

    let cfg = P2pJoinConfig {
        ssid: "DIRECT-omp-nonexistent-p2p".to_owned(),
        pwd: "12345678".to_owned(),
        auth_type: 0,
        band_type: 0,
        channel: 2412,
        peer_ipv4: Some("192.168.49.1".parse()?),
        local_ip: String::new(),
        mac_addr: String::new(),
        role_pair_type: 1,
    };

    let driver = WindowsWifiP2pDriver::default();
    let (attempts_before, _) = driver.join_stats();
    let started = Instant::now();
    let outcome = driver.join_group(&cfg, StopToken::default());
    let elapsed = started.elapsed();
    println!("join outcome -> {:?} in {elapsed:?}", outcome.as_ref().err());

    anyhow::ensure!(outcome.is_err(), "不存在的目标组必须返回失败");
    anyhow::ensure!(
        elapsed < Duration::from_secs(15),
        "入组耗时 {elapsed:?} 超出 15 秒预算"
    );

    let record = driver
        .last_join()
        .ok_or_else(|| anyhow::anyhow!("缺少入组诊断记录"))?;
    anyhow::ensure!(record.ssid == cfg.ssid && record.result != P2pJoinResult::Ok);
    anyhow::ensure!(driver.join_stats().0 > attempts_before);

    let profiles = std::process::Command::new("netsh")
        .args(["wlan", "show", "profiles"])
        .output()?;
    let listing = String::from_utf8_lossy(&profiles.stdout);
    let prefix = format!("xiaomi-p2p-gc-{}-", std::process::id());
    anyhow::ensure!(
        !listing.contains(&prefix),
        "残留临时 WLAN Profile {prefix}*:\n{listing}"
    );
    println!("Windows Wi-Fi Direct 失败入组与临时 Profile 清理校验通过");
    Ok(())
}
