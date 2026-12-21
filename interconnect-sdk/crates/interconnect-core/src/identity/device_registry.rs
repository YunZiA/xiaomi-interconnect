//! 小米 Lyra 设备管理 REST 客户端。
//!
//! 供 Continuity 用于发布与拉取同账号设备记录。`deviceInfo` 刻意作为不透明 JSON 字符串接收：
//! 其原生结构属于 Lyra 握手协议的一部分，绝不能用臆测的 Linux JSON 对象替代。

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use super::idm_http::{PassportAuth, RequestProfile, XiaomiHttpClient};

const UPDATE_PATH: &str =
    "/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/updateDevice";
const PULL_PATH: &str =
    "/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/pullDeviceInfo";
const DELETE_PATH: &str =
    "/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/deleteDevice";
const BIZ_CODE_LYRA: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub enum PullType {
    #[serde(rename = "DEFAULT")]
    Default,
    #[serde(rename = "ONLY_ONLINE")]
    OnlyOnline,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct PullDeviceListRequest<'a> {
    biz_code: u32,
    did: &'a str,
    max_num: u32,
    pull_type: PullType,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct UpdateDeviceInfoRequest<'a> {
    biz_code: u32,
    device_info: &'a str,
    device_type: u32,
    did: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    msg_push_type: Option<&'a str>,
    origin_did: &'a str,
    push_policy: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct DeleteDeviceRequest<'a> {
    biz_code: u32,
    device_type: u32,
    did: &'a str,
    origin_did: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudDevice {
    pub active_time: i64,
    /// 设备管理服务以 JSON 字符串形式封装的原生 Lyra JSON。
    pub device_info: String,
    pub did: String,
    pub state: String,
    #[serde(default)]
    pub trusted_types: i32,
    pub uid: i64,
    pub update_time: i64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DeviceListResult {
    #[serde(default)]
    pub devices: Vec<CloudDevice>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReturnResult<T> {
    code: i64,
    #[serde(default)]
    message: String,
    result: Option<T>,
}

pub struct DeviceManagerClient {
    auth: PassportAuth,
    http: XiaomiHttpClient,
}

impl DeviceManagerClient {
    pub fn online(auth: PassportAuth) -> anyhow::Result<Self> {
        Ok(Self {
            auth,
            http: XiaomiHttpClient::online()?,
        })
    }

    pub async fn pull_devices(
        &self,
        did: &str,
        max_num: u32,
        pull_type: PullType,
    ) -> anyhow::Result<Vec<CloudDevice>> {
        validate_did(did)?;
        if max_num == 0 || max_num > 100 {
            bail!("invalid Xiaomi device pull limit")
        }
        let payload = serde_json::to_value(PullDeviceListRequest {
            biz_code: BIZ_CODE_LYRA,
            did,
            max_num,
            pull_type,
        })?;
        let response = self
            .http
            .post_json(
                &self.auth,
                PULL_PATH,
                &payload,
                RequestProfile::DeviceManager,
            )
            .await?;
        let result: ReturnResult<DeviceListResult> =
            serde_json::from_value(response).context("parse Xiaomi device list")?;
        ensure_success(result.code, &result.message)?;
        Ok(result.result.map_or_else(Vec::new, |result| result.devices))
    }

    /// 发布由 Lyra 身份层生成的精确原生 `deviceInfo` 字符串。
    /// 调用方不得传入 UI 层拼装的任意 JSON，该服务端记录会参与可信设备信令。
    pub async fn update_device(
        &self,
        did: &str,
        origin_did: &str,
        device_type: u32,
        device_info: &str,
        push_policy: u32,
    ) -> anyhow::Result<()> {
        validate_did(did)?;
        validate_did(origin_did)?;
        if device_type == 0 || device_info.is_empty() {
            bail!("invalid Xiaomi device registration")
        }
        // Linux 没有 Android MiPush 注册信息，因此必须省略 msgPushType，
        // 避免错误宣称具备 `mipush` 通道。
        let payload = serde_json::to_value(UpdateDeviceInfoRequest {
            biz_code: BIZ_CODE_LYRA,
            device_info,
            device_type,
            did,
            msg_push_type: None,
            origin_did,
            push_policy,
        })?;
        let response = self
            .http
            .post_json(
                &self.auth,
                UPDATE_PATH,
                &payload,
                RequestProfile::DeviceManager,
            )
            .await?;
        let result: ReturnResult<serde_json::Value> =
            serde_json::from_value(response).context("parse Xiaomi update-device response")?;
        ensure_success(result.code, &result.message)
    }

    pub async fn delete_device(
        &self,
        did: &str,
        origin_did: &str,
        device_type: u32,
    ) -> anyhow::Result<()> {
        validate_did(did)?;
        validate_did(origin_did)?;
        if device_type == 0 {
            bail!("invalid Xiaomi device type")
        }
        let payload = serde_json::to_value(DeleteDeviceRequest {
            biz_code: BIZ_CODE_LYRA,
            device_type,
            did,
            origin_did,
        })?;
        let response = self
            .http
            .post_json(
                &self.auth,
                DELETE_PATH,
                &payload,
                RequestProfile::DeviceManager,
            )
            .await?;
        let result: ReturnResult<serde_json::Value> =
            serde_json::from_value(response).context("parse Xiaomi delete-device response")?;
        ensure_success(result.code, &result.message)
    }
}

fn validate_did(value: &str) -> anyhow::Result<()> {
    if value.is_empty()
        || value.len() > 512
        || value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        bail!("invalid Xiaomi device identifier")
    }
    Ok(())
}

fn ensure_success(code: i64, _server_message: &str) -> anyhow::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        // 不通过日志或 FFI 透传服务端任意 message，部分部署会在其中包含设备或账号标识。
        bail!("Xiaomi device manager returned code {code}")
    }
}

