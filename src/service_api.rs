//! 稳定的带版本号控制面契约，供前端与运行时共享。
//!
//! 传输、进程监管与平台适配代码位于其他模块；将线协议信封集中于此，
//! 可避免前端适配器演化为应用领域类型的所有者。

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Debug, Deserialize)]
pub struct Request {
    pub version: u32,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Serialize)]
pub struct Response {
    pub version: u32,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
}

#[derive(Serialize)]
pub struct ApiError {
    pub code: &'static str,
    pub message: String,
}

pub fn success(result: serde_json::Value) -> Response {
    Response {
        version: VERSION,
        ok: true,
        result: Some(result),
        error: None,
    }
}

pub fn failure(code: &'static str, message: impl Into<String>) -> Response {
    Response {
        version: VERSION,
        ok: false,
        result: None,
        error: Some(ApiError {
            code,
            message: message.into(),
        }),
    }
}

