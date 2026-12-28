//! 同一账号代次内共享授权与云端写入限制，请求头协商本身不能授权内容访问。

use super::request::{tagged_cloud_error, CloudSyncReason};
use std::sync::atomic::{AtomicU64, Ordering};

/// 客户端按请求创建，限制由运行时按账号代次共享，不能随界面重启或关闭横幅失效。
#[derive(Default)]
pub(crate) struct CloudContentAccess {
    pub(super) e2ee: super::e2ee::Session,
    pub(super) notes: ContentWrites,
    pub(super) todos: ContentWrites,
    pub(super) gallery: ContentWrites,
}

impl CloudContentAccess {
    /// 授权期间或等待验证时，禁止旧界面把解密内容写回普通缓存。
    pub(crate) fn protected(&self) -> bool {
        self.e2ee.protected()
    }

    /// 按原始业务路径选择限制，重定向不得改变业务归属。配额和查找设备不涉及内容写入。
    pub(super) fn for_request(&self, path_or_url: &str) -> Option<&ContentWrites> {
        let absolute;
        let path = if path_or_url.starts_with('/') {
            path_or_url
        } else {
            absolute = reqwest::Url::parse(path_or_url).ok()?;
            absolute.path()
        };
        if path.starts_with("/mic/note/")
            || path.starts_with("/mic/file/")
            || matches!(
                path,
                "/file/v2/user/request_upload_file" | "/file/v2/user/commit"
            )
        {
            Some(&self.notes)
        } else if path.starts_with("/mic/todo/") {
            Some(&self.todos)
        } else if path.starts_with("/mic/gallery/") && !path.ends_with("/quota") {
            Some(&self.gallery)
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(super) struct ContentWrites {
    /// 每次收到 11008 都递增。两个计数相等仅表示没有待处理的拒绝，不代表已经获得内容密钥。
    denied: AtomicU64,
    cleared: AtomicU64,
}

impl ContentWrites {
    pub(super) fn deny(&self) {
        self.denied.fetch_add(1, Ordering::AcqRel);
    }

    /// 只有拒绝之后发起且完整成功的同步才可恢复普通写入。迟到的成功响应不能覆盖新拒绝。
    pub(super) fn begin_sync(&self) -> impl FnOnce(bool) + '_ {
        let revision = self.denied.load(Ordering::Acquire);
        move |success| {
            if success {
                self.cleared.fetch_max(revision, Ordering::AcqRel);
            }
        }
    }

    pub(super) fn check(&self) -> anyhow::Result<()> {
        let cleared = self.cleared.load(Ordering::Acquire);
        if self.denied.load(Ordering::Acquire) != cleared {
            return Err(tagged_cloud_error(
                CloudSyncReason::E2eeRequired,
                "此内容受端到端加密保护（11008），已停止普通写入",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::micloud::{cloud_e2ee_notice, MiCloudAccountClient};

    #[test]
    fn failed_or_outdated_sync_cannot_clear_a_newer_denial() {
        let writes = ContentWrites::default();
        let before = writes.begin_sync();
        writes.deny();
        before(true);
        assert!(writes.check().is_err());
        let retry = writes.begin_sync();
        writes.deny();
        retry(true);
        writes.begin_sync()(false);
        assert!(writes.check().is_err());
        writes.begin_sync()(true);
        assert!(writes.check().is_ok());
    }

    #[test]
    fn notes_and_attachments_share_a_restriction_but_quota_and_find_are_independent() {
        let access = CloudContentAccess::default();
        access
            .for_request("/mic/note/pc/v3.1/user/full/deleted")
            .unwrap()
            .deny();
        for path in [
            "/mic/note/pc/v3.1/user/note",
            "/file/v2/user/request_upload_file",
            "/file/v2/user/commit",
        ] {
            assert!(access.for_request(path).unwrap().check().is_err());
        }
        assert!(access.todos.check().is_ok());
        assert!(access.gallery.check().is_ok());
        access
            .for_request("https://example.invalid/mic/gallery/pc/v3/user/full")
            .unwrap()
            .deny();
        assert!(access.gallery.check().is_err());
        assert!(access
            .for_request("/mic/gallery/pc/v3/user/quota")
            .is_none());
        assert!(access.for_request("/find/v3/device/status").is_none());
    }

    #[tokio::test]
    async fn blocked_uploads_stop_before_decoding_an_image_or_opening_a_file() {
        let client = MiCloudAccountClient::new(
            "fixture-user".into(),
            "fixture-pass".into(),
            "fixture-cuid".into(),
            Default::default(),
        );
        client.content_access.notes.deny();
        client.content_access.gallery.deny();
        let note = client.upload_note_image("!").await.unwrap_err();
        let media = client
            .upload_media(std::path::Path::new("fixture-missing.jpg"), "fixture-album")
            .await
            .unwrap_err();
        for error in [note, media] {
            assert!(cloud_e2ee_notice(&error).unwrap().contains("11008"));
        }
    }
}
