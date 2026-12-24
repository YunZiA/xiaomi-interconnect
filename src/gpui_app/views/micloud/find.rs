//! 查找设备以整块主工作区为地图视口，设备选择与远程操作叠放在地图左上角。

use gpui::{div, prelude::*, px, Context, Entity, Render, Window};

use self::location::map_selection;
use super::render_cloud_error_banner;
use crate::gpui_app::components::{
    map_panel, TileMap, TileMapEvent, MAP_DEVICE_LIST_WIDTH, MAP_EDGE_PX, RADIUS_PANEL,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;

mod actions;
mod location;
mod panel;

pub(crate) struct CloudFindView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    selected_cloud_find_fid: Option<String>,
    panel_collapsed: bool,
    find_tile_map: Entity<TileMap>,
}

impl_page_services!(CloudFindView);

impl CloudFindView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let snapshot = services.cloud_snapshot(cx);
        let (markers, selected_cloud_find_fid) = map_selection(&snapshot.find_devices, None);
        let selected = selected_cloud_find_fid.clone();
        let cache = services.client.cloud().map_tile_cache();
        let find_tile_map = cx.new(move |cx| {
            let mut map = TileMap::new(cache, cx);
            if selected.is_some() {
                map.set_markers(markers, selected, true, cx);
            }
            map
        });
        cx.subscribe(&find_tile_map, |this, _, event: &TileMapEvent, cx| {
            let TileMapEvent::MarkerSelected(fid) = event;
            this.selected_cloud_find_fid = Some(fid.clone());
            this.panel_collapsed = false;
            cx.notify();
        })
        .detach();
        let account_generation = services.cloud.read(cx).account_generation();
        cx.observe(&services.cloud, |this, cloud, cx| {
            let generation = cloud.read(cx).account_generation();
            if this.account_generation != generation {
                this.account_generation = generation;
                this.selected_cloud_find_fid = None;
                this.panel_collapsed = false;
                this.confirm.clear();
            }
            this.sync_find_map_markers(false, cx);
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            account_generation,
            selected_cloud_find_fid,
            panel_collapsed: false,
            find_tile_map,
        }
    }

    /// 将工作台当前云端设备定位列表与选中状态同步到交互式瓦片地图组件。
    pub(crate) fn sync_find_map_markers(&mut self, focus_selected: bool, cx: &mut Context<Self>) {
        let (markers, selected_id) = map_selection(
            &self.cloud_snapshot(cx).find_devices,
            self.selected_cloud_find_fid.as_deref(),
        );
        if selected_id.is_none() {
            self.panel_collapsed = false;
        }
        self.selected_cloud_find_fid = selected_id.clone();
        self.find_tile_map.update(cx, |map, cx| {
            map.set_markers(markers, selected_id, focus_selected, cx);
        });
    }

    /// 选中查找设备并在地图上自动居中聚焦到该设备最新定位。
    pub(crate) fn select_cloud_find_device(&mut self, fid: String, cx: &mut Context<Self>) {
        self.selected_cloud_find_fid = Some(fid);
        self.sync_find_map_markers(true, cx);
        cx.notify();
    }
}

impl WorkspacePage for CloudFindView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        if self.cloud_snapshot(cx).synced_at_ms == 0 {
            self.sync_cloud_all(cx);
        }
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.sync_cloud_all(cx);
    }
}

impl Render for CloudFindView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        let layout = PageLayout::new(window.bounds().size.width.into());
        let snapshot = self.cloud_snapshot(cx);
        let devices = &snapshot.find_devices;
        let selected = devices
            .iter()
            .find(|dev| Some(&dev.fid) == self.selected_cloud_find_fid.as_ref());

        let panel = map_panel("find-panel", palette)
            .debug_selector(|| "find-panel".into())
            .absolute()
            .top(px(MAP_EDGE_PX))
            .left(px(MAP_EDGE_PX))
            .w(px(MAP_DEVICE_LIST_WIDTH))
            .rounded(px(RADIUS_PANEL))
            .child(self.panel_header(devices.len(), layout, palette, cx))
            .when_some(
                render_cloud_error_banner(&self.services, "find-err", palette, cx),
                |panel, banner| panel.child(div().px_2().pb_2().child(banner)),
            )
            .when_some(selected.filter(|_| !self.panel_collapsed), |panel, dev| {
                panel
                    .when(devices.len() > 1, |panel| {
                        panel.child(self.device_list(devices, palette, cx))
                    })
                    .child(self.device_actions(dev, palette, cx))
            });

        PageLayout::body()
            .size_full()
            .child(self.find_tile_map.clone())
            .child(panel)
    }
}
