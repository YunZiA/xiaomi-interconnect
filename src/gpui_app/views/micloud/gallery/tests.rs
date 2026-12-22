use super::*;
use crate::application_api::{AppSnapshot, CloudMediaView};
use crate::gpui_app::store::test_support::TestBackend;
use gpui::TestAppContext;

#[gpui::test]
fn gallery_reuses_index_and_builds_only_visible_grid_rows(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| {
        let services =
            ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
        services.update_cloud(cx, false, |snapshot| {
            snapshot.synced_at_ms = 1;
            snapshot.medias = (0..1000)
                .map(|i| CloudMediaView {
                    file_id: format!("example-{i}"),
                    media_type: if i % 2 == 0 { "image" } else { "video" }.into(),
                    group_id: format!("album-{}", i % 100),
                    date_taken: if i < 7 { 172_800_000 } else { 0 },
                    ..Default::default()
                })
                .collect();
            snapshot.albums.resize_with(100, Default::default);
            for (i, album) in snapshot.albums.iter_mut().enumerate() {
                album.album_id = format!("album-{i}");
                album.name = format!("示例相册 {i}");
            }
            snapshot.deleted_medias = snapshot.medias[..100].to_vec();
        });
        CloudGalleryView::new(services, cx)
    });
    cx.simulate_resize(gpui::size(px(1000.), px(600.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("gal-tile-0").is_some());
    assert!(cx.debug_bounds("gal-tile-999").is_none());
    view.update(cx, |view, cx| {
        assert_eq!(view.index.rows[0].group_count, Some(7));
        assert_eq!(view.index.rows[1].group_count, None);
        assert_eq!(view.index.rows[2].group_count, Some(993));
        assert!(view.timeline.state.max_offset_for_scrollbar().y > px(20_000.));
        view.tiles_built.set(0);
        view.timeline.state.scroll_to_end();
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("gal-tile-999").is_some());
    view.read_with(cx, |view, _| {
        assert!((1..100).contains(&view.tiles_built.get()));
        assert_eq!(view.index.builds, 1);
    });
    cx.simulate_resize(gpui::size(px(1400.), px(600.)));
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        assert_eq!(view.index.builds, 1);
        assert_eq!(view.index.rows[0].items, 0..6);
        assert!(view.timeline.state.max_offset_for_scrollbar().y > px(20_000.));
        view.services.update_cloud(cx, false, |snapshot| {
            snapshot.medias.swap(0, 1);
        });
    });
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        assert_eq!(view.index.builds, 2);
        let snapshot = view.cloud_snapshot(cx);
        assert_eq!(
            view.index.media(&snapshot, "example-1", 1).unwrap().file_id,
            "example-0"
        );
        for tab in [CloudGalleryTab::Videos, CloudGalleryTab::Photos] {
            view.gallery_subtab = tab;
            view.selected_album_id = (tab == CloudGalleryTab::Photos).then(|| "100".into());
            view.refresh_index(&snapshot);
            assert_eq!(view.index.order.len(), 500);
            assert_eq!(
                view.index.media(&snapshot, "example-1", 1).unwrap().file_id,
                "example-3"
            );
        }
        view.selected_album_id = Some("album-2".into());
        view.refresh_index(&snapshot);
        assert_eq!(view.index.order.len(), 10);
        assert_eq!(
            view.index
                .media(&snapshot, "example-102", -1)
                .unwrap()
                .file_id,
            "example-2"
        );
        view.selected_album_id = None;
        view.gallery_subtab = CloudGalleryTab::Albums;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("gal-album-0").is_some());
    assert!(cx.debug_bounds("gal-album-99").is_none());
    view.update(cx, |view, cx| {
        view.gallery_subtab = CloudGalleryTab::Trash;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("gal-trash-0").is_some());
    assert!(cx.debug_bounds("gal-trash-99").is_none());
    view.read_with(cx, |view, cx| {
        let snapshot = view.cloud_snapshot(cx);
        assert_eq!(
            view.index
                .media(&snapshot, "example-1", -1)
                .unwrap()
                .file_id,
            "example-0"
        );
    });
}
