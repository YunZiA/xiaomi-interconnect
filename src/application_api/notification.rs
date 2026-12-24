use super::{
    client::NotificationApi, AppClient, AppError, AppResult, ClientStatus, HistoryQuery,
    HistoryRead, NotificationHistoryView, NotificationState, RelayState,
};
use crate::ipc::protocol::{RpcRequest, RpcResponse};

impl NotificationApi<'_> {
    /// 来源索引覆盖历史全域。仅克隆当前页命中的正文，释放历史锁后再解析图标。
    pub(crate) fn history_page(&self, read: HistoryRead) -> AppResult<NotificationState> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::NotificationHistoryPage(read))? {
                RpcResponse::NotificationState(page) => Ok(page),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        let runtime = self
            .0
            .runtime()
            .expect("NotificationApi::history_page 进程内路径缺少 Runtime");
        let (sources, rows, more) = runtime.plugin_host.notify_trans.read_history(|items, sources| {
            let HistoryQuery::Notifications { ids, search } = &read.query else {
                return Ok((sources, Vec::new(), false));
            };
            let query = search.trim().to_lowercase();
            let start = match read.after {
                Some(last) => items.iter().position(|item| item.id == last)
                    .ok_or(AppError::Cancelled)? + 1,
                None => 0,
            };
            let mut matches = items.iter().zip(sources.iter()).skip(start).filter(|(item, source)| {
                ids.as_ref().is_none_or(|set| set.contains(&item.id))
                    && (query.is_empty() || [
                        crate::host::notify::app_display_name(&item.package_name),
                        &item.title, &item.content, &source.display_name(), &item.verify_code,
                    ].iter().any(|s| s.to_lowercase().contains(&query)))
            });
            let rows = matches.by_ref().take(read.limit).map(|(item, _)| item.clone()).collect();
            let more = matches.next().is_some();
            Ok::<_, AppError>((sources, rows, more))
        })?;
        Ok(NotificationState {
            notification_sources: sources.into(),
            notifications: runtime.notification_icons_for(rows).iter()
                .map(NotificationHistoryView::from_snapshot_item).collect::<Vec<_>>().into(),
            notifications_more: more,
        })
    }

    pub(crate) fn relay(&self) -> RelayState {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::NotificationRelay) {
                Ok(RpcResponse::RelayState(state)) => state,
                _ => RelayState {
                    notification_relay: Vec::new(),
                },
            };
        }
        let notification_relay = self
            .0
            .runtime()
            .expect("NotificationApi::relay 进程内路径缺少 Runtime")
            .plugin_host
            .notify_trans
            .client_statuses()
            .into_iter()
            .map(|status| ClientStatus {
                peer_id: status.peer_id,
                phase: status.phase.into(),
                description: status.phase.description(),
            })
            .collect();
        RelayState { notification_relay }
    }

    pub(crate) async fn delete(&self, ids: Vec<i64>) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::NotificationDelete { ids }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                if rt.delete_notifications(&ids)? != ids.len() {
                    return Err(AppError::InvalidInput);
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn clear(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::NotificationClear).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0.run(|rt| Ok(rt.clear_notifications()?)).await
    }
}
