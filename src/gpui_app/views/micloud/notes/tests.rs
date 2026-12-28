//! 在工作台支持的窗口尺寸下验证有内容的双栏布局、格式编辑和只读边界。

use super::*;
use crate::application_api::AppSnapshot;
use crate::gpui_app::store::test_support::TestBackend;
use crate::gpui_app::text_input::bind_text_input_keys;
use gpui::{size, TestAppContext};

fn sample_view(backend: &TestBackend, cx: &mut Context<CloudNotesView>) -> CloudNotesView {
    let services = ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
    let note = CloudNoteView {
        sync_id: "example-note".into(),
        subject: "示例标题".into(),
        content: "日程🍎".into(),
        modify_date: 1,
        ..Default::default()
    };
    services.update_cloud(cx, false, |snapshot| {
        snapshot.notes.push(note.clone());
        snapshot.note_folders.resize_with(1, Default::default);
        snapshot.note_folders[0].sync_id = "example-folder".into();
        snapshot.note_folders[0].name = "示例文件夹".repeat(20);
    });
    let mut page = CloudNotesView::new(services, cx);
    page.selected_note_id = Some(note.sync_id.clone());
    page.set_note_inputs_programmatically(note.subject.clone(), note.content.clone(), false, cx);
    page.note_editor_base = Some(note);
    page
}

#[gpui::test]
fn revoked_authorization_removes_the_document_and_invalidates_outstanding_loads(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    cx.run_until_parked();
    let old_generation = page.update(cx, |page, cx| {
        let old = page.note_load_generation;
        page.active = true;
        page.update_cloud(cx, false, |snapshot| snapshot.lock_content());
        assert!(!page.editor_available(cx));
        old
    });
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        assert_ne!(page.note_load_generation, old_generation);
        assert!(page.selected_note_id.is_none());
        assert!(page.note_editor_base.is_none());
        assert!(page.note_title_input.read(cx).text().is_empty());
        assert!(page.note_body_input.read(cx).note_content().is_empty());
        assert!(!page.auto_save_pending && !page.note_saving);
    });
    assert!(cx.debug_bounds("note-body").is_none());
    assert!(cx.debug_bounds("note-create-circle-btn").is_none());
}

#[gpui::test]
fn draft_and_local_image_only_return_after_same_account_authorization(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    page.update(cx, |page, cx| {
        page.update_cloud(cx, false, |snapshot| {
            snapshot.e2ee_enabled = true;
            snapshot.authorization_id = Some(1);
        });
    });
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| {
        page.select_cloud_note(Some("__new__".into()), cx);
        page.note_title_input
            .update(cx, |input, cx| input.set_text("本地草稿", cx));
        page.note_body_input.update(cx, |input, cx| {
            let image =
                gpui::RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(2, 2))]);
            input.insert_image([1u8, 2, 3].into(), std::sync::Arc::new(image), window, cx);
        });
        assert!(page.is_dirty(cx));
        page.note_saving = true;
        page.auto_save_pending = true;
        page.update_cloud(cx, false, |snapshot| snapshot.lock_content());
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        assert!(!page.note_saving && !page.auto_save_pending);
        assert!(page.note_body_input.read(cx).pending_images().is_empty());
        assert!(page.note_title_input.read(cx).text().is_empty());
        page.update_cloud(cx, false, |snapshot| *snapshot = Default::default());
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        assert!(page.selected_note_id.is_none());
        page.update_cloud(cx, false, |snapshot| {
            snapshot.e2ee_enabled = true;
            snapshot.authorization_id = Some(2);
        });
    });
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        assert_eq!(page.selected_note_id.as_deref(), Some("__new__"));
        assert_eq!(page.note_title_input.read(cx).text(), "本地草稿");
        assert_eq!(page.note_body_input.read(cx).pending_images().len(), 1);
        assert!(page.is_dirty(cx));
        assert!(!page.note_saving && !page.auto_save_pending);
    });
}

