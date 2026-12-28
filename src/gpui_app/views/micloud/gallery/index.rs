//! 相册只缓存顺序、分组和封面下标。列表与灯箱在同一快照内使用同一筛选顺序。

use super::{CloudGalleryTab, CloudGalleryView};
use crate::application_api::{CloudMediaView, CloudSnapshot};
use chrono::{Local, TimeZone};
use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Weak},
};

pub(super) struct TimelineRow {
    pub items: Range<usize>,
    /// 每个日期组的第一行携带该组的总数，其余行不绘制标题。
    pub group_count: Option<usize>,
}

#[derive(Default)]
pub(super) struct GalleryIndex {
    snapshot: Weak<CloudSnapshot>,
    tab: CloudGalleryTab,
    album: Option<String>,
    pub album_name: Option<String>,
    pub covers: HashMap<String, usize>,
    pub order: Vec<usize>,
    positions: HashMap<String, usize>,
    groups: Vec<Range<usize>>,
    pub rows: Vec<TimelineRow>,
    layout: Option<(usize, f32)>,
    #[cfg(test)]
    pub builds: usize,
}

impl CloudGalleryView {
    pub(super) fn refresh_index(&mut self, snapshot: &Arc<CloudSnapshot>) {
        let tab = self.gallery_subtab;
        let album = self.selected_album_id.as_deref();
        // 弱引用不强留整份云数据。CloudStore 的 Arc::make_mut 会解除旧弱引用。
        if self.index.snapshot.ptr_eq(&Arc::downgrade(snapshot))
            && self.index.tab == tab
            && self.index.album.as_deref() == album
        {
            return;
        }
        let mut index = GalleryIndex {
            snapshot: Arc::downgrade(snapshot),
            tab,
            album: self.selected_album_id.clone(),
            album_name: album.and_then(|id| {
                snapshot
                    .albums
                    .iter()
                    .find(|a| a.album_id == id)
                    .map(|a| a.name.clone())
            }),
            #[cfg(test)]
            builds: self.index.builds + 1,
            ..Default::default()
        };
        match tab {
            CloudGalleryTab::Albums if album.is_none() => {
                for (i, media) in snapshot.medias.iter().enumerate() {
                    if media.local_thumb_path.is_none() && snapshot.authorization_id.is_none() {
                        continue;
                    }
                    if media.group_id != "100" && !index.covers.contains_key(&media.group_id) {
                        index.covers.insert(media.group_id.clone(), i);
                    }
                    if media.media_type == "video" && !index.covers.contains_key("100") {
                        index.covers.insert("100".into(), i);
                    }
                }
            }
            CloudGalleryTab::Transfers => {}
            _ => index.collect_media(snapshot),
        }
        self.index = index;
    }
}

impl GalleryIndex {
    fn collect_media(&mut self, snapshot: &CloudSnapshot) {
        let deleted = self.tab == CloudGalleryTab::Trash;
        let source = if deleted {
            &snapshot.deleted_medias
        } else {
            &snapshot.medias
        };
        let mut previous_day = None;
        for (i, media) in source.iter().enumerate() {
            if !deleted {
                let visible = match self.album.as_deref() {
                    Some("100") => media.media_type == "video",
                    Some(album) => media.group_id == album,
                    None => true,
                };
                if !visible || (self.tab == CloudGalleryTab::Videos && media.media_type != "video")
                {
                    continue;
                }
                let day = if media.date_taken > 0 {
                    Local
                        .timestamp_millis_opt(media.date_taken)
                        .single()
                        .map(|d| d.date_naive())
                } else {
                    None
                };
                let pos = self.order.len();
                if let Some(group) = self.groups.last_mut().filter(|_| day == previous_day) {
                    group.end += 1;
                } else {
                    self.groups.push(pos..pos + 1);
                    previous_day = day;
                }
            }
            self.positions
                .insert(media.file_id.clone(), self.order.len());
            self.order.push(i);
        }
    }

    /// 仅列数变化时重排下标。列数不变的缩放仅需更新行高。
    pub(super) fn reflow(&mut self, columns: usize, tile: f32) -> bool {
        if self.layout == Some((columns, tile)) {
            return false;
        }
        if self.layout.is_none_or(|(old, _)| old != columns) {
            self.rows.clear();
            for group in &self.groups {
                for start in group.clone().step_by(columns) {
                    self.rows.push(TimelineRow {
                        items: start..(start + columns).min(group.end),
                        group_count: (start == group.start).then_some(group.len()),
                    });
                }
            }
        }
        self.layout = Some((columns, tile));
        true
    }

    pub(super) fn media<'a>(
        &self,
        snapshot: &'a CloudSnapshot,
        id: &str,
        delta: isize,
    ) -> Option<&'a CloudMediaView> {
        let pos = self.positions.get(id)?.checked_add_signed(delta)?;
        let i = *self.order.get(pos)?;
        if self.tab == CloudGalleryTab::Trash {
            snapshot.deleted_medias.get(i)
        } else {
            snapshot.medias.get(i)
        }
    }
}
