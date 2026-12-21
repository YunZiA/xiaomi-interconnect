//! Stable C ABI adapter. Only legacy in-process hosts use the global handle;
//! the Linux daemon owns its Runtime directly and never calls through C ABI.
use crate::runtime::Runtime;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

static LEGACY_RUNTIME: Mutex<Option<Arc<Runtime>>> = Mutex::new(None);
static EXIT_CLEANUP: OnceLock<()> = OnceLock::new();

fn runtime() -> Arc<Runtime> {
    LEGACY_RUNTIME
        .lock()
        .unwrap()
        .as_ref()
        .expect("cs_init not called")
        .clone()
}

unsafe fn cstr<'a>(value: *const c_char) -> &'a str {
    if value.is_null() {
        ""
    } else {
        CStr::from_ptr(value).to_str().unwrap_or("")
    }
}

fn initialize(data_dir: *const c_char) -> i32 {
    let directory = unsafe { cstr(data_dir) };
    if directory.is_empty() {
        return -1;
    }
    let mut slot = LEGACY_RUNTIME.lock().unwrap();
    if let Some(current) = slot.as_ref().filter(|current| !current.is_closed()) {
        return if current.config.data_dir == Path::new(directory) {
            0
        } else {
            -1
        };
    }
    let opened = Runtime::open(Path::new(directory)).and_then(|runtime| {
        runtime.start()?;
        Ok(runtime)
    });
    match opened {
        Ok(runtime) => {
            *slot = Some(runtime);
            if EXIT_CLEANUP.set(()).is_ok() {
                unsafe {
                    libc::atexit(cleanup_at_exit);
                }
            }
            0
        }
        Err(_) => -1,
    }
}

extern "C" fn cleanup_at_exit() {
    if let Some(runtime) = LEGACY_RUNTIME.lock().unwrap().as_ref() {
        let _ = runtime.cleanup_ephemeral_history();
    }
}

pub fn dispatch_daemon_request(input: &str) -> crate::service_api::Response {
    use crate::service_api::{failure, Request, VERSION};
    match serde_json::from_str::<Request>(input) {
        Err(_) => return failure("invalid_request", "Invalid daemon request"),
        Ok(request) if request.version != VERSION => {
            return failure("unsupported_version", "Unsupported daemon API version");
        }
        _ => {}
    }
    let runtime = LEGACY_RUNTIME.lock().unwrap().clone();
    match runtime {
        Some(runtime) => runtime.dispatch_daemon_request(input),
        None => failure("not_initialized", "Native service is not initialized"),
    }
}

#[no_mangle]
pub extern "C" fn cs_init(data_dir: *const c_char) -> i32 {
    initialize(data_dir)
}

#[no_mangle]
pub extern "C" fn cs_poll_clipboard() -> *mut c_char {
    runtime().cs_poll_clipboard()
}

#[no_mangle]
pub extern "C" fn cs_set_clipboard_polling_suspended(suspended: i32) {
    runtime().set_clipboard_polling_suspended(suspended)
}

#[no_mangle]
pub extern "C" fn cs_stop_clipboard_monitor() {
    runtime().stop_clipboard_monitor()
}

#[no_mangle]
pub extern "C" fn cs_record_clipboard_file(path: *const c_char) -> i32 {
    runtime().cs_record_clipboard_file(path)
}

#[no_mangle]
pub extern "C" fn cs_poll_events() -> *mut c_char {
    runtime().cs_poll_events()
}

#[no_mangle]
pub extern "C" fn cs_write_clipboard(text: *const c_char) -> i32 {
    runtime().cs_write_clipboard(text)
}

#[no_mangle]
pub extern "C" fn cs_write_clipboard_image(path: *const c_char) -> i32 {
    runtime().cs_write_clipboard_image(path)
}

#[no_mangle]
pub extern "C" fn cs_start_xiaomi_inbound() -> i32 {
    runtime().start_xiaomi_inbound()
}

#[no_mangle]
pub extern "C" fn cs_stop_xiaomi_inbound() {
    runtime().stop_xiaomi_inbound()
}

#[no_mangle]
pub extern "C" fn cs_xiaomi_inbound_running() -> i32 {
    runtime().xiaomi_inbound_running()
}

#[no_mangle]
pub extern "C" fn cs_xiaomi_state() -> *mut c_char {
    runtime().cs_xiaomi_state()
}

#[no_mangle]
pub extern "C" fn cs_send_to_xiaomi(text: *const c_char) -> i32 {
    runtime().cs_send_to_xiaomi(text)
}

