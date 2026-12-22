//! 初始化和恢复使用与订阅相同的领域查询，JSON 完整快照中的协议诊断不参与工作台刷新。

use super::{
    events::{Domain, Subscription},
    AppClient, AppResult, HistoryFilter, Update,
};

pub(crate) const HISTORY_PAGE_SIZE: usize = 64;

/// 设备详情与剪贴板列表互斥。通知范围按来源索引选取，None 表示全部设备。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum HistoryQuery {
    #[default]
    Hidden,
    Clipboard { filter: HistoryFilter, search: String, ascending: bool },
    Device { id: String, name: String },
    Notifications { ids: Option<std::sync::Arc<std::collections::HashSet<i64>>>, search: String },
}

/// 只有同一版本的续页才携带上一页末项主键。刷新时从头恢复已展开的范围。
#[derive(Clone, Debug)]
pub(crate) struct HistoryRead {
    pub query: HistoryQuery,
    pub after: Option<i64>,
    /// 已展示的匹配记录数，首读或失效重读为零。
    pub offset: usize,
    pub limit: usize,
}

impl AppClient {
    pub(crate) fn subscribe(&self, domain: Domain) -> Subscription {
        self.runtime.changes.subscribe(domain)
    }

    #[cfg(test)]
    pub(crate) fn fetch_snapshot(&self) -> super::AppSnapshot {
        let mut snapshot = super::AppSnapshot::default();
        for domain in Domain::ALL {
            let history = HistoryRead { query: HistoryQuery::Hidden, after: None, offset: 0, limit: 0 };
            match self.read_domain(domain, None, history) {
                Ok(update) => {
                    update.apply(&mut snapshot);
                }
                Err(error) => {
                    tracing::warn!(?domain, %error, "初始化业务状态失败，通知已订阅的观察器重试");
                    self.runtime.changes.notify(domain);
                }
            }
        }
        snapshot
    }

    /// 历史未展示时只保留通知来源索引，互传任务仍可独立增量更新。
    pub(crate) fn read_domain(
        &self,
        domain: Domain,
        tasks: Option<Vec<String>>,
        history: HistoryRead,
    ) -> AppResult<Update> {
        #[cfg(test)]
        self.reads[domain as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(match domain {
            Domain::Account => self.account().snapshot().into(),
            Domain::Device => self.device().snapshot().into(),
            Domain::Clipboard => self.clipboard().history_page(history)?.into(),
            Domain::Transfer => self.transfer().update(tasks),
            Domain::Notification => self.notification().history_page(history)?.into(),
            Domain::Relay => self.notification().relay().into(),
            Domain::Ring => self.ring().snapshot().into(),
            Domain::Mirror => self.mirror().snapshot().into(),
            Domain::Settings => self.settings().snapshot().into(),
            Domain::Hotspot => self.hotspot().snapshot().into(),
        })
    }
}
