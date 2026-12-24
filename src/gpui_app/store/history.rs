//! 历史页的查询、续读和失效。查询变化取消旧页，后台变更只恢复当前页面已展开的范围。

use super::{RuntimeStore, ViewServices};
use crate::application_api::{
    events::Domain, HistoryQuery, HistoryRead, Update, HISTORY_PAGE_SIZE,
};
use gpui::Context;
use std::sync::Arc;

impl ViewServices {
    pub(crate) fn query_history<T: 'static>(
        &self,
        domain: Domain,
        query: HistoryQuery,
        cx: &mut Context<T>,
    ) {
        self.runtime.update(cx, |store, cx| {
            let state = &mut store.domains[domain as usize];
            if state.query == query {
                return;
            }
            state.invalidate();
            state.query = query;
            let snapshot = Arc::make_mut(&mut store.snapshot);
            match domain {
                Domain::Clipboard => {
                    snapshot.history = Vec::new().into();
                    snapshot.history_more = false;
                }
                Domain::Notification => {
                    snapshot.notifications = Vec::new().into();
                    snapshot.notifications_more = false;
                }
                _ => unreachable!("只能切换历史业务的查询"),
            }
            state.refresh.notify_one();
            cx.emit(domain);
        });
    }

    pub(crate) fn load_more<T: 'static>(&self, domain: Domain, cx: &mut Context<T>) {
        self.runtime.update(cx, |store, _| {
            let state = &mut store.domains[domain as usize];
            if state.append_after.is_some() || state.readable_revision().is_none() {
                return;
            }
            let snapshot = &store.snapshot;
            let last = match domain {
                Domain::Clipboard if snapshot.history_more => snapshot.history.last().map(|r| r.id),
                Domain::Notification if snapshot.notifications_more => snapshot.notifications.last().map(|r| r.id),
                _ => None,
            };
            if let Some(id) = last {
                state.append_after = Some(id);
                state.refresh.notify_one();
            }
        });
    }
}

impl RuntimeStore {
    pub(super) fn history_read(&self, domain: Domain, unchanged: bool) -> HistoryRead {
        let state = &self.domains[domain as usize];
        let loaded = match domain {
            Domain::Clipboard => self.snapshot.history.len(),
            Domain::Notification => self.snapshot.notifications.len(),
            _ => 0,
        };
        let after = state.append_after.filter(|_| unchanged);
        let page_size = match state.query {
            HistoryQuery::Hidden => 0,
            HistoryQuery::Device { .. } => 8,
            _ => HISTORY_PAGE_SIZE,
        };
        // 收藏、同步等变化会使游标失效，重读时保留已滚动到的范围。
        let limit = if after.is_none() && page_size > 0 {
            loaded.max(page_size)
        } else {
            page_size
        };
        HistoryRead {
            query: state.query.clone(),
            after,
            offset: if after.is_some() { loaded } else { 0 },
            limit,
        }
    }