#[gpui::test]
fn changed_remote_version_restores_a_private_copy_and_logout_drops_it(cx: &mut TestAppContext) {
    use crate::application_api::events::Domain;
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    let mut note = page.update(cx, |page, cx| {
        let base = page.note_editor_base.as_mut().unwrap();
        base.sync_tag = "first".into();
        let note = base.clone();
        page.note_body_input
            .update(cx, |input, cx| input.set_text("本地修改", cx));
        page.update_cloud(cx, false, |snapshot| snapshot.lock_content());
        note
    });
    cx.run_until_parked();
    note.sync_tag = "second".into();
    page.update(cx, |page, cx| {
        page.update_cloud(cx, false, |snapshot| {
            snapshot.sync_errors = Default::default();
            snapshot.authorization_id = Some(2);
            snapshot.notes.push(note);
        });
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        assert!(page.recovered_copy);
        assert_eq!(page.selected_note_id.as_deref(), Some("__new__"));
        assert!(page.note_editor_base.is_none());
        assert_eq!(page.note_body_input.read(cx).text(), "本地修改");
        assert_ne!(page.cloud_snapshot(cx).notes[0].content, "本地修改");
        page.on_deactivate(cx);
        assert!(!page.auto_save_pending && !page.note_saving);
        page.update_cloud(cx, false, |snapshot| snapshot.lock_content());
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        page.update_snapshot(Domain::Account, cx, |snapshot| {
            snapshot.logged_in = true;
            snapshot.account_user_id = "fixture-other".into();
        });
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        page.update_cloud(cx, false, |snapshot| {
            snapshot.e2ee_enabled = true;
            snapshot.authorization_id = Some(3);
        });
    });
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        assert!(page.selected_note_id.is_none());
        assert!(page.note_body_input.read(cx).text().is_empty());
    });
}

#[gpui::test]
fn controls_leave_space_for_text_and_window_buttons(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for size in [minimum, initial, size(px(1180.0), px(740.0))] {
        cx.simulate_resize(size);
        cx.run_until_parked();
        let list = cx.debug_bounds("editor-list").unwrap();
        let row = cx.debug_bounds("note-row-0").unwrap();
        let search = cx.debug_bounds("page-search").unwrap();
        let plus = cx.debug_bounds("note-create-circle-btn").unwrap();
        let divider = cx.debug_bounds("editor-divider").unwrap();
        let formats = cx.debug_bounds("note-formats").unwrap();
        let actions = cx.debug_bounds("page-actions").unwrap();
        let title = cx.debug_bounds("note-title").unwrap();
        let meta = cx.debug_bounds("note-meta").unwrap();
        let body = cx.debug_bounds("note-body").unwrap();
        assert_eq!(row.left(), search.left());
        assert_eq!(row.right(), plus.right());
        assert_eq!(row.right(), list.right());
        assert!(row.top() > search.bottom() && row.right() < divider.left());
        assert!(divider.right() < formats.left());
        assert!(formats.right() <= actions.left() || formats.top() >= actions.bottom());
        assert!(actions.right() <= cx.debug_bounds("page-tools").unwrap().right());
        assert!(formats.bottom() < title.top() && title.bottom() < meta.top());
        assert_eq!(title.left(), body.left());
        assert!(meta.bottom() < body.top());
    }
    page.update(cx, |page, cx| {
        page.selected_note_folder_id = Some("example-folder".into());
        cx.notify();
    });
    cx.simulate_resize(minimum);
    cx.run_until_parked();
    let scope = cx.debug_bounds("page-scope").unwrap();
    let switch = cx.debug_bounds("editor-switch-page").unwrap();
    assert!(scope.right() <= switch.left());
}

