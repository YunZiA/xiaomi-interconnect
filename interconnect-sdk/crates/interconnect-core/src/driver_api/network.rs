//! 通用网络接口观察数据与跨平台 Wi-Fi 热点连接契约；原生网卡枚举与入网由平台驱动执行。

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct SsidSnapshot {
    revision: u64,
    observed_at: Instant,
    /// 无连接或读取失败的结果也参与缓存，避免高频重复查询系统接口。
    ssid: Option<String>,
}

/// 跨平台共享的 Wi-Fi SSID 快照缓存。
///
/// 系统网络变更回调仅通过 [`Self::invalidate`] 递增代次，不获取查询锁或重入原生 API；
/// 读取端在代次变更或超过有效期后才执行实际查询，并将并发调用串行合并，防止旧结果覆盖新快照。
pub struct SsidCache {
    max_age: Duration,
    fallback_age: Duration,
    revision: AtomicU64,
    snapshot: Mutex<Option<SsidSnapshot>>,
}

impl SsidCache {
    /// 构造带已订阅（`max_age`）与未订阅回退（`fallback_age`）有效期的 SSID 缓存。
    pub const fn new(max_age: Duration, fallback_age: Duration) -> Self {
        Self {
            max_age,
            fallback_age,
            revision: AtomicU64::new(0),
            snapshot: Mutex::new(None),
        }
    }

    /// 递增缓存代次使当前快照失效；可供系统网络变更回调无锁调用。
    pub fn invalidate(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// 读取缓存的 SSID；若代次变更或超过有效期则调用 `query` 刷新并缓存结果（含 `None`）。
    ///
    /// 若查询期间收到 [`Self::invalidate`]，会丢弃旧结果并最多重试 1 次（总计 2 次尝试）；
    /// 持续震荡时清空缓存槽位并返回 `None`，避免阻塞调用线程。
    pub fn get(
        &self,
        subscribed: bool,
        mut query: impl FnMut() -> Option<String>,
    ) -> Option<String> {
        // 串行合并多个身份或调用方的并发查询，防止较早的结果覆盖新快照。
        let mut slot = self.snapshot.lock().ok()?;
        let mut revision = self.revision.load(Ordering::Acquire);
        let ttl = if subscribed {
            self.max_age
        } else {
            self.fallback_age
        };
        if let Some(previous) = slot.as_ref() {
            if previous.revision == revision && previous.observed_at.elapsed() < ttl {
                return previous.ssid.clone();
            }
        }

        // 查询期间发生切网就丢弃旧结果；最多尝试 2 次，避免网络震荡阻塞调用线程。
        for _ in 0..2 {
            let ssid = query();
            let current = self.revision.load(Ordering::Acquire);
            if current == revision {
                *slot = Some(SsidSnapshot {
                    revision,
                    observed_at: Instant::now(),
                    ssid: ssid.clone(),
                });
                return ssid;
            }
            revision = current;
        }
        *slot = None;
        None
    }
}

/// 本地非回环 IPv4 网络接口的观察信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalInterfaceInfo {
    pub name: String,
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
    /// 接口已运行，可用于挑选局域网端点。
    pub running: bool,
    pub point_to_point: bool,
}

/// 原生网络接口名称及点对点标记（含尚无 IPv4 地址的接口）。
#[derive(Clone)]
pub struct NetworkInterfaceInfo {
    pub name: String,
    pub point_to_point: bool,
}

/// 连接手机个人热点时使用的无线安全模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiSecurity {
    /// 开放网络（无密码）。
    Open,
    /// WPA2-PSK（AES）。
    Wpa2Psk,
    /// WPA3-SAE（AES）。
    Wpa3Sae,
    /// 由系统自动协商安全类型。
    Auto,
}

impl WifiSecurity {
    /// 根据手机热点回传的 `encrypt_type` 与密码推导目标 Wi-Fi 安全模式。
    pub fn from_hotspot_encrypt_type(encrypt_type: Option<u8>, password: &str) -> Self {
        if password.is_empty() || encrypt_type == Some(0) {
            Self::Open
        } else if encrypt_type == Some(3) {
            Self::Wpa3Sae
        } else {
            Self::Wpa2Psk
        }
    }
}

/// 系统层连接目标 Wi-Fi 热点的请求参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiJoinRequest {
    pub ssid: String,
    pub password: String,
    pub security: WifiSecurity,
    /// 单次连接流程（含扫描与关联重试）的总超时预算。
    pub timeout: Duration,
}

