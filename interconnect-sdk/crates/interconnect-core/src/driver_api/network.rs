//! 通用网络接口观察数据与跨平台 Wi-Fi 热点连接契约；原生网卡枚举与入网由平台驱动执行。

use std::net::Ipv4Addr;
use std::time::Duration;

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
}
