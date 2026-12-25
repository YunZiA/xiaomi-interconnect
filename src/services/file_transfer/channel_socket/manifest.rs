//! 同意接收只覆盖这次 FileSendRequest 列出的文件。每个标签最多消费一次，不能用迟到的元数据续传。

use super::super::{
    channel_wire::ReceivedMiShareFileMetadata,
    protocol::{MiShareFileInfo, MiShareFileSendComplete, MiShareFileSendRequest},
};
use anyhow::{ensure, Result};
use std::collections::HashMap;

pub(super) struct Manifest {
    pending: HashMap<String, MiShareFileInfo>,
    count: usize,
    /// 手机可省略或复用线路编号。原生通道的本地历史和取消标记只能绑定这次确认。
    pub(super) progress_root: String,
    pub(super) job_id: String,
}

impl Manifest {
    pub(super) fn new(request: &MiShareFileSendRequest, legacy: bool) -> Result<Self> {
        ensure!(legacy || !request.file_info.is_empty(), "互传文件清单为空");
        let mut pending = HashMap::new();
        for file in &request.file_info {
            if !legacy {
                super::validate_inbound_name(&file.name)?;
                ensure!(file.size > 0 && file.size as u64 <= crate::continuity::channel_rpc::MAX_MISHARE_STREAM_FILE_LEN,
                    "互传文件大小不符合加密流限制");
                ensure!(request.file_info.len() == 1 || !file.id.is_empty(), "批量互传缺少文件标签");
            }
            ensure!(pending.insert(file.id.clone(), file.clone()).is_none(), "互传请求包含重复的文件标签");
        }
        let progress_root = if legacy {
            request.legacy_progress_id()
        } else {
            format!("inbound-{}", uuid::Uuid::new_v4())
        };
        Ok(Self { count: pending.len(), pending, progress_root, job_id: request.job_id.clone() })
    }

    pub(super) fn declared_size(&self, tag: &str, legacy: bool) -> Option<usize> {
        let file = self.pending.get(tag).or_else(|| {
            if self.count == 1 && (tag.is_empty() || legacy) {
                self.pending.values().next()
            } else {
                None
            }
        })?;
        usize::try_from(file.size).ok().filter(|n| *n > 0)
    }

    /// 调用 take 后分配进度记录。首个文件复用接收确认时的任务，其余文件即使复用
    /// 相同的线路 packet_id，也必须分开记录进度与终态。
    pub(super) fn progress_id(&self) -> String {
        match self.count - self.pending.len() {
            1 => self.progress_root.clone(),
            index => format!("{}-file-{index}", self.progress_root),
        }
    }

    pub(super) fn take_stream(&mut self, name: &str, size: i64, tag: &str) -> Result<MiShareFileInfo> {
        let file = self.pending.get(tag).ok_or_else(|| anyhow::anyhow!("未确认或重复的互传文件标签"))?;
        ensure!(file.name == name && (size == file.size || size == -1), "文件流与已确认清单不符");
        Ok(self.pending.remove(tag).expect("已检查文件标签"))
    }

    pub(super) fn take(&mut self, meta: &ReceivedMiShareFileMetadata, legacy: bool) -> Result<MiShareFileInfo> {
        let key = if !self.pending.contains_key(&meta.tag) && self.count == 1
            && (meta.tag.is_empty() || legacy)
        {
            let (key, file) = self.pending.iter().next().ok_or_else(|| anyhow::anyhow!("文件已接收"))?;
            ensure!(meta.file_name.is_empty() || meta.file_name == file.name, "未确认的文件名");
            key.clone()
        } else {
            meta.tag.clone()
        };
        let file = self.pending.get(&key).ok_or_else(|| anyhow::anyhow!("未确认或重复的文件标签"))?;
        ensure!(file.size <= 0 || usize::try_from(file.size)? == meta.content_len, "文件大小与已确认请求不符");
        Ok(self.pending.remove(&key).expect("已检查文件标签"))
    }

    pub(super) fn check_complete(&self, complete: &MiShareFileSendComplete, legacy: bool) -> Result<()> {
        if !legacy || self.pending.len() < self.count {
            ensure!(self.pending.is_empty(), "互传任务尚有文件未接收");
            ensure!(self.job_id.is_empty() || complete.job_id.is_empty() || self.job_id == complete.job_id,
                "互传完成通知与任务不匹配");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_file_request_needs_a_bounded_size_and_distinct_batch_tags() {
        let mut request = MiShareFileSendRequest::default();
        assert!(Manifest::new(&request, false).is_err());
        request.file_info.push(MiShareFileInfo {
            name: "fixture.bin".into(), ..Default::default()
        });
        for size in [-1, 0, i64::MAX] {
            request.file_info[0].size = size;
            assert!(Manifest::new(&request, false).is_err());
            assert!(Manifest::new(&request, true).is_ok());
        }
        request.file_info[0].size = 3;
        request.file_info.push(MiShareFileInfo {
            id: "b".into(), name: "b.bin".into(), size: 4, ..Default::default()
        });
        assert!(Manifest::new(&request, false).is_err());
        request.file_info[0].id = "a".into();
        let files = Manifest::new(&request, false).unwrap();
        assert_eq!(files.declared_size("a", false), Some(3));
        assert_eq!(files.declared_size("", false), None);
        assert_eq!(files.declared_size("unknown", false), None);
    }

    #[test]
    fn native_approval_cannot_be_replayed_or_reassigned() {
        let mut request = MiShareFileSendRequest {
            job_id: "fixture".into(),
            file_info: vec![MiShareFileInfo {
                id: "1".into(), size: 3, name: "a".into(), ..Default::default()
            }],
            ..Default::default()
        };
        let mut manifest = Manifest::new(&request, false).unwrap();
        let retry = Manifest::new(&request, false).unwrap();
        assert_ne!(retry.progress_root, manifest.progress_root);
        assert_eq!(retry.job_id, manifest.job_id);
        assert_eq!(Manifest::new(&request, true).unwrap().progress_root, "inbound-fixture");
        let mut meta = ReceivedMiShareFileMetadata {
            packet_id: 1, tag: "unknown".into(), file_name: "a".into(), content_len: 3,
        };
        let mut complete = MiShareFileSendComplete { job_id: "fixture".into(), request_id: 1 };
        assert!(manifest.check_complete(&complete, false).is_err());
        assert!(manifest.take(&meta, false).is_err());
        assert!(Manifest::new(&request, true).unwrap().take(&meta, true).is_ok());
        meta.tag.clear();
        meta.file_name = "b".into();
        assert!(manifest.take(&meta, false).is_err());
        meta.file_name = "a".into();
        meta.content_len = 5;
        assert!(manifest.take(&meta, false).is_err());
        meta.content_len = 3;
        assert!(manifest.take(&meta, false).is_ok());
        assert!(manifest.take(&meta, false).is_err());
        assert!(manifest.check_complete(&complete, false).is_ok());
        complete.job_id = "other".into();
        assert!(manifest.check_complete(&complete, false).is_err());
        request.file_info.push(request.file_info[0].clone());
        assert!(Manifest::new(&request, false).is_err());
    }
}
