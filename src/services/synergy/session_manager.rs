//! Lyra 团队接续会话注册表（对应 `com.milink.runtime.lyra.session`）。
//!
//! 小米按 `appId` 持久化 `/session.json`，设备可作为 **dispatcher**（持有会话 ID
//! 并邀请成员）或 **handler**（凭 dispatcher 的会话 ID 加入）。成员以
//! `SessionMember{appId, networkDeviceId, role, version}` 描述，并封装在
//! `SessionWrap{clientNo, sessionId, sessionUri}` 中。
//!
//! Android 端对等通信基于 Binder/Parcel（携带 `session_manager` / `on_join_session` /
//! `on_leave_session` 的 `RequestPacket`）；Linux 端保留一致的数据模型与 JSON 持久化格式，
//! 保持会籍与 `UpgradeContinuityService` 宣告一致，同时通过已认证业务通道交换对等消息。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 对应 `SessionManager.SESSION_ROLE_DISPATCHER`。
pub const SESSION_ROLE_DISPATCHER: i32 = 1;
/// 对应 `SessionManager.SESSION_FILENAME`。
pub const SESSION_FILENAME: &str = "session.json";
/// 预留 RPC 命令名模块（对应 `MilinkConstants`）。
pub mod command {
}

/// 对应 `SessionMember`。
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

/// 会话成员及其加入的会话标识（对应 `SessionWrap`）。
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

    /// `sessionIdMap` 使用的 `(network_device_id, client_no)` 标识键。
    pub fn key(&self) -> (String, String) {
        (self.member.network_device_id.clone(), self.client_no.clone())
    }

    /// `SessionManager` 使用的 handler 映射键（`"<sessionUri>:<networkDeviceId>:<appId>"`）。
    pub fn handler_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.session_uri, self.member.network_device_id, self.member.app_id
        )
    }
}

/// RPC 携带的加入会话参数（对应 `JoinSessionParaWrap`）。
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

/// 按应用 ID 持久化的会话状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStore {
    #[serde(rename = "dispatcher", default)]
    pub dispatcher: HashMap<String, SessionWrap>,
    #[serde(rename = "handler", default)]
    pub handler: HashMap<String, SessionWrap>,
}

/// 带 JSON 持久化的会话管理器（对应 `SessionManager`）。
pub struct SessionManager {
    local_network_device_id: String,
    store_path: PathBuf,
    store: SessionStore,
}

impl SessionManager {
    /// 从 `app_dir/session.json` 加载会话状态（文件缺失时返回空状态）；
    /// 同时兼容 Android 顶层 `SessionWrap` 数组格式与旧版 `{dispatcher, handler}` 对象格式。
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

    /// 返回本机网络设备 ID（对应 `getNetworkDeviceId()`）。
    pub fn local_network_device_id(&self) -> &str {
        &self.local_network_device_id
    }

    /// 生成 `[1000, 2000)` 范围内的随机调度器会话 ID（对应 `SessionManager.buildSessionId`）。
    pub fn build_session_id(&self) -> String {
        use rand::RngExt;
        let value = rand::rng().random_range(1000..2000);
        value.to_string()
    }

    /// 将本机注册为指定 `app_id` 的 dispatcher 并持久化。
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

    /// 处理 `on_join_session`：将 handler 成员加入对应会话并持久化。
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

    /// 处理 `on_leave_session`：从会话中移除指定成员并持久化。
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

    /// 返回本机已知的 `app_id` 全部成员列表（对应 `getLocalSessionWrapList`）。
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

    /// 判断本机是否为指定 `app_id` 会话的 dispatcher（对应 `sessionIdMap` 查询）。
    pub fn is_dispatcher(&self, app_id: &str) -> bool {
        self.store
            .dispatcher
            .get(app_id)
            .map(|wrap| wrap.member.network_device_id == self.local_network_device_id)
            .unwrap_or(false)
    }

    /// 从 `urn:ndn:<type>:mi:<id>` 格式的 NID 中提取设备类型段（对应 `getDeviceTypeFromNid`）。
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
        crate::host::atomic_file::write(&self.store_path, &serde_json::to_vec_pretty(&entries)?)?;
        Ok(())
    }
}

