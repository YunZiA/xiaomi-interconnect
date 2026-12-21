//! Stable, versioned control-plane contract shared by every host frontend.
//!
//! Transport, process supervision and platform code live elsewhere. Keeping
//! the wire envelope here prevents the C ABI adapter from becoming the owner
//! of application-domain types.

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