    pub(super) fn append_history(&mut self, update: Update, cx: &mut Context<Self>) {
        let domain = update.domain();
        let snapshot = Arc::make_mut(&mut self.snapshot);
        match update {
            Update::Clipboard(mut page) => {
                snapshot.history.append(&mut page.history);
                snapshot.history_more = page.history_more;
            }
            Update::Notification(mut page) => {
                snapshot.notifications.append(&mut page.notifications);
                snapshot.notifications_more = page.notifications_more;
                snapshot.notification_sources = page.notification_sources;
            }
            _ => unreachable!("非历史业务不能续页"),
        }
        cx.emit(domain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_api::HistoryFilter;
    use crate::gpui_app::store::test_support::TestBackend;
    use gpui::{AppContext, TestAppContext};

    fn clipboard(search: &str, ascending: bool) -> HistoryQuery {
        HistoryQuery::Clipboard {
            filter: HistoryFilter::All,
            search: search.into(),
            ascending,
        }
    }

    #[gpui::test]
    fn startup_subscribes_before_background_reads_and_leaves_history_bodies_unloaded(cx: &mut TestAppContext) {
        let backend = TestBackend::with_histories(true);
        backend.progress("earlier", 21);
        let owner = cx.new(|cx| {
            let services = ViewServices::new(backend.client.clone(), cx);
            for domain in Domain::ALL {
                assert_eq!(backend.read_count(domain), 0);
            }
            backend.progress("later", 42);
            services
        });
        cx.run_until_parked();
        owner.read_with(cx, |services, cx| {
            let snapshot = services.snapshot(cx);
            assert_eq!(snapshot.transfers.len(), 2);
            assert!(snapshot.history.is_empty());
            assert!(snapshot.notifications.is_empty());
            assert_eq!(snapshot.notification_sources.len(), 100);
        });
    }

    #[gpui::test]
    fn clipboard_loads_once_per_page_and_searches_beyond_the_first_page(cx: &mut TestAppContext) {
        for persistent in [true, false] {
            let backend = TestBackend::with_histories(persistent);
            let owner = cx.new(|cx| ViewServices::new(backend.client.clone(), cx));
            owner.update(cx, |services, cx| {
                services.query_history(Domain::Clipboard, clipboard("", false), cx);
            });
            cx.run_until_parked();
            let first = owner.read_with(cx, |services, cx| services.snapshot(cx));
            assert_eq!(first.history.len(), 64);
            assert_eq!(first.history[0].content, "sample-128");
            assert!(first.history_more);
            let reads = backend.read_count(Domain::Clipboard);
            owner.update(cx, |services, cx| {
                for _ in 0..10 {
                    services.load_more(Domain::Clipboard, cx);
                }
            });
            cx.run_until_parked();
            assert_eq!(backend.read_count(Domain::Clipboard), reads + 1);
            assert_eq!(first.history.len(), 64);
            owner.update(cx, |services, cx| {
                let all = services.snapshot(cx);
                assert_eq!(all.history.len(), 128);
                assert!(!all.history_more);
                for (i, item) in all.history.iter().enumerate() {
                    assert_eq!(item.content, format!("sample-{:03}", 128 - i));
                }
                services.query_history(Domain::Clipboard, clipboard("", true), cx);
            });
            cx.run_until_parked();
            owner.update(cx, |services, cx| {
                assert_eq!(services.snapshot(cx).history[0].content, "sample-001");
                services.load_more(Domain::Clipboard, cx);
                services.query_history(Domain::Clipboard, clipboard("SAMPLE-003", false), cx);
            });
            cx.run_until_parked();
            owner.update(cx, |services, cx| {
                let snapshot = services.snapshot(cx);
                assert_eq!(snapshot.history.len(), 1);
                assert_eq!(snapshot.history[0].content, "sample-003");
                services.query_history(Domain::Clipboard, HistoryQuery::Clipboard {
                    filter: HistoryFilter::Favorites, search: String::new(), ascending: false,
                }, cx);
            });
            cx.run_until_parked();
            owner.update(cx, |services, cx| {
                let snapshot = services.snapshot(cx);
                assert_eq!(snapshot.history.len(), 1);
                assert_eq!(snapshot.history[0].content, "sample-001");
                assert!(snapshot.history[0].is_favorite);
                services.query_history(Domain::Clipboard, HistoryQuery::Device {
                    id: "fixture-a".into(), name: "示例设备".into(),
                }, cx);
            });
            cx.run_until_parked();
            owner.read_with(cx, |services, cx| {
                let snapshot = services.snapshot(cx);
                assert_eq!(snapshot.history.len(), 8);
                assert!(snapshot.history_more);
                assert_eq!(snapshot.history[0].content, "sample-010");
            });
        }
    }

    #[gpui::test]
    fn leaving_pages_releases_bodies_but_keeps_sidebar_count(cx: &mut TestAppContext) {
        use crate::gpui_app::views::{
            clipboard::ClipboardView, notifications_view::NotificationsView, page::WorkspacePage,
        };
        let backend = TestBackend::with_histories(true);
        let owner = cx.new(|cx| ViewServices::new(backend.client.clone(), cx));
        let services = owner.read_with(cx, |services, _| services.clone());
        let clipboard = cx.new(|cx| ClipboardView::new(services.clone(), cx));
        let notifications = cx.new(|cx| NotificationsView::new(services.clone(), cx));
        clipboard.update(cx, |page, cx| page.on_activate(cx));
        cx.run_until_parked();
        clipboard.update(cx, |page, cx| {
            assert_eq!(services.snapshot(cx).history.len(), HISTORY_PAGE_SIZE);
            page.on_deactivate(cx);
        });
        notifications.update(cx, |page, cx| page.on_activate(cx));
        cx.run_until_parked();
        notifications.update(cx, |page, cx| {
            assert!(services.snapshot(cx).history.is_empty());
            assert_eq!(services.snapshot(cx).notifications.len(), HISTORY_PAGE_SIZE);
            page.on_deactivate(cx);
        });
        backend.insert_clip(129);
        cx.run_until_parked();
        owner.read_with(cx, |services, cx| {
            let snapshot = services.snapshot(cx);
            assert!(snapshot.history.is_empty() && snapshot.notifications.is_empty());
            assert_eq!(snapshot.notification_sources.len(), 100);
        });
    }

    #[gpui::test]
    fn insertion_between_page_requests_invalidates_the_previous_cursor(cx: &mut TestAppContext) {
        let backend = TestBackend::with_histories(true);
        let owner = cx.new(|cx| ViewServices::new(backend.client.clone(), cx));
        owner.update(cx, |services, cx| services.query_history(Domain::Clipboard, clipboard("", false), cx));
        cx.run_until_parked();
        owner.update(cx, |services, cx| {
            services.load_more(Domain::Clipboard, cx);
            backend.insert_clip(129);
        });
        cx.run_until_parked();
        owner.read_with(cx, |services, cx| {
            let snapshot = services.snapshot(cx);
            assert_eq!(snapshot.history.len(), 64);
            assert_eq!(snapshot.history[0].content, "sample-129");
            assert_eq!(snapshot.history[63].content, "sample-066");
        });
    }

    #[gpui::test]
    fn notification_scope_and_search_include_unloaded_rows(cx: &mut TestAppContext) {
        let backend = TestBackend::with_histories(true);
        let owner = cx.new(|cx| ViewServices::new(backend.client.clone(), cx));
        owner.update(cx, |services, cx| services.query_history(Domain::Notification,
            HistoryQuery::Notifications { ids: None, search: String::new() }, cx));
        cx.run_until_parked();
        owner.update(cx, |services, cx| {
            let snapshot = services.snapshot(cx);
            assert_eq!(snapshot.notifications.len(), 64);
            assert!(snapshot.notifications_more);
            let ids = snapshot.notification_sources.iter().filter(|n| n.peer_id == "fixture-a").map(|n| n.id).collect();
            services.query_history(Domain::Notification,
                HistoryQuery::Notifications { ids: Some(Arc::new(ids)), search: String::new() }, cx);
        });
        cx.run_until_parked();
        owner.update(cx, |services, cx| services.load_more(Domain::Notification, cx));
        cx.run_until_parked();
        owner.update(cx, |services, cx| {
            let snapshot = services.snapshot(cx);
            assert_eq!(snapshot.notifications.len(), 70);
            assert_eq!(snapshot.notifications[69].id, 1);
            assert!(!snapshot.notifications_more);
            services.query_history(Domain::Notification,
                HistoryQuery::Notifications { ids: None, search: "MESSAGE-002".into() }, cx);
        });
        cx.run_until_parked();
        owner.read_with(cx, |services, cx| {
            assert_eq!(services.snapshot(cx).notifications.len(), 1);
            assert_eq!(services.snapshot(cx).notifications[0].id, 2);
        });
    }
}
