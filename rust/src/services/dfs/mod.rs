//! Distributed file service (DFS) control model.
//!
//! Mirrors `com.xiaomi.dist.file`:
//! * `DfsConnection` announces `IDistributedFileServer`, requests
//!   `SambaUserInfo` over the authenticated RPC channel and then mounts the
//!   phone's Samba share.
//! * `SambaUserInfo{mUserName, mPassword, mPort, mSambaRoot, mSambaRootList,
//!   mUploadPath}` is the only credential material exchanged; the data channel
//!   itself is SMB2 (`smb://user@ip:port/root`).
//!
//! The Linux peer models the control plane and the share discovery here. The
//! SMB2 data channel is a separate backend chosen by the host: this crate has
//! no SMB stack, so [`DfsClient`] requires an injected [`DfsDataChannel`] and
//! reports [`DfsError::NoDataChannel`] instead of pretending access works.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// `SambaUserInfo` (`com.xiaomi.dist.file.client.core.rpc.protocol.SambaUserInfo`).
///
/// Android's Gson serializes the `m*` Java field names (`mUserName`, `mPassword`,
/// `mPort`, `mSambaRoot`, `mSambaRootList`, `mUploadPath`); camelCase aliases are
/// also accepted on deserialization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SambaUserInfo {
    #[serde(rename = "mUserName", alias = "userName", default)]
    pub user_name: String,
    #[serde(rename = "mPassword", alias = "password", default)]
    pub password: String,
    #[serde(rename = "mPort", alias = "port", default)]
    pub port: u16,
    #[serde(rename = "mSambaRoot", alias = "sambaRoot", default)]
    pub samba_root: String,
    #[serde(rename = "mSambaRootList", alias = "sambaRootList", default)]
    pub samba_root_list: Vec<String>,
    #[serde(rename = "mUploadPath", alias = "uploadPath", default)]
    pub upload_path: String,
}

impl SambaUserInfo {
    /// `DfsConnection.getSambaApiRootPath` (`DfsConnection.java:313-318`) — `smb://<user>@<ip>`.
    pub fn samba_root_url(&self, ip: &str) -> String {
        format!("smb://{}@{}", self.user_name, ip)
    }

    /// Full share URL including port and root share — `smb://<user>@<ip>:<port>/<root>`.
    pub fn api_root(&self, ip: &str) -> String {
        format!(
            "smb://{}@{}:{}/{}",
            self.user_name, ip, self.port, self.samba_root
        )
    }
    /// Shares offered to the peer (`sambaRootList`, with `sambaRoot` first).
    pub fn shares(&self) -> Vec<String> {
        let mut shares = Vec::new();
        if !self.samba_root.is_empty() {
            shares.push(self.samba_root.clone());
        }
        for share in &self.samba_root_list {
            if !shares.iter().any(|known| known == share) {
                shares.push(share.clone());
            }
        }
        shares
    }
}

/// Errors surfaced by the DFS client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DfsError {
    /// No `SambaUserInfo` was received from the peer.
    NoCredentials,
    /// The host did not inject an SMB2 backend.
    NoDataChannel,
    /// The backend rejected the operation.
    Backend(String),
}

impl std::fmt::Display for DfsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCredentials => write!(f, "distributed file service returned no Samba user info"),
            Self::NoDataChannel => write!(f, "no SMB2 data channel is configured"),
            Self::Backend(error) => write!(f, "SMB2 backend error: {error}"),
        }
    }
}

impl std::error::Error for DfsError {}

/// One directory entry returned by the data channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DfsEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// SMB2 (or any equivalent) data channel behind DFS.
pub trait DfsDataChannel: Send + Sync {
    /// List `path` relative to the mounted share.
    fn list(&self, share: &str, path: &str) -> Result<Vec<DfsEntry>, DfsError>;
    /// Read one file.
    fn read(&self, share: &str, path: &str) -> Result<Vec<u8>, DfsError>;
    /// Write one file to `upload_path`.
    fn write(&self, share: &str, path: &str, bytes: &[u8]) -> Result<(), DfsError>;
}

/// DFS client: holds the negotiated credentials plus an optional data channel.
pub struct DfsClient {
    info: SambaUserInfo,
    peer_ip: String,
    channel: Option<Arc<dyn DfsDataChannel>>,
}

impl DfsClient {
    pub fn new(peer_ip: impl Into<String>, info: SambaUserInfo) -> Self {
        Self {
            info,
            peer_ip: peer_ip.into(),
            channel: None,
        }
    }