#[gpui::test]
fn formatting_uses_the_body_selection_and_undo_restores_clean_state(cx: &mut TestAppContext) {
    cx.update(bind_text_input_keys);
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let body = cx.debug_bounds("note-body").unwrap();
    cx.simulate_click(body.center(), Default::default());
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    });
    let bold = cx.debug_bounds("note-bold").unwrap();
    cx.simulate_click(bold.center(), Default::default());
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        let input = page.note_body_input.read(cx);
        assert_eq!(input.text(), "日程🍎");
        assert!(input.format_active(crate::note_document::Format::Bold));
        assert!(input.note_content().contains("<b>日程🍎</b>"));
        assert!(page.is_dirty(cx));
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-z"
    } else {
        "ctrl-z"
    });
    page.update(cx, |page, cx| {
        assert!(!page.is_dirty(cx));
        page.note_editor_base = None;
        page.set_note_inputs_programmatically("标题".into(), "只读".into(), true, cx);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_click(bold.center(), Default::default());
    page.update(cx, |page, cx| {
        assert_eq!(page.note_body_input.read(cx).text(), "只读");
        page.note_trash_mode = true;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("note-formats").is_none());
}

#[gpui::test]
fn an_empty_heading_does_not_trap_the_user_in_a_new_note(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    page.update_in(cx, |page, window, cx| {
        page.new_note(window, cx);
        page.note_body_input.update(cx, |input, cx| {
            input.apply_format(crate::note_document::Format::Heading(1), window, cx);
        });
        assert!(!page.is_dirty(cx));
        assert!(page.flush_dirty_note_if_needed(cx));
    });
}

#[gpui::test]
fn toolbar_formats_the_next_input_and_task_box_is_interactive(cx: &mut TestAppContext) {
    use crate::note_document::{decode, Format, Kind};
    cx.update(bind_text_input_keys);
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    for id in ["note-bold", "note-italic", "note-underline"] {
        let b = cx.debug_bounds(id).unwrap();
        cx.simulate_click(b.center(), Default::default());
        cx.run_until_parked();
    }
    for id in ["note-highlight", "note-strike"] {
        let more = cx.debug_bounds("note-more-formats").unwrap();
        cx.simulate_click(more.center(), Default::default());
        cx.run_until_parked();
        let b = cx.debug_bounds(id).unwrap();
        cx.simulate_click(b.center(), Default::default());
        cx.run_until_parked();
    }
    page.read_with(cx, |page, cx| assert!(!page.is_dirty(cx)));
    cx.simulate_input("上午");
    page.read_with(cx, |page, cx| {
        let body = page.note_body_input.read(cx);
        assert_eq!(body.text(), "日程🍎上午");
        let (text, styles) = decode(&body.note_content());
        for format in [
            Format::Highlight,
            Format::Bold,
            Format::Italic,
            Format::Underline,
            Format::Strike,
        ] {
            assert!(styles.active(&text, &("日程🍎".len()..text.len()), None, format));
            assert!(!styles.active(&text, &(0..3), None, format));
        }
    });
    let task = cx.debug_bounds("note-task").unwrap();
    cx.simulate_click(task.center(), Default::default());
    cx.run_until_parked();
    let body = cx.debug_bounds("note-body").unwrap();
    cx.simulate_click(
        body.origin + gpui::point(px(10.), px(15.)),
        Default::default(),
    );
    page.read_with(cx, |page, cx| {
        let (_, styles) = decode(&page.note_body_input.read(cx).note_content());
        assert_eq!(styles.paragraphs[0].kind, Kind::Task(true));
    });
    cx.simulate_keystrokes("end enter");
    page.read_with(cx, |page, cx| {
        let (_, styles) = decode(&page.note_body_input.read(cx).note_content());
        assert_eq!(styles.paragraphs[1].kind, Kind::Task(false));
    });
    cx.simulate_keystrokes("enter");
    page.read_with(cx, |page, cx| {
        let (_, styles) = decode(&page.note_body_input.read(cx).note_content());
        assert_eq!(styles.paragraphs[1].kind, Kind::Text);
    });
}

#[gpui::test]
fn rule_and_image_insertion_are_undoable_and_local_until_save(cx: &mut TestAppContext) {
    use std::sync::Arc;
    cx.update(bind_text_input_keys);
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    cx.simulate_resize(size(px(1280.), px(740.)));
    cx.run_until_parked();
    let more = cx.debug_bounds("note-more-formats").unwrap();
    cx.simulate_click(more.center(), Default::default());
    cx.run_until_parked();
    let rule = cx.debug_bounds("note-rule").unwrap();
    cx.simulate_click(rule.center(), Default::default());
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| {
        page.note_body_input.update(cx, |body, cx| {
            assert!(body.note_content().contains("<hr />"));
            let img =
                gpui::RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(32, 24))]);
            body.insert_image(Arc::from([1u8, 2, 3]), Arc::new(img), window, cx);
            assert_eq!(body.pending_images().len(), 1);
            assert!(body.note_content().contains("<img fileid="));
        });
    });
    cx.run_until_parked();
    let undo = if cfg!(target_os = "macos") {
        "cmd-z"
    } else {
        "ctrl-z"
    };
    cx.simulate_keystrokes(undo);
    page.read_with(cx, |page, cx| {
        assert!(page.note_body_input.read(cx).pending_images().is_empty());
        assert!(page
            .note_body_input
            .read(cx)
            .note_content()
            .contains("<hr />"));
    });
    cx.simulate_keystrokes(undo);
    page.read_with(cx, |page, cx| assert!(!page.is_dirty(cx)));
}

