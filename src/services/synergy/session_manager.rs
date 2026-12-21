//! Lyra team-upgrade session registry (`com.milink.runtime.lyra.session`).
//!
//! Xiaomi persists one `/session.json` per app id and lets a device act as
//! **dispatcher** (owns the session id, invites members) or **handler**
//! (joins with the dispatcher's id). Members are described by
//! `SessionMember{appId, networkDeviceId, role, version}` and wrapped in
//! `SessionWrap{clientNo, sessionId, sessionUri}`.
//!
//! The Android transport between peers is Binder/Parcel (`RequestPacket` with
//! `session_manager`, `on_join_session`, `on_leave_session`); the Linux peer
//! keeps the same data model and JSON persistence so session membership and
//! the advertised `UpgradeContinuityService` stay consistent, while peer
//! exchange happens over the authenticated business channel.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// `SessionManager.SESSION_ROLE_DISPATCHER`.
pub const SESSION_ROLE_DISPATCHER: i32 = 1;
/// `SessionManager.SESSION_FILENAME`.
pub const SESSION_FILENAME: &str = "session.json";
/// `MilinkConstants` RPC command names.
pub mod command {
}

/// `SessionMember`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMember {
    #[serde(rename = "appId", default)]
    pub app_id: String,
    #[serde(rename = "networkDeviceId", default)]
    pub network_device_id: String,
    #[serde(default)]
    pub role: i32,
    #[serde(default)]
    pub version: i32,
}

/// `SessionWrap` — a member plus the session identity it joined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWrap {
    #[serde(flatten)]
    pub member: SessionMember,
    #[serde(rename = "clientNo", default)]
    pub client_no: String,
    #[serde(rename = "sessionId", default)]
    pub session_id: String,
    #[serde(rename = "sessionUri", default)]
    pub session_uri: String,
}

impl SessionWrap {
    pub fn new(
        member: SessionMember,
        client_no: impl Into<String>,
        session_id: impl Into<String>,
        session_uri: impl Into<String>,
    ) -> Self {
        Self {
            member,
            client_no: client_no.into(),
            session_id: session_id.into(),
            session_uri: session_uri.into(),
        }
    }

    /// `SessionWrap` identity used by `sessionIdMap`.
    pub fn key(&self) -> (String, String) {
        (self.member.network_device_id.clone(), self.client_no.clone())
    }

    /// Handler map key used by `SessionManager.java:228, 358`
    /// (`"<sessionUri>:<networkDeviceId>:<appId>"`).
    pub fn handler_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.session_uri, self.member.network_device_id, self.member.app_id
        )
    }
}

/// `JoinSessionParaWrap` — join parameters carried by the RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinSessionParams {
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub roles: i32,
    #[serde(rename = "execute", default)]
    pub execute: String,
    #[serde(rename = "params", default)]
    pub params: String,
    #[serde(default)]
    pub flags: i32,
}

/// Persistent session state per app id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStore {
    #[serde(rename = "dispatcher", default)]
    pub dispatcher: HashMap<String, SessionWrap>,
    #[serde(rename = "handler", default)]
    pub handler: HashMap<String, SessionWrap>,
}

/// `SessionManager` equivalent with JSON persistence.
pub struct SessionManager {
    local_network_device_id: String,
    store_path: PathBuf,
    store: SessionStore,
}

impl SessionManager {
    /// Load `/session.json` from `app_dir` (missing file starts empty).
    /// Supports both Android's top-level JSON array of `SessionWrap` entries
    /// (`SessionManager.java:224-231`) and the legacy `{dispatcher, handler}` object.
    pub fn load(app_dir: impl AsRef<Path>, local_network_device_id: impl Into<String>) -> Self {
        let store_path = app_dir.as_ref().join(SESSION_FILENAME);
        let store = std::fs::read(&store_path)
            .ok()
            .and_then(|bytes| {
                if let Ok(wraps) = serde_json::from_slice::<Vec<SessionWrap>>(&bytes) {
                    let mut store = SessionStore::default();
                    for wrap in wraps {
                        if wrap.member.role == SESSION_ROLE_DISPATCHER {
                            store.dispatcher.insert(wrap.member.app_id.clone(), wrap);
                        } else {
                            store.handler.insert(wrap.handler_key(), wrap);
                        }
                    }
                    Some(store)
                } else {
                    serde_json::from_slice::<SessionStore>(&bytes).ok()
                }
            })
            .unwrap_or_default();
        Self {
            local_network_device_id: local_network_device_id.into(),
            store_path,
            store,
        }
    }

    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// `getNetworkDeviceId()`.
    pub fn local_network_device_id(&self) -> &str {
        &self.local_network_device_id
    }