    /// Attach the host's SMB2 backend after `SambaUserInfo` negotiation.
    pub fn with_channel(mut self, channel: Arc<dyn DfsDataChannel>) -> Self {
        self.channel = Some(channel);
        self
    }

    pub fn samba_user_info(&self) -> &SambaUserInfo {
        &self.info
    }

    pub fn shares(&self) -> Vec<String> {
        self.info.shares()
    }

    pub fn api_root(&self) -> String {
        self.info.api_root(&self.peer_ip)
    }

    pub fn has_data_channel(&self) -> bool {
        self.channel.is_some()
    }

    fn channel(&self) -> Result<&Arc<dyn DfsDataChannel>, DfsError> {
        if self.info.user_name.is_empty() || self.info.samba_root.is_empty() {
            return Err(DfsError::NoCredentials);
        }
        self.channel.as_ref().ok_or(DfsError::NoDataChannel)
    }

    pub fn list(&self, path: &str) -> Result<Vec<DfsEntry>, DfsError> {
        let channel = self.channel()?;
        channel.list(&self.info.samba_root, path)
    }

    pub fn read(&self, path: &str) -> Result<Vec<u8>, DfsError> {
        let channel = self.channel()?;
        channel.read(&self.info.samba_root, path)
    }

    pub fn write(&self, path: &str, bytes: &[u8]) -> Result<(), DfsError> {
        let channel = self.channel()?;
        let target = if self.info.upload_path.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{}", self.info.upload_path.trim_end_matches('/'), path.trim_start_matches('/'))
        };
        channel.write(&self.info.samba_root, &target, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct MemoryChannel {
        files: Mutex<HashMap<String, Vec<u8>>>,
    }

    impl DfsDataChannel for MemoryChannel {
        fn list(&self, _share: &str, _path: &str) -> Result<Vec<DfsEntry>, DfsError> {
            Ok(vec![DfsEntry {
                name: "a.txt".into(),
                is_dir: false,
                size: 3,
            }])
        }
        fn read(&self, _share: &str, path: &str) -> Result<Vec<u8>, DfsError> {
            self.files
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .ok_or_else(|| DfsError::Backend("missing".into()))
        }
        fn write(&self, _share: &str, path: &str, bytes: &[u8]) -> Result<(), DfsError> {
            self.files.lock().unwrap().insert(path.into(), bytes.to_vec());
            Ok(())
        }
    }

    fn info() -> SambaUserInfo {
        SambaUserInfo {
            user_name: "user".into(),
            password: "secret".into(),
            port: 445,
            samba_root: "share".into(),
            samba_root_list: vec!["upload".into()],
            upload_path: "upload".into(),
        }
    }

    #[test]
    fn samba_model_builds_share_paths_and_roundtrips_gson_names() {
        let info = info();
        assert_eq!(info.samba_root_url("192.168.1.5"), "smb://user@192.168.1.5");
        assert_eq!(info.api_root("192.168.1.5"), "smb://user@192.168.1.5:445/share");
        assert_eq!(info.shares(), ["share", "upload"]);
        let mut duplicate = info.clone();
        duplicate.samba_root_list = vec!["share".into(), "other".into()];
        assert_eq!(duplicate.shares(), ["share", "other"]);

        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"mUserName\":\"user\""));
        assert_eq!(serde_json::from_str::<SambaUserInfo>(&json).unwrap(), info);
        let camel = r#"{"userName":"user","password":"secret","port":445,"sambaRoot":"share","sambaRootList":["upload"],"uploadPath":"upload"}"#;
        assert_eq!(serde_json::from_str::<SambaUserInfo>(camel).unwrap(), info);
    }
    #[test]
    fn client_requires_credentials_and_channel() {
        let empty = DfsClient::new("10.0.0.2", SambaUserInfo::default());
        assert_eq!(empty.list("/"), Err(DfsError::NoCredentials));

        let client = DfsClient::new("10.0.0.2", info());
        assert_eq!(client.list("/"), Err(DfsError::NoDataChannel));
        assert!(!client.has_data_channel());

        let channel = Arc::new(MemoryChannel {
            files: Mutex::new(HashMap::new()),
        });
        let client = client.with_channel(channel);
        assert!(client.has_data_channel());
        client.write("b.txt", b"abc").unwrap();
        assert_eq!(client.read("upload/b.txt").unwrap(), b"abc");
        assert_eq!(client.list("/").unwrap().len(), 1);
    }
}
