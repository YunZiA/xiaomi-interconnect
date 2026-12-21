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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_envelope_omits_the_inactive_branch() {
        let success = serde_json::to_value(success(serde_json::json!({"ready": true}))).unwrap();
        assert_eq!(success["version"], VERSION);
        assert_eq!(success["result"]["ready"], true);
        assert!(success.get("error").is_none());

        let failure = serde_json::to_value(failure("not_ready", "not ready")).unwrap();
        assert_eq!(failure["ok"], false);
        assert!(failure.get("result").is_none());
        assert_eq!(failure["error"]["code"], "not_ready");
    }
}
