//! 投屏窗口的原生样式、台前调度角色与置顶层级。窗口生命周期由投屏控制器管理。

use objc2::rc::Retained;
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSFloatingWindowLevel, NSNormalWindowLevel, NSWindow,
    NSWindowButton, NSWindowCollectionBehavior as Behavior, NSWindowStyleMask, NSWindowTabbingMode,
    NSWindowTitleVisibility,
};
use objc2_foundation::{NSRect, NSSize, NSString};

define_class!(
    /// 投屏窗口独立接收焦点和主窗口事件。
    #[unsafe(super(NSWindow))]
    #[thread_kind = MainThreadOnly]
    #[name = "XiaomiMirrorWindow"]
    pub(super) struct MirrorWindow;

    impl MirrorWindow {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            true
        }
    }
);

impl MirrorWindow {
    /// 在主线程创建尚未显示的窗口，调用方安装好视图与代理后再将其移到前台。
    pub(super) fn new(mtm: MainThreadMarker, frame: NSRect, title: &str) -> Retained<Self> {
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::FullSizeContentView;
        // SAFETY: 在主线程持有 `MainThreadMarker`，调用父类 `NSWindow` 的指定初始化器 `initWithContentRect:styleMask:backing:defer:`。
        let window: Retained<Self> = unsafe {
            let this = mtm.alloc::<Self>().set_ivars(());
            msg_send![
                super(this),
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        // 控制器持有强引用，关闭时由它释放窗口。
        // SAFETY: 禁用关闭时自动释放，由 Rust 侧 `Retained<MirrorWindow>` 唯一管理窗口引用计数生命周期。
        unsafe { window.setReleasedWhenClosed(false) };
        // 保留 AppKit 的标准按钮和原生行为，透明标题栏让右侧工具直接接收视图事件。
        window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        window.setTitlebarAppearsTransparent(true);
        // 为两组按钮和中间的拖动区域留出空间，单位为 AppKit 点。
        window.setContentMinSize(NSSize::new(220.0, 160.0));
        window.setTabbingMode(NSWindowTabbingMode::Disallowed);
        if objc2::available!(macos = 13.0) {
            window.setCollectionBehavior(mirror_behavior(window.collectionBehavior()));
        }
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(true);
        window.setAcceptsMouseMovedEvents(true);
        window.setTitle(&NSString::from_str(title));
        window
    }

    /// 标题栏高度以物理像素计。全屏时系统可收起标题栏，投屏工具仍需自己的空间。
    pub(super) fn titlebar_height_px(&self) -> f32 {
        let rect = self.contentLayoutRect();
        let height = self.frame().size.height - rect.origin.y - rect.size.height;
        let points = if height > 0.0 { height } else { 28.0 };
        (points * self.backingScaleFactor()) as f32
    }

    /// 标准按钮留在系统标题栏中，只跟随投屏控制栏淡入淡出。
    pub(super) fn set_controls_alpha(&self, alpha: f32) {
        // 全屏的标题栏由 AppKit 独立收展，避免退出全屏按钮随投屏工具一起消失。
        let alpha = if self.styleMask().contains(NSWindowStyleMask::FullScreen) {
            1.0
        } else {
            f64::from(alpha)
        };
        for kind in [
            NSWindowButton::CloseButton,
            NSWindowButton::MiniaturizeButton,
            NSWindowButton::ZoomButton,
        ] {
            if let Some(button) = self.standardWindowButton(kind) {
                button.setAlphaValue(alpha);
            }
        }
    }

    /// 置顶只切换层级，取消后仍按独立查看窗口参与台前调度。
    pub(super) fn set_pinned(&self, pinned: bool) {
        self.setLevel(if pinned {
            NSFloatingWindowLevel
        } else {
            NSNormalWindowLevel
        });
    }
}

/// 按 AppKit 的 NSWindow.CollectionBehavior 约定，macOS 13 起三种台前调度角色互斥。
/// 显式指定查看窗口角色，避免投屏窗口被当作随工作台一起显示的辅助面板。
fn mirror_behavior(mut behavior: Behavior) -> Behavior {
    behavior.remove(Behavior::Auxiliary | Behavior::CanJoinAllApplications);
    behavior | Behavior::Primary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_is_primary_without_changing_spaces_or_window_cycling() {
        assert_eq!(mirror_behavior(Behavior::Default), Behavior::Primary);
        let options = Behavior::Managed | Behavior::ParticipatesInCycle;
        for role in [
            Behavior::Default,
            Behavior::Auxiliary,
            Behavior::CanJoinAllApplications,
            Behavior::Primary,
        ] {
            assert_eq!(mirror_behavior(options | role), options | Behavior::Primary);
        }
    }
}