#[no_mangle]
pub extern "C" fn cs_last_error() -> *mut c_char {
    runtime().cs_last_error()
}

#[no_mangle]
pub extern "C" fn cs_start_mdns() -> i32 {
    runtime().start_mdns()
}

#[no_mangle]
pub extern "C" fn cs_get_mdns_devices() -> *mut c_char {
    runtime().cs_get_mdns_devices()
}

#[no_mangle]
pub extern "C" fn cs_stop_mdns() {
    runtime().stop_mdns()
}

#[no_mangle]
pub extern "C" fn cs_scan_mdns() -> *mut c_char {
    runtime().cs_scan_mdns()
}

#[no_mangle]
pub extern "C" fn cs_service_request(request: *const c_char) -> *mut c_char {
    {
        let response = dispatch_daemon_request(unsafe { cstr(request) });
        CString::new(serde_json::to_string(&response).unwrap_or_default())
            .unwrap_or_default()
            .into_raw()
    }
}

#[no_mangle]
pub extern "C" fn cs_daemon_request(request: *const c_char) -> *mut c_char {
    {
        let response = crate::daemon::request(unsafe { cstr(request) }).unwrap_or_else(|_| {
            r#"{"version":1,"ok":false,"error":{"code":"daemon_unavailable","message":"Clipboard daemon is unavailable"}}"#.to_owned()
        });
        CString::new(response.trim_end())
            .unwrap_or_default()
            .into_raw()
    }
}

#[no_mangle]
pub extern "C" fn cs_get_history() -> *mut c_char {
    runtime().cs_get_history()
}

#[no_mangle]
pub extern "C" fn cs_delete_record(id: i64) -> i32 {
    runtime().delete_record(id)
}

#[no_mangle]
pub extern "C" fn cs_toggle_favorite(id: i64) -> i32 {
    runtime().toggle_favorite(id)
}

#[no_mangle]
pub extern "C" fn cs_clear_history() -> i32 {
    runtime().clear_history()
}

#[no_mangle]
pub extern "C" fn cs_get_history_persistence() -> i32 {
    runtime().get_history_persistence()
}

#[no_mangle]
pub extern "C" fn cs_set_history_persistence(enabled: i32) -> i32 {
    runtime().set_history_persistence(enabled)
}

#[no_mangle]
pub extern "C" fn cs_get_history_ttl_seconds() -> i32 {
    runtime().get_history_ttl_seconds()
}

#[no_mangle]
pub extern "C" fn cs_set_history_ttl_seconds(seconds: i32) -> i32 {
    runtime().set_history_ttl_seconds(seconds)
}

#[no_mangle]
pub extern "C" fn cs_cleanup_ephemeral_history() -> i32 {
    runtime().cleanup_ephemeral_history()
}

#[no_mangle]
pub extern "C" fn cs_device_name() -> *mut c_char {
    runtime().cs_device_name()
}

#[no_mangle]
pub extern "C" fn cs_device_id() -> *mut c_char {
    runtime().cs_device_id()
}

#[no_mangle]
pub extern "C" fn cs_public_key() -> *mut c_char {
    runtime().cs_public_key()
}

#[no_mangle]
pub extern "C" fn cs_channel_port() -> i32 {
    runtime().cs_channel_port()
}

#[no_mangle]
pub extern "C" fn cs_store_credential(
    user_id: *const c_char,
    service_token: *const c_char,
    c_user_id: *const c_char,
    ssecurity: *const c_char,
    pass_token: *const c_char,
) -> i32 {
    runtime().cs_store_credential(user_id, service_token, c_user_id, ssecurity, pass_token)
}

#[no_mangle]
pub extern "C" fn cs_load_credential() -> i32 {
    runtime().load_credential()
}

#[no_mangle]
pub extern "C" fn cs_is_logged_in() -> i32 {
    runtime().is_logged_in()
}

#[no_mangle]
pub extern "C" fn cs_logout() -> i32 {
    runtime().logout()
}

#[no_mangle]
pub extern "C" fn cs_user_name() -> *mut c_char {
    runtime().cs_user_name()
}

#[no_mangle]
pub extern "C" fn cs_free_string(value: *mut c_char) {
    if !value.is_null() {
        unsafe {
            drop(CString::from_raw(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_api_rejects_requests_before_runtime_initialization() {
        let response = dispatch_daemon_request(
            r#"{"version":1,"method":"clipboard.events","params":{}}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, "not_initialized");
    }
}