impl WifiJoinRequest {
    /// 构造默认 18 秒超时预算的热点连接请求。
    pub fn new(ssid: String, password: String, security: WifiSecurity) -> Self {
        Self {
            ssid,
            password,
            security,
            timeout: Duration::from_secs(18),
        }
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 生成 Windows `WlanSetProfile` 使用的个人热点 XML profile（手动模式，避免意外后台漫游）。
pub fn windows_hotspot_profile_xml(
    profile_name: &str,
    ssid: &str,
    password: &str,
    security: WifiSecurity,
) -> String {
    let ssid_block = if ssid.is_ascii() {
        format!("<name>{}</name>", xml_escape(ssid))
    } else {
        let hex: String = ssid.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        format!("<hex>{hex}</hex>")
    };
    let effective = if password.is_empty() {
        WifiSecurity::Open
    } else {
        security
    };
    let (auth, cipher, key_block) = match effective {
        WifiSecurity::Open => ("open", "none", String::new()),
        WifiSecurity::Wpa3Sae => (
            "WPA3SAE",
            "AES",
            format!(
                "<sharedKey><keyType>passPhrase</keyType><protected>false</protected>\
                 <keyMaterial>{}</keyMaterial></sharedKey>",
                xml_escape(password)
            ),
        ),
        WifiSecurity::Wpa2Psk | WifiSecurity::Auto => (
            "WPA2PSK",
            "AES",
            format!(
                "<sharedKey><keyType>passPhrase</keyType><protected>false</protected>\
                 <keyMaterial>{}</keyMaterial></sharedKey>",
                xml_escape(password)
            ),
        ),
    };
    format!(
        r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
  <name>{}</name>
  <SSIDConfig><SSID>{ssid_block}</SSID><nonBroadcast>false</nonBroadcast></SSIDConfig>
  <connectionType>ESS</connectionType>
  <connectionMode>manual</connectionMode>
  <MSM><security>
    <authEncryption><authentication>{auth}</authentication><encryption>{cipher}</encryption><useOneX>false</useOneX></authEncryption>
    {key_block}
  </security></MSM>
</WLANProfile>"#,
        xml_escape(profile_name),
    )
}

/// 从 `networksetup -listallhardwareports` 输出中解析 Wi-Fi / AirPort 对应的 BSD 接口名。
pub fn parse_macos_wifi_device(hardware_ports_output: &str) -> Option<String> {
    let mut in_wifi_block = false;
    for line in hardware_ports_output.lines() {
        let trimmed = line.trim();
        if let Some(port) = trimmed.strip_prefix("Hardware Port:") {
            let port = port.trim();
            in_wifi_block = port.eq_ignore_ascii_case("Wi-Fi")
                || port.eq_ignore_ascii_case("AirPort");
        } else if in_wifi_block {
            if let Some(device) = trimmed.strip_prefix("Device:") {
                let device = device.trim();
                if !device.is_empty() {
                    return Some(device.to_owned());
                }
            } else if trimmed.is_empty() {
                in_wifi_block = false;
            }
        }
    }
    None
}

/// 构造 macOS `networksetup -setairportnetwork` 参数列表。
pub fn macos_networksetup_join_args(device: &str, ssid: &str, password: &str) -> Vec<String> {
    let mut args = vec![
        "-setairportnetwork".to_owned(),
        device.to_owned(),
        ssid.to_owned(),
    ];
    if !password.is_empty() {
        args.push(password.to_owned());
    }
    args
}

/// 校验 macOS `networksetup -setairportnetwork` 输出；即使退出码为 0 也识别隐式失败提示。
pub fn macos_networksetup_output_error(
    stdout: &str,
    stderr: &str,
    exit_success: bool,
) -> Option<String> {
    let combined = format!("{stdout}\n{stderr}");
    let trimmed = combined.trim();
    let lower = trimmed.to_ascii_lowercase();
    let has_error_marker = lower.contains("could not find network")
        || lower.contains("failed to join network")
        || lower.contains("error:")
        || lower.contains("is not a wi-fi interface")
        || lower.contains("not a wi-fi interface")
        || lower.contains("invalid password");
    if !exit_success || has_error_marker {
        if trimmed.is_empty() {
            Some("networksetup 加入 Wi-Fi 失败".to_owned())
        } else {
            Some(trimmed.lines().next().unwrap_or(trimmed).trim().to_owned())
        }
    } else {
        None
    }
}

/// 构造 Linux `nmcli device wifi connect` 参数列表。
pub fn linux_nmcli_connect_args(ssid: &str, password: &str, wait_secs: u64) -> Vec<String> {
    let mut args = vec![
        "--wait".to_owned(),
        wait_secs.max(1).to_string(),
        "device".to_owned(),
        "wifi".to_owned(),
        "connect".to_owned(),
        ssid.to_owned(),
    ];
    if !password.is_empty() {
        args.push("password".to_owned());
        args.push(password.to_owned());
    }
    args
}

/// 构造 Linux `nmcli` 读取当前活跃 Wi-Fi SSID 的参数列表（强制 `--rescan no`，不触发主动扫描）。
pub fn linux_nmcli_active_wifi_args() -> [&'static str; 8] {
    [
        "-t",
        "-f",
        "active,ssid",
        "dev",
        "wifi",
        "list",
        "--rescan",
        "no",
    ]
}

/// 从 `iw dev <iface> link` 输出中提取当前关联的 Wi-Fi SSID；未关联或空值时返回 `None`。
pub fn parse_linux_iw_link_ssid(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("SSID:") {
            let ssid = rest.trim();
            if !ssid.is_empty() {
                return Some(ssid.to_owned());
            }
        }
    }
    None
}

/// 从 `nmcli -t -f active,ssid dev wifi list --rescan no` 输出中解析当前活跃的 Wi-Fi SSID。
pub fn parse_linux_nmcli_active_ssid(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("yes:") {
            let ssid = rest.trim();
            if !ssid.is_empty() {
                return Some(ssid.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotspot_encrypt_type_maps_to_expected_wifi_security() {
        assert_eq!(WifiSecurity::from_hotspot_encrypt_type(Some(0), "secret"), WifiSecurity::Open);
        assert_eq!(WifiSecurity::from_hotspot_encrypt_type(Some(2), ""), WifiSecurity::Open);
        assert_eq!(WifiSecurity::from_hotspot_encrypt_type(Some(2), "pass1234"), WifiSecurity::Wpa2Psk);
        assert_eq!(WifiSecurity::from_hotspot_encrypt_type(Some(3), "pass1234"), WifiSecurity::Wpa3Sae);
        assert_eq!(WifiSecurity::from_hotspot_encrypt_type(None, "pass1234"), WifiSecurity::Wpa2Psk);
    }

    #[test]
    fn windows_hotspot_profile_xml_escapes_secrets_and_encodes_unicode_ssid() {
        let xml = windows_hotspot_profile_xml(
            "Example&Profile",
            "示例热点",
            "a<b&c>d\"'e",
            WifiSecurity::Wpa3Sae,
        );
        assert!(xml.contains("<name>Example&amp;Profile</name>"));
        assert!(xml.contains("<hex>e7a4bae4be8be783ade782b9</hex>"));
        assert!(xml.contains("<authentication>WPA3SAE</authentication>"));
        assert!(xml.contains("<keyMaterial>a&lt;b&amp;c&gt;d&quot;&apos;e</keyMaterial>"));
        assert!(xml.contains("<connectionMode>manual</connectionMode>"));

        let open_xml = windows_hotspot_profile_xml(
            "OpenProfile",
            "ExamplePhoneAP",
            "",
            WifiSecurity::Wpa2Psk,
        );
        assert!(open_xml.contains("<name>ExamplePhoneAP</name>"));
        assert!(open_xml.contains("<authentication>open</authentication>"));
        assert!(!open_xml.contains("<sharedKey>"));
    }

    #[test]
    fn macos_hardware_ports_parser_and_networksetup_helpers_work() {
        let sample = "\
Hardware Port: Ethernet Adapter
Device: en4
Ethernet Address: 00:11:22:33:44:55

Hardware Port: Wi-Fi
Device: en1
Ethernet Address: 00:11:22:33:44:66
";
        assert_eq!(parse_macos_wifi_device(sample).as_deref(), Some("en1"));
        assert_eq!(
            macos_networksetup_join_args("en1", "ExamplePhoneAP", "fixture-pass"),
            vec!["-setairportnetwork", "en1", "ExamplePhoneAP", "fixture-pass"]
        );
        assert_eq!(
            macos_networksetup_join_args("en1", "ExamplePhoneAP", ""),
            vec!["-setairportnetwork", "en1", "ExamplePhoneAP"]
        );
        assert!(macos_networksetup_output_error("", "", true).is_none());
        assert!(macos_networksetup_output_error(
            "Could not find network ExamplePhoneAP.\n",
            "",
            true
        )
        .is_some());
        assert!(macos_networksetup_output_error("", "Failed to join network.", false).is_some());
    }

    #[test]
    fn linux_nmcli_connect_args_handles_open_and_secured_networks() {
        assert_eq!(
            linux_nmcli_connect_args("ExamplePhoneAP", "fixture-pass", 12),
            vec!["--wait", "12", "device", "wifi", "connect", "ExamplePhoneAP", "password", "fixture-pass"]
        );
        assert_eq!(
            linux_nmcli_connect_args("ExamplePhoneAP", "", 0),
            vec!["--wait", "1", "device", "wifi", "connect", "ExamplePhoneAP"]
        );
    }

    #[test]
    fn ssid_cache_caches_absence_and_refreshes_on_invalidation() {
        let cache = SsidCache::new(Duration::from_secs(60), Duration::from_secs(15));
        assert_eq!(cache.get(true, || None), None);
        assert_eq!(cache.get(true, || panic!("不应重枚举")), None);
        cache.invalidate();
        let next = Some("示例网络".to_owned());
        assert_eq!(cache.get(true, || next.clone()), next);
        assert_eq!(cache.get(true, || panic!("不应重枚举")), next);
        cache.invalidate();
        assert_eq!(cache.get(true, || None), None);
    }

    #[test]
    fn ssid_cache_expires_for_subscribed_and_unsubscribed_ttls() {
        let max_age = Duration::from_secs(60);
        let fallback_age = Duration::from_secs(15);
        for (subscribed, age) in [(true, max_age), (false, fallback_age)] {
            let cache = SsidCache::new(max_age, fallback_age);
            assert_eq!(
                cache.get(subscribed, || Some("示例旧网络".to_owned())).as_deref(),
                Some("示例旧网络")
            );
            cache
                .snapshot
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .observed_at = Instant::now() - age;
            assert_eq!(cache.get(subscribed, || None), None);
        }
    }

    #[test]
    fn ssid_cache_mid_query_invalidation_discards_stale_result_and_bounds_retries() {
        let cache = SsidCache::new(Duration::from_secs(60), Duration::from_secs(15));
        let mut calls = 0;
        let result = cache.get(true, || {
            calls += 1;
            if calls == 1 {
                cache.invalidate();
                Some("示例旧网络".to_owned())
            } else {
                Some("示例新网络".to_owned())
            }
        });
        assert_eq!(result.as_deref(), Some("示例新网络"));
        assert_eq!(calls, 2);

        cache.invalidate();
        calls = 0;
        let unstable = cache.get(true, || {
            calls += 1;
            cache.invalidate();
            Some("示例临时网络".to_owned())
        });
        assert_eq!(unstable, None);
        assert_eq!(calls, 2);
        assert!(cache.snapshot.lock().unwrap().is_none());
        assert_eq!(
            cache.get(true, || Some("稳定网络".to_owned())).as_deref(),
            Some("稳定网络")
        );
    }

    #[test]
    fn linux_active_wifi_args_and_parsers_work() {
        assert_eq!(
            linux_nmcli_active_wifi_args(),
            ["-t", "-f", "active,ssid", "dev", "wifi", "list", "--rescan", "no"]
        );

        let iw_connected = "\
Connected to 02:00:00:00:00:01 (on wlan0)
\tSSID: ExampleOffice-5G
\tfreq: 5745
\tsignal: -52 dBm
";
        assert_eq!(
            parse_linux_iw_link_ssid(iw_connected).as_deref(),
            Some("ExampleOffice-5G")
        );
        assert_eq!(parse_linux_iw_link_ssid("Not connected.\n"), None);
        assert_eq!(parse_linux_iw_link_ssid("\tSSID:   \n"), None);

        let nmcli_out = "\
no:NeighborAP
yes:Example:Colon:SSID
no:GuestAP
";
        assert_eq!(
            parse_linux_nmcli_active_ssid(nmcli_out).as_deref(),
            Some("Example:Colon:SSID")
        );
        assert_eq!(parse_linux_nmcli_active_ssid("no:OnlyInactive\n"), None);
        assert_eq!(parse_linux_nmcli_active_ssid("yes:   \n"), None);
        assert_eq!(
            parse_linux_nmcli_active_ssid("yes:\nyes:ValidSSID\n").as_deref(),
            Some("ValidSSID")
        );
    }
}
