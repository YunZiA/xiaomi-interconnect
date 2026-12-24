use super::{
    client::{ClientBackend, ClipboardApi},
    AppClient, AppResult, ClipboardItemView, ClipboardState, HistoryFilter, HistoryQuery,
    HistoryRead,
};
use crate::ipc::protocol::{RpcRequest, RpcResponse};

/// 单页剪贴板历史经 JSON 序列化后的累计体积预算（16 MiB），
/// 计入控制字符 `\u00XX`（6 倍膨胀）与全部字段开销，保证跨进程单帧体积远低于 IPC 64 MiB 上限。
const HISTORY_PAGE_BYTE_BUDGET: usize = 16 * 1024 * 1024;

struct JsonByteCounter(usize);

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 统计单条剪贴板条目经 JSON 编码（含控制字符转义及结构体字段开销）后的精确字节数。
fn clipboard_item_json_bytes(item: &ClipboardItemView) -> usize {
    let mut counter = JsonByteCounter(0);
    if serde_json::to_writer(&mut counter, item).is_ok() {
        counter.0.saturating_add(1)
    } else {
        item.content.len().saturating_mul(6).saturating_add(512)
    }
}

#[cfg(test)]
mod tests;

impl ClipboardApi<'_> {
    /// 毫秒时间戳等于截止值时记录仍然可见。收藏项永不过期，空列表无需安排刷新。
    pub(crate) fn next_expiry(&self, items: &[ClipboardItemView]) -> Option<std::time::Duration> {
        let oldest = items
            .iter()
            .filter(|item| !item.is_favorite)
            .map(|item| item.created_at_ms)
            .min()?;
        let ttl_secs = match &self.0.backend {
            ClientBackend::InProcess(rt) => rt.get_history_ttl_seconds(),
            ClientBackend::Ipc(ipc) => ipc.history_ttl_seconds(),
        };
        let ttl = i64::from(ttl_secs) * 1000;
        let deadline = oldest.saturating_add(ttl).saturating_add(1);
        let remaining = deadline.saturating_sub(chrono::Utc::now().timestamp_millis());
        Some(std::time::Duration::from_millis(
            remaining.clamp(1, 86_400_000 * 30) as u64,
        ))
    }

    /// 先筛选轻量字段，搜索时只为位图候选和动态来源命中项分批补齐正文。
    pub(crate) fn history_page(&self, read: HistoryRead) -> AppResult<ClipboardState> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::ClipboardHistoryPage(read))? {
                RpcResponse::ClipboardState(page) => Ok(page),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        let mut page = ClipboardState { history: Vec::new().into(), history_more: false };
        let (filter, search, ascending) = match &read.query {
            HistoryQuery::Clipboard { filter, search, ascending } => (*filter, search.trim(), *ascending),
            HistoryQuery::Device { .. } => (HistoryFilter::All, "", false),
            _ => return Ok(page),
        };
        let runtime = self.0.active_runtime()?;
        let unfiltered = matches!(read.query, HistoryQuery::Clipboard {
            filter: HistoryFilter::All, ascending: false, ..
        }) && search.is_empty();
        // 顺序浏览只多取相邻的轻量字段，前一项校验游标，后一项判断是否可续页。
        let mut headers = if unfiltered {
            let preceding = usize::from(read.after.is_some());
            runtime.clipboard_headers(read.offset.saturating_sub(preceding), read.limit + preceding + 1)?
        } else {
            runtime.clipboard_headers(0, usize::MAX)?
        };
        if ascending {
            headers.reverse();
        }
        let start = match read.after {
            Some(last) => {
                let pos = headers.iter().position(|r| r.id == last).ok_or(super::AppError::Cancelled)?;
                if unfiltered && pos != 0 {
                    return Err(super::AppError::Cancelled);
                }
                pos + 1
            }
            None => 0,
        };
        let mut selected = headers.into_iter().skip(start).filter(|record| {
            if let HistoryQuery::Device { id, name } = &read.query {
                return record.is_across_devices && (
                    (!id.is_empty() && record.source_device_id.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(id)))
                    || record.source_device_name.as_ref() == Some(name)
                );
            }
            filter == HistoryFilter::All || filter.matches_header(record)
        });
        if search.is_empty() {
            let mut records: Vec<_> = selected.by_ref().take(read.limit).collect();
            let mut has_more = selected.next().is_some();
            runtime.fill_clipboard_content(&mut records)?;
            let mut items = Vec::with_capacity(records.len());
            let mut total_bytes = 0usize;
            for item in records.into_iter().map(ClipboardItemView::from_record) {
                let item_bytes = clipboard_item_json_bytes(&item);
                if !items.is_empty()
                    && total_bytes.saturating_add(item_bytes) > HISTORY_PAGE_BYTE_BUDGET
                {
                    has_more = true;
                    break;
                }
                total_bytes = total_bytes.saturating_add(item_bytes);
                items.push(item);
            }
            page.history = items.into();
            page.history_more = has_more;
        } else {
            let search = search.to_lowercase();
            let headers: Vec<_> = selected.collect();
            let ids: Vec<_> = headers.iter().map(|record| record.id).collect();
            let candidates = runtime.clipboard_search_candidates(&ids, &search)?;
            let mut possible = headers.into_iter().filter(|record| {
                candidates.ids.contains(&record.id) || ClipboardItemView::matches_source(record, &search)
            }).peekable();
            // 每条正文可能达到 4 MiB。小批量复核，续页探测最多再读一条命中记录，并按累计正文预算分页。
            let mut total_bytes = 0usize;
            while possible.peek().is_some() {
                let batch = (read.limit - page.history.len()).saturating_add(1).min(8);
                let mut records: Vec<_> = possible.by_ref().take(batch).collect();
                runtime.fill_clipboard_search_results(&candidates, &mut records)?;
                #[cfg(test)]
                self.0.search_bodies.fetch_add(records.len(), std::sync::atomic::Ordering::Relaxed);
                for item in records.into_iter().map(ClipboardItemView::from_record) {
                    if item.matches_search(&search) {
                        let item_bytes = clipboard_item_json_bytes(&item);
                        if page.history.len() == read.limit
                            || (!page.history.is_empty()
                                && total_bytes.saturating_add(item_bytes) > HISTORY_PAGE_BYTE_BUDGET)
                        {
                            page.history_more = true;
                            return Ok(page);
                        }
                        total_bytes = total_bytes.saturating_add(item_bytes);
                        page.history.push(item);
                    }
                }
            }
        }
        Ok(page)
    }

    /// 写入本机剪贴板并抑制监听回环。
    pub(crate) async fn write_text(&self, text: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::ClipboardWriteText { text }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| Ok(rt.write_clipboard_text(&text)?))
            .await
    }

    pub(crate) async fn copy_item(&self, item: ClipboardItemView) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::ClipboardCopyItem { item }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        if item.is_image() {
            self.0
                .run(move |rt| Ok(rt.copy_clipboard_history_image(&item.content)?))
                .await
        } else if item.is_file() {
            self.0
                .run(move |rt| {
                    rt.copy_clipboard_history_file(&item.content)?;
                    Ok(())
                })
                .await
        } else {
            self.write_text(item.content).await
        }
    }

    pub(crate) async fn toggle_favorite(&self, id: i64) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::ClipboardToggleFavorite { id }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                rt.toggle_clipboard_favorite(id)?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn delete_record(&self, id: i64) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::ClipboardDeleteRecord { id }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| Ok(rt.delete_clipboard_history_record(id)?))
            .await
    }

    pub(crate) async fn clear_history(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::ClipboardClearHistory).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(|rt| {
                rt.clear_clipboard_history()?;
                Ok(())
            })
            .await
    }
}