    /// `buildSessionId` — dispatcher allocates its own id in `1000..2000`
    /// (`SessionManager.java:68`: `new SecureRandom().nextInt(1000) + 1000`).
    pub fn build_session_id(&self) -> String {
        use rand::RngExt;
        let value = rand::rng().random_range(1000..2000);
        value.to_string()
    }

    /// Register this device as dispatcher for `app_id`.
    pub fn become_dispatcher(
        &mut self,
        app_id: impl Into<String>,
        session_uri: impl Into<String>,
    ) -> anyhow::Result<SessionWrap> {
        let app_id = app_id.into();
        let session_id = self.build_session_id();
        let wrap = SessionWrap::new(
            SessionMember {
                app_id: app_id.clone(),
                network_device_id: self.local_network_device_id.clone(),
                role: SESSION_ROLE_DISPATCHER,
                version: 1,
            },
            format!("{}-{}", self.local_network_device_id, session_id),
            session_id,
            session_uri,
        );
        self.store.dispatcher.insert(app_id, wrap.clone());
        self.persist()?;
        Ok(wrap)
    }

    /// Handle `on_join_session`: add a handler member to the matching session.
    pub fn on_join_session(&mut self, wrap: SessionWrap) -> anyhow::Result<()> {
        if wrap.session_id.is_empty() {
            anyhow::bail!("join session requires a session id");
        }
        let app_id = wrap.member.app_id.clone();
        if !self.store.dispatcher.contains_key(&app_id) {
            anyhow::bail!("no dispatcher session for app {app_id}");
        }
        self.store.handler.insert(wrap.handler_key(), wrap);
        self.persist()
    }

    /// Handle `on_leave_session`.
    pub fn on_leave_session(&mut self, app_id: &str, network_device_id: &str) -> anyhow::Result<()> {
        let before = self.store.handler.len();
        self.store.handler.retain(|_, wrap| {
            !(wrap.member.app_id == app_id && wrap.member.network_device_id == network_device_id)
        });
        let mut removed = self.store.handler.len() != before;
        if let Some(wrap) = self.store.dispatcher.get(app_id) {
            if wrap.member.network_device_id == network_device_id {
                self.store.dispatcher.remove(app_id);
                removed = true;
            }
        }
        if !removed {
            anyhow::bail!("device is not a member of this session");
        }
        self.persist()
    }

    /// Every locally known member of `app_id` (`getLocalSessionWrapList`).
    pub fn members(&self, app_id: &str) -> Vec<SessionWrap> {
        let mut members = Vec::new();
        if let Some(wrap) = self.store.dispatcher.get(app_id) {
            members.push(wrap.clone());
        }
        for wrap in self.store.handler.values() {
            if wrap.member.app_id == app_id {
                members.push(wrap.clone());
            }
        }
        members
    }

    /// Sessions whose dispatcher is a remote device (`sessionIdMap` lookup).
    pub fn is_dispatcher(&self, app_id: &str) -> bool {
        self.store
            .dispatcher
            .get(app_id)
            .map(|wrap| wrap.member.network_device_id == self.local_network_device_id)
            .unwrap_or(false)
    }

    /// `getDeviceTypeFromNid` — the `urn:ndn:<type>:mi:<id>` prefix segment.
    pub fn device_type_from_nid(nid: &str) -> Option<&str> {
        nid.strip_prefix("urn:ndn:")
            .and_then(|rest| rest.split(':').next())
    }

    fn persist(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.store_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut entries: Vec<&SessionWrap> = Vec::with_capacity(
            self.store.dispatcher.len() + self.store.handler.len(),
        );
        entries.extend(self.store.dispatcher.values());
        entries.extend(self.store.handler.values());
        std::fs::write(&self.store_path, serde_json::to_vec_pretty(&entries)?)?;
        Ok(())
    }
}

