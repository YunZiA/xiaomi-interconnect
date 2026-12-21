//! Xiaomi Lyra device-manager REST client.
//!
//! These endpoints are used by Continuity to publish and pull same-account
//! device records.  `deviceInfo` is intentionally accepted as an opaque JSON
//! string: its native schema is part of the Lyra handshake work and must not be
//! guessed or replaced by an incompatible Linux-specific object.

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
    /// Native Lyra JSON encoded as a JSON string by the DM service.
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

    /// Publish the exact native `deviceInfo` string produced by the Lyra
    /// identity layer.  Callers must not pass arbitrary JSON assembled by UI
    /// code; the server record participates in trusted-device signalling.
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
        // Linux has no Android MiPush registration, so msgPushType must be
        // omitted rather than falsely claiming a `mipush` channel.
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
        // Do not forward an arbitrary server message through logs/FFI; some
        // deployments include identifiers in it.
        bail!("Xiaomi device manager returned code {code}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_request_matches_gson_field_names_and_enum() {
        let value = serde_json::to_value(PullDeviceListRequest {
            biz_code: 1,
            did: "did-1",
            max_num: 5,
            pull_type: PullType::OnlyOnline,
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "bizCode": 1,
                "did": "did-1",
                "maxNum": 5,
                "pullType": "ONLY_ONLINE"
            })
        );
    }

    #[test]
    fn linux_update_omits_android_mipush_field() {
        let value = serde_json::to_value(UpdateDeviceInfoRequest {
            biz_code: 1,
            device_info: "{\"native\":true}",
            device_type: 4,
            did: "did-1",
            msg_push_type: None,
            origin_did: "lyra-1",
            push_policy: 0,
        })
        .unwrap();
        assert_eq!(value["deviceType"], 4);
        assert!(value.get("msgPushType").is_none());
        assert_eq!(value["deviceInfo"], "{\"native\":true}");
    }

    #[test]
    fn parses_device_list_response() {
        let result: ReturnResult<DeviceListResult> = serde_json::from_value(serde_json::json!({
            "code": 0,
            "message": "ok",
            "result": {"devices": [{
                "activeTime": 1,
                "deviceInfo": "{}",
                "did": "d",
                "state": "online",
                "uid": 2,
                "updateTime": 3
            }]}
        }))
        .unwrap();
        assert_eq!(result.result.unwrap().devices[0].did, "d");
    }
}
