//! Legacy C ABI conversion. Raw pointers never enter the domain modules.

use super::clipboard::local_clipboard_file_record;
use super::sync::filter_visible_discovered_devices;
use super::sync::serialize_discovered_devices;
use super::Runtime;
use super::MAX_HISTORY_ITEMS;
use crate::runtime::sync_state::XIAOMI_ACCOUNT_SID;
use crate::continuity::identity::account::ServiceToken;
use std::ffi::CStr;
use std::ffi::CString;
use std::os::raw::c_char;
use std::path::Path;
use std::sync::Arc;

impl Runtime {
    pub(crate) fn cs_store_credential(
        self: &Arc<Self>,
        user_id: *const c_char,
        service_token: *const c_char,
        c_user_id: *const c_char,
        ssecurity: *const c_char,
        pass_token: *const c_char,
    ) -> i32 {
        let token = ServiceToken {
            sid: XIAOMI_ACCOUNT_SID.into(),
            service_token: unsafe { cstr(service_token) }.to_string(),
            user_id: unsafe { cstr(user_id) }.to_string(),
            c_user_id: unsafe { cstr(c_user_id) }.to_string(),
            ssecurity: unsafe { cstr(ssecurity) }.to_string(),
            pass_token: match unsafe { cstr(pass_token) } {
                "" => None,
                value => Some(value.to_string()),
            },
            user_name: Some(unsafe { cstr(user_id) }.to_string()),
        };
        match self.install_credential(token, true) {
            Ok(()) => 0,
            Err(error) => {
                self.set_last_error(format!("Xiaomi credential storage failed: {error}"));
                -1
            }
        }
    }

    pub(crate) fn cs_user_name(self: &Arc<Self>) -> *mut c_char {
        match self.account.credential.lock().unwrap().as_ref() {
            Some(token) => cstring(token.user_name.as_deref().unwrap_or("小米用户")),
            None => cstring("未登录"),
        }
    }

    pub(crate) fn cs_get_history(self: &Arc<Self>) -> *mut c_char {
        let result = if self.history_persistence_enabled() {
            self.history.db.get_history(MAX_HISTORY_ITEMS)
        } else {
            Ok(self.runtime_history_snapshot())
        };
        match result {
            Ok(records) => {
                cstring(&serde_json::to_string(&records).unwrap_or_else(|_| "[]".into()))
            }
            Err(_) => cstring("[]"),
        }
    }

    pub(crate) fn cs_poll_clipboard(self: &Arc<Self>) -> *mut c_char {
        match self.capture_local_clipboard_event() {
            Ok(Some(content)) => cstring(&content),
            Ok(None) => std::ptr::null_mut(),
            Err(error) => {
                self.set_last_error(format!("Capture local clipboard failed: {error}"));
                std::ptr::null_mut()
            }
        }
    }

    pub(crate) fn cs_record_clipboard_file(self: &Arc<Self>, path: *const c_char) -> i32 {
        let path = Path::new(unsafe { cstr(path) });
        let record = match local_clipboard_file_record(path) {
            Ok(record) => record,
            Err(error) => {
                self.set_last_error(format!("Record local clipboard file failed: {error}"));
                return -1;
            }
        };
        match self.enqueue_record(record) {
            Ok(record) => {
                self.forward_local_clipboard_record(&record);
                0
            }
            Err(error) => {
                self.set_last_error(format!("Store local clipboard file failed: {error}"));
                -1
            }
        }
    }

    /// Drains every clipboard event persisted since the previous call. Unlike
    /// `cs_poll_clipboard`, this returns complete records with database IDs and
    /// never collapses multiple Xiaomi publications into a single latest value.
    pub(crate) fn cs_poll_events(self: &Arc<Self>) -> *mut c_char {
        let events = self
            .history
            .pending_events
            .lock()
            .unwrap()
            .drain(..)
            .map(|event| event.record)
            .collect::<Vec<_>>();
        cstring(&serde_json::to_string(&events).unwrap_or_else(|_| "[]".into()))
    }