#[gpui::test]
fn ime_selection_is_relative_to_new_composition_and_preserves_marks(cx: &mut TestAppContext) {
    use crate::note_document::Format;
    use gpui::EntityInputHandler;
    cx.update(bind_text_input_keys);
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    page.update_in(cx, |page, window, cx| {
        window.focus(&page.note_body_input.read(cx).focus_handle(cx), cx);
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-b"
    } else {
        "ctrl-b"
    });
    page.update_in(cx, |page, window, cx| {
        page.note_body_input.update(cx, |input, cx| {
            assert!(input.format_active(Format::Bold));
            input.replace_and_mark_text_in_range(None, "zhong", Some(5..5), window, cx);
            input.replace_and_mark_text_in_range(None, "中", Some(1..1), window, cx);
            assert_eq!(
                input.selected_text_range(false, window, cx).unwrap().range,
                5..5
            );
            assert!(!input.can_format(Format::Italic));
            input.replace_text_in_range(None, "中", window, cx);
            assert_eq!(input.text(), "日程🍎中");
            assert!(input.note_content().contains("<b>中</b>"));
        });
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-z"
    } else {
        "ctrl-z"
    });
    page.read_with(cx, |page, cx| assert!(!page.is_dirty(cx)));
}

#[gpui::test]
fn converged_toolbar_menus_and_save_status_work_cleanly(cx: &mut TestAppContext) {
    use crate::note_document::Format;
    cx.update(bind_text_input_keys);
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| sample_view(&backend, cx));
    cx.simulate_resize(size(px(1180.0), px(740.0)));
    cx.run_until_parked();

    // 单行主工具栏保留收敛入口与固定保存状态，未展开菜单前不渲染次级格式项。
    for id in [
        "note-formats",
        "note-heading-btn",
        "note-bold",
        "note-italic",
        "note-underline",
        "note-image",
        "note-task",
        "note-list-btn",
        "note-more-formats",
        "note-save-status",
    ] {
        assert!(cx.debug_bounds(id).is_some(), "缺少工具栏元素 {id}");
    }
    assert!(cx.debug_bounds("note-h1").is_none());
    assert!(cx.debug_bounds("note-highlight").is_none());

    // 标题样式下拉：展开 -> 选择一级标题 -> 菜单关闭并生效 -> 再切回正文。
    let heading_btn = cx.debug_bounds("note-heading-btn").unwrap();
    cx.simulate_click(heading_btn.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("note-heading-popover").is_some());
    assert!(cx.debug_bounds("note-heading-body").is_some());
    let h1 = cx.debug_bounds("note-h1").unwrap();
    cx.simulate_click(h1.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("note-heading-popover").is_none());
    page.read_with(cx, |page, cx| {
        assert!(page.note_body_input.read(cx).format_active(Format::Heading(1)));
        assert!(page.is_dirty(cx));
    });

    let heading_btn = cx.debug_bounds("note-heading-btn").unwrap();
    cx.simulate_click(heading_btn.center(), Default::default());
    cx.run_until_parked();
    let body_opt = cx.debug_bounds("note-heading-body").unwrap();
    cx.simulate_click(body_opt.center(), Default::default());
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        assert!(!page.note_body_input.read(cx).format_active(Format::Heading(1)));
    });

    // 更多格式下拉纳入 has_open_popover 与 Esc LIFO 退栈，并与文件夹范围菜单互斥。
    let more_btn = cx.debug_bounds("note-more-formats").unwrap();
    cx.simulate_click(more_btn.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("note-more-popover").is_some());
    for id in [
        "note-highlight",
        "note-strike",
        "note-quote",
        "note-rule",
        "note-center",
        "note-right",
        "note-indent",
        "note-outdent",
    ] {
        assert!(cx.debug_bounds(id).is_some(), "更多格式菜单缺少 {id}");
    }
    page.update_in(cx, |page, window, cx| {
        assert!(page.has_open_popover());
        assert!(page.handle_escape(window, cx));
        assert!(!page.has_open_popover());
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("note-more-popover").is_none());
}
