use super::service::BusinessServiceInfo;
use std::net::SocketAddr;

/// 已认证线路交换的可展示属性。不包含 AdvKey、账号、证书、凭据或原始业务扩展。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeerMetadata {
    pub advertised_device_id: Option<String>,
    pub device_name: String,
    pub device_type: u32,
    pub model_name: String,
    pub market_name: String,
    pub lyra_version: String,
    pub ssid: String,
    pub screen_state: Option<i32>,
    pub wlan_endpoint: Option<SocketAddr>,
    pub business_services: Vec<BusinessServiceInfo>,
    /// 对端 `com.xiaomi.mirror:cast` 服务的 `service_data[3] & 0x40` 能力位，
    /// 指示是否支持在 `RequestAppScreen` 中携带 `screen_from`，不暴露原始业务扩展字节。
    pub mirror_support_screen_from: bool,
}