    pub(crate) fn cs_write_clipboard(self: &Arc<Self>, text: *const c_char) -> i32 {
        let text = unsafe { cstr(text) };
        self.clipboard
            .monitor
            .lock()
            .unwrap()
            .write_and_suppress(text, std::time::Duration::from_secs(3))
            .map(|_| 0)
            .unwrap_or(-1)
    }

    pub(crate) fn cs_write_clipboard_image(self: &Arc<Self>, path: *const c_char) -> i32 {
        let path = Path::new(unsafe { cstr(path) });
        match self.write_clipboard_image_path(path) {
            Ok(()) => {
                *self.last_error.lock().unwrap() = None;
                0
            }
            Err(error) => {
                self.set_last_error(format!("Write image to Linux clipboard failed: {error}"));
                -1
            }
        }
    }

    pub(crate) fn cs_xiaomi_state(self: &Arc<Self>) -> *mut c_char {
        cstring(&self.transport.client.lock().unwrap().state_json())
    }

    pub(crate) fn cs_send_to_xiaomi(self: &Arc<Self>, text: *const c_char) -> i32 {
        let text = unsafe { cstr(text) };
        self.send_xiaomi_text(text)
            .map(|_| 0)
            .unwrap_or_else(|code| code)
    }

    pub(crate) fn cs_last_error(self: &Arc<Self>) -> *mut c_char {
        let error = self.last_error.lock().unwrap();
        cstring(error.as_deref().unwrap_or(""))
    }

    pub(crate) fn cs_get_mdns_devices(self: &Arc<Self>) -> *mut c_char {
        let devices = self.current_visible_discovered_devices();
        self.transport
            .client
            .lock()
            .unwrap()
            .note_discovery_count(devices.len());
        cstring(&serialize_discovered_devices(&devices))
    }

    /// Passive `_lyra-mdns._udp.local.` one-shot scan retained for diagnostics.
    ///
    /// `discovery_port`/legacy `port` are UDP discovery metadata, not a TCP data
    /// endpoint.  `sync_capable` stays false until trust and MessageCenter exist.
    pub(crate) fn cs_scan_mdns(self: &Arc<Self>) -> *mut c_char {
        match crate::continuity::discovery::mdns::scan_once(std::time::Duration::from_secs(3)) {
            Ok(devices) => {
                let devices = filter_visible_discovered_devices(
                    devices,
                    self.local_lyra_device_id.as_deref(),
                    &self.config.device_name,
                    *self.account.same_account_hash.lock().unwrap(),
                );
                self.transport
                    .client
                    .lock()
                    .unwrap()
                    .note_discovery_count(devices.len());
                cstring(&serialize_discovered_devices(&devices))
            }
            Err(error) => {
                self.set_last_error(format!("Lyra discovery failed: {error}"));
                cstring(&serde_json::json!({"error": error.to_string()}).to_string())
            }
        }
    }

    pub(crate) fn cs_device_name(self: &Arc<Self>) -> *mut c_char {
        cstring(&self.config.device_name)
    }

    pub(crate) fn cs_device_id(self: &Arc<Self>) -> *mut c_char {
        cstring(&self.config.device_id)
    }

    pub(crate) fn cs_public_key(self: &Arc<Self>) -> *mut c_char {
        cstring(&self.account.key_manager.public_key_hex())
    }

    pub(crate) fn cs_channel_port(self: &Arc<Self>) -> i32 {
        self.config.sync_port.into()
    }
}

pub(super) fn cstring(value: &str) -> *mut c_char {
    CString::new(value).unwrap_or_default().into_raw()
}

pub(super) unsafe fn cstr<'a>(pointer: *const c_char) -> &'a str {
    if pointer.is_null() {
        ""
    } else {
        CStr::from_ptr(pointer).to_str().unwrap_or("")
    }
}
