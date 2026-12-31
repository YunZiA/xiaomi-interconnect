//! 基于 `tray-icon` 的跨平台统一系统托盘实现（零 GPUI 依赖，由后台守护进程持有）。

use anyhow::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};
#[cfg(target_os = "windows")]
use tray_icon::menu::CheckMenuItem;
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

#[cfg(any(target_os = "macos", test))]
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../assets/images/tray_icon.png");

#[cfg(any(not(target_os = "macos"), test))]
const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/images/app_icon.png");

/// 非 macOS 托盘目标边长（64×64，满足 16 像素对齐，兼顾高 DPI 清晰度并避免 Win32 GDI 粗糙缩放 375×375 原图）。
#[cfg(any(not(target_os = "macos"), test))]
const NON_MACOS_TRAY_ICON_PX: u32 = 64;

/// 三次高亮与常态交替。只在下一次图标切换时安排唤醒，恢复常态后停止计时。
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TrayFlashState {
    next: Option<Instant>,
    remaining_changes: u8,
}

impl TrayFlashState {
    const PHASE: Duration = Duration::from_millis(240);

    pub(super) fn trigger(&mut self, now: Instant) {
        self.remaining_changes = 5;
        self.next = Some(now + Self::PHASE);
    }

    pub(super) fn cancel(&mut self) -> bool {
        let changed = self.remaining_changes % 2 == 1;
        *self = Self::default();
        changed
    }

    pub(super) fn next_change(&self) -> Option<Instant> {
        self.next
    }

    /// 其他前台事件可能提早唤醒，不能消耗尚未到期的闪烁阶段。
    pub(super) fn tick(&mut self, now: Instant) -> Option<bool> {
        if now < self.next? {
            return None;
        }
        self.remaining_changes -= 1;
        self.next = (self.remaining_changes > 0).then_some(now + Self::PHASE);
        Some(self.remaining_changes % 2 == 1)
    }
}

/// macOS 菜单栏遵循左键单击直接展开下拉菜单的原生交互；其他平台保持左键激活主窗口、右键弹出菜单。
const MENU_ON_LEFT_CLICK: bool = cfg!(target_os = "macos");

fn should_open_window_on_tray_event(event: &TrayIconEvent, menu_on_left_click: bool) -> bool {
    if menu_on_left_click {
        return false;
    }
    matches!(
        event,
        TrayIconEvent::Click {
            button: tray_icon::MouseButton::Left,
            button_state: tray_icon::MouseButtonState::Up,
            ..
        } | TrayIconEvent::DoubleClick {
            button: tray_icon::MouseButton::Left,
            ..
        }
    )
}

/// 初始化系统托盘所需的回调与平台专属初始状态。
pub(super) struct TrayInitConfig {
    pub(super) on_open: Arc<dyn Fn() + Send + Sync>,
    pub(super) on_quit: Arc<dyn Fn() + Send + Sync>,
    #[cfg(target_os = "windows")]
    pub(super) compat_render_checked: bool,
    #[cfg(target_os = "windows")]
    pub(super) on_toggle_compat_render: Arc<dyn Fn() + Send + Sync>,
}

pub(crate) struct AppTrayManager {
    tray: TrayIcon,
    open_item: MenuItem,
    #[cfg(target_os = "windows")]
    compat_render_item: CheckMenuItem,
    quit_item: MenuItem,
    applied_locale: std::cell::Cell<crate::i18n::Locale>,
    normal_icon: Icon,
    flash_icon: Icon,
    flash: TrayFlashState,
}

impl AppTrayManager {
    pub(crate) fn init(config: TrayInitConfig) -> Result<Self> {
        // Windows 默认以浅色主题绘制 Win32 弹出菜单；必须在创建菜单前为进程启用深色菜单支持。
        #[cfg(target_os = "windows")]
        enable_system_dark_menus();

        let locale = crate::i18n::current_locale();
        let menu = Menu::new();
        let open_item = MenuItem::new(crate::i18n::host::tray_open(), true, None);
        #[cfg(target_os = "windows")]
        let compat_render_item = CheckMenuItem::new(
            crate::i18n::host::tray_compat_render(),
            true,
            config.compat_render_checked,
            None,
        );
        let quit_item = MenuItem::new(crate::i18n::host::tray_quit(), true, None);

        #[cfg(target_os = "windows")]
        menu.append_items(&[
            &open_item,
            &compat_render_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ])?;
        #[cfg(not(target_os = "windows"))]
        menu.append_items(&[
            &open_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ])?;

        let (normal_icon, flash_icon) = load_tray_icons()?;

        // 原生回调可能来自其他线程。创建托盘前安装一次，只通知宿主，不直接操作窗口或图标。
        let open_id = open_item.id().clone();
        #[cfg(target_os = "windows")]
        let compat_render_id = compat_render_item.id().clone();
        #[cfg(target_os = "windows")]
        let on_toggle_compat_render = config.on_toggle_compat_render;
        let quit_id = quit_item.id().clone();
        let on_open = config.on_open;
        let on_quit = config.on_quit;
        let menu_open = Arc::clone(&on_open);
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == open_id {
                menu_open();
            } else if event.id == quit_id {
                on_quit();
            } else {
                #[cfg(target_os = "windows")]
                if event.id == compat_render_id {
                    on_toggle_compat_render();
                }
            }
        }));
        TrayIconEvent::set_event_handler(Some(move |event| {
            if should_open_window_on_tray_event(&event, MENU_ON_LEFT_CLICK) {
                on_open();
            }
        }));

        let builder = TrayIconBuilder::new()
            .with_id("xiaomi-interconnect-tray")
            .with_menu(Box::new(menu))
            // macOS 左键单击直接展开托盘菜单；其他平台左键激活主窗口、右键弹出菜单。
            .with_menu_on_left_click(MENU_ON_LEFT_CLICK)
            .with_tooltip(crate::i18n::host::tray_tooltip());
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(normal_icon.clone());
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(normal_icon.clone());
        let tray = builder.build()?;

        Ok(Self {
            tray,
            open_item,
            #[cfg(target_os = "windows")]
            compat_render_item,
            quit_item,
            applied_locale: std::cell::Cell::new(locale),
            normal_icon,
            flash_icon,
            flash: TrayFlashState::default(),
        })
    }

    /// 当应用语言变更时原地刷新托盘菜单项与悬浮提示，免重启后台。
    pub(crate) fn refresh_locale(&self) {
        let locale = crate::i18n::current_locale();
        if self.applied_locale.replace(locale) == locale {
            return;
        }
        self.open_item.set_text(crate::i18n::host::tray_open());
        #[cfg(target_os = "windows")]
        self.compat_render_item
            .set_text(crate::i18n::host::tray_compat_render());
        self.quit_item.set_text(crate::i18n::host::tray_quit());
        let _ = self.tray.set_tooltip(Some(crate::i18n::host::tray_tooltip()));
    }

    /// 读取 Windows 原生托盘中「图形兼容模式」勾选态（`muda` 在派发菜单事件前已完成翻转）。
    #[cfg(target_os = "windows")]
    pub(crate) fn is_compat_render_checked(&self) -> bool {
        self.compat_render_item.is_checked()
    }

    /// 同步 Windows 原生托盘中「图形兼容模式」勾选态，确保与持久化单源一致。
    #[cfg(target_os = "windows")]
    pub(crate) fn set_compat_render_checked(&self, checked: bool) {
        self.compat_render_item.set_checked(checked);
    }

    /// 切换托盘图标；macOS 常规态启用单色模板渲染以随浅色/深色菜单栏自适应，闪烁态切至同轮廓澎湃蓝高亮。
    fn apply_icon(&self, flash_on: bool) {
        if flash_on {
            let _ = self.tray.set_icon(Some(self.flash_icon.clone()));
        } else {
            #[cfg(target_os = "macos")]
            let _ = self.tray.set_icon_templated(Some(self.normal_icon.clone()));
            #[cfg(not(target_os = "macos"))]
            let _ = self.tray.set_icon(Some(self.normal_icon.clone()));
        }
    }

    /// 直接按外部单源状态机指定的视觉态切换托盘图标（供 macOS 后台单源闪烁任务派发至主队列使用）。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn set_flash_visual(&self, flash_on: bool) {
        self.apply_icon(flash_on);
    }

    /// 触发一次托盘图标闪烁提示。
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn trigger_flash(&mut self) {
        self.flash.trigger(Instant::now());
        self.apply_icon(true);
    }

    /// 关闭开关时立即停止闪烁并恢复原始图标。
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn cancel_flash(&mut self) {
        if self.flash.cancel() {
            self.apply_icon(false);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn next_change(&self) -> Option<Instant> {
        self.flash.next_change()
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn tick_flash(&mut self, now: Instant) {
        if let Some(flash_on) = self.flash.tick(now) {
            self.apply_icon(flash_on);
        }
    }
}

/// 为当前进程启用 Windows 暗黑模式原生菜单渲染。
///
/// 原生弹出菜单（含系统托盘右键菜单）默认始终按浅色模式渲染，除非调用未公开的
/// `uxtheme!SetPreferredAppMode` / `FlushMenuThemes` 序号接口；传入 `AllowDark`（1）可随系统应用主题切换。
#[cfg(target_os = "windows")]
fn enable_system_dark_menus() {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
    use windows::core::{PCSTR, s};

    // Windows 10 1809 起稳定的未公开导出序号。
    const SET_PREFERRED_APP_MODE: usize = 135;
    const FLUSH_MENU_THEMES: usize = 136;

    // SAFETY: `uxtheme.dll` 为系统核心 DLL，序号 135/136 自 Windows 10 1809 起对应 `SetPreferredAppMode(i32) -> i32` 与 `FlushMenuThemes()` 的 `extern "system"` 签名；仅在进程初始化主线程调用一次。
    unsafe {
        let Ok(uxtheme) = LoadLibraryA(s!("uxtheme.dll")) else {
            return;
        };
        if let Some(proc) = GetProcAddress(uxtheme, PCSTR(SET_PREFERRED_APP_MODE as *const u8)) {
            let set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32 =
                std::mem::transmute(proc);
            let _ = set_preferred_app_mode(1);
        }
        if let Some(proc) = GetProcAddress(uxtheme, PCSTR(FLUSH_MENU_THEMES as *const u8)) {
            let flush_menu_themes: unsafe extern "system" fn() = std::mem::transmute(proc);
            flush_menu_themes();
        }
    }
}

/// 在基础 RGBA 图标右上角绘制澎湃蓝（`#3478F6`）带白边圆点提示，用于托盘闪烁态。
#[cfg(any(not(target_os = "macos"), test))]
pub(crate) fn render_flash_icon_rgba(base: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut out = base.to_vec();
    if width == 0 || height == 0 || out.len() != (width as usize) * (height as usize) * 4 {
        return out;
    }
    let min_dim = width.min(height) as f32;
    let radius = (min_dim * 0.22).max(3.0);
    let border = (radius * 0.28).max(1.2);
    let cx = width as f32 - radius - 1.0;
    let cy = radius + 1.0;

    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * width + x) * 4) as usize;
            if dist <= radius - border {
                out[idx] = 0x34;
                out[idx + 1] = 0x78;
                out[idx + 2] = 0xF6;
                out[idx + 3] = 0xFF;
            } else if dist <= radius {
                out[idx] = 0xFF;
                out[idx + 1] = 0xFF;
                out[idx + 2] = 0xFF;
                out[idx + 3] = 0xFF;
            }
        }
    }
    out
}

/// macOS Retina 菜单栏托盘画布尺寸（20pt × 22pt @2x）。
/// `tray-icon` 会将 44px 高位图映射为 22pt 逻辑高度，使 Retina 屏 1:1 像素对齐；
/// 20pt 宽度与系统状态栏图标保持相近水平节奏。
#[cfg(any(target_os = "macos", test))]
const MACOS_TRAY_CANVAS_WIDTH: u32 = 40;
#[cfg(any(target_os = "macos", test))]
const MACOS_TRAY_CANVAS_HEIGHT: u32 = 44;
/// 含 1px 抗锯齿留白后的最大内容边长（可见三圆约 17pt × 15pt），匹配 macOS 菜单栏光学尺寸。
#[cfg(any(target_os = "macos", test))]
const MACOS_TRAY_GLYPH_MAX_PX: u32 = 36;
/// macOS 托盘闪烁态使用的澎湃蓝，在浅色与深色菜单栏下均有清晰对比度。
#[cfg(any(target_os = "macos", test))]
const MACOS_TRAY_FLASH_RGB: [u8; 3] = [0x34, 0x78, 0xF6];

/// 裁剪透明边缘、按光学尺寸等比缩放并居中排布到 macOS 菜单栏透明画布。
#[cfg(any(target_os = "macos", test))]
pub(crate) fn layout_macos_tray_glyph_rgba(
    img: &image::DynamicImage,
    canvas_w: u32,
    canvas_h: u32,
    glyph_max: u32,
) -> (Vec<u8>, u32, u32) {
    if canvas_w == 0 || canvas_h == 0 {
        return (Vec::new(), 0, 0);
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for (x, y, pixel) in rgba.enumerate_pixels() {
        if pixel[3] > 8 {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if min_x > max_x || min_y > max_y {
        return (
            vec![0u8; (canvas_w as usize) * (canvas_h as usize) * 4],
            canvas_w,
            canvas_h,
        );
    }

    // 向外保留 1px 安全边，避免裁掉轮廓抗锯齿过渡像素。
    let x0 = min_x.saturating_sub(1);
    let y0 = min_y.saturating_sub(1);
    let x1 = (max_x + 2).min(w);
    let y1 = (max_y + 2).min(h);
    let cropped = image::imageops::crop_imm(&rgba, x0, y0, x1 - x0, y1 - y0).to_image();
    let (cw, ch) = cropped.dimensions();

    let max_w = glyph_max.min(canvas_w).max(1) as f32;
    let max_h = glyph_max.min(canvas_h).max(1) as f32;
    let scale = (max_w / cw as f32).min(max_h / ch as f32);
    let dst_w = ((cw as f32 * scale).round() as u32).clamp(1, canvas_w);
    let dst_h = ((ch as f32 * scale).round() as u32).clamp(1, canvas_h);

    // 使用 CatmullRom 缩放锐利透明轮廓，避免 Lanczos3 在边缘外产生振铃光晕。
    let resized = image::imageops::resize(
        &cropped,
        dst_w,
        dst_h,
        image::imageops::FilterType::CatmullRom,
    );
    let mut canvas = image::RgbaImage::new(canvas_w, canvas_h);
    let x_offset = i64::from((canvas_w - dst_w) / 2);
    let y_offset = i64::from((canvas_h - dst_h) / 2);
    image::imageops::replace(&mut canvas, &resized, x_offset, y_offset);
    (canvas.into_raw(), canvas_w, canvas_h)
}

/// 保留直通 alpha 通道并将非透明像素统一着色为 `rgb`，全透明像素 RGB 清零以避免边缘渗色。
#[cfg(any(target_os = "macos", test))]
pub(crate) fn tint_tray_icon_rgba(base: &[u8], width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let mut out = base.to_vec();
    if width == 0 || height == 0 || out.len() != (width as usize) * (height as usize) * 4 {
        return out;
    }
    for pixel in out.chunks_exact_mut(4) {
        if pixel[3] == 0 {
            pixel[0] = 0;
            pixel[1] = 0;
            pixel[2] = 0;
        } else {
            pixel[0] = rgb[0];
            pixel[1] = rgb[1];
            pixel[2] = rgb[2];
        }
    }
    out
}

/// 将应用主图标高质量缩放到标准托盘尺寸，并生成常态与闪烁态 RGBA 位图。
#[cfg(any(not(target_os = "macos"), test))]
pub(crate) fn layout_non_macos_tray_rgba(
    img: &image::DynamicImage,
    target_px: u32,
) -> (Vec<u8>, Vec<u8>, u32, u32) {
    let rgba = if target_px > 0 && (img.width() != target_px || img.height() != target_px) {
        image::imageops::resize(
            &img.to_rgba8(),
            target_px,
            target_px,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        img.to_rgba8()
    };
    let (w, h) = rgba.dimensions();
    let normal_raw = rgba.into_raw();
    let flash_raw = render_flash_icon_rgba(&normal_raw, w, h);
    (normal_raw, flash_raw, w, h)
}

fn load_tray_icons() -> Result<(Icon, Icon)> {
    #[cfg(target_os = "macos")]
    let (normal_raw, flash_raw, w, h) = {
        let img = image::load_from_memory(TRAY_ICON_PNG)?;
        let (glyph_raw, w, h) = layout_macos_tray_glyph_rgba(
            &img,
            MACOS_TRAY_CANVAS_WIDTH,
            MACOS_TRAY_CANVAS_HEIGHT,
            MACOS_TRAY_GLYPH_MAX_PX,
        );
        let normal_raw = tint_tray_icon_rgba(&glyph_raw, w, h, [0, 0, 0]);
        let flash_raw = tint_tray_icon_rgba(&glyph_raw, w, h, MACOS_TRAY_FLASH_RGB);
        (normal_raw, flash_raw, w, h)
    };
    #[cfg(not(target_os = "macos"))]
    let (normal_raw, flash_raw, w, h) = {
        let img = image::load_from_memory(APP_ICON_PNG)?;
        layout_non_macos_tray_rgba(&img, NON_MACOS_TRAY_ICON_PX)
    };
    let normal = Icon::from_rgba(normal_raw, w, h)?;
    let flash = Icon::from_rgba(flash_raw, w, h)?;
    Ok((normal, flash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_source_tray_flash_state_drives_visual_sequence_cancel_and_retrigger() {
        let mut state = TrayFlashState::default();
        let t0 = Instant::now();
        assert_eq!(state.next_change(), None);
        let mut visuals = Vec::new();

        // 触发首帧亮起，后续 5 跳严格交替（到期前 1ms 不变）并最终归回 false（单色模板图）。
        state.trigger(t0);
        visuals.push(true);
        while let Some(due) = state.next_change() {
            assert_eq!(state.tick(due - Duration::from_millis(1)), None);
            if let Some(on) = state.tick(due) {
                visuals.push(on);
            }
        }
        assert_eq!(visuals, vec![true, false, true, false, true, false]);
        assert_eq!(state.next_change(), None);

        // 中途重触发应从亮态重新计时并同样归回 false。
        state.trigger(t0);
        let first_due = state.next_change().expect("首跳截止时间");
        assert_eq!(state.tick(first_due), Some(false));
        state.trigger(first_due);
        let mut retriggered = vec![true];
        while let Some(due) = state.next_change() {
            if let Some(on) = state.tick(due) {
                retriggered.push(on);
            }
        }
        assert_eq!(retriggered, vec![true, false, true, false, true, false]);
        assert_eq!(state.next_change(), None);

        // 处于亮态时取消应返回 true（需恢复常态图标），处于暗态时取消返回 false。
        state.trigger(t0);
        assert!(state.cancel());
        assert_eq!(state.next_change(), None);
        state.trigger(t0);
        let due = state.next_change().unwrap();
        assert_eq!(state.tick(due), Some(false));
        assert!(!state.cancel());
        assert_eq!(state.next_change(), None);
    }

    #[test]
    fn render_flash_icon_rgba_draws_badge_in_top_right_corner() {
        let base = vec![0u8; 32 * 32 * 4];
        let flashed = render_flash_icon_rgba(&base, 32, 32);
        assert_eq!(flashed.len(), base.len());
        assert_ne!(flashed, base);
        // 左下角保持透明未改动。
        assert_eq!(&flashed[(31 * 32) * 4..(31 * 32) * 4 + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn macos_embedded_tray_icon_has_transparent_background_and_centered_silhouette() {
        let img = image::load_from_memory(TRAY_ICON_PNG).expect("valid tray_icon.png");
        let (glyph_raw, w, h) = layout_macos_tray_glyph_rgba(
            &img,
            MACOS_TRAY_CANVAS_WIDTH,
            MACOS_TRAY_CANVAS_HEIGHT,
            MACOS_TRAY_GLYPH_MAX_PX,
        );
        assert_eq!((w, h), (MACOS_TRAY_CANVAS_WIDTH, MACOS_TRAY_CANVAS_HEIGHT));

        let normal_raw = tint_tray_icon_rgba(&glyph_raw, w, h, [0, 0, 0]);
        let flash_raw = tint_tray_icon_rgba(&glyph_raw, w, h, MACOS_TRAY_FLASH_RGB);

        // 四角保持全透明。
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
            let idx = ((y * w + x) * 4) as usize;
            assert_eq!(
                normal_raw[idx + 3],
                0,
                "corner ({x}, {y}) should be transparent"
            );
        }

        let mut min_x = w;
        let mut min_y = h;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let mut opaque_count = 0usize;
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let alpha = normal_raw[idx + 3];
                assert_eq!(
                    alpha,
                    flash_raw[idx + 3],
                    "normal and flash alpha must match"
                );
                assert_eq!(&normal_raw[idx..idx + 3], &[0, 0, 0]);
                if alpha == 0 {
                    assert_eq!(&flash_raw[idx..idx + 3], &[0, 0, 0]);
                } else {
                    assert_eq!(&flash_raw[idx..idx + 3], &MACOS_TRAY_FLASH_RGB);
                }
                if alpha > 8 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
                if alpha >= 240 {
                    opaque_count += 1;
                }
            }
        }

        let left_margin = min_x;
        let right_margin = w - 1 - max_x;
        let top_margin = min_y;
        let bottom_margin = h - 1 - max_y;
        assert!(left_margin >= 2 && right_margin >= 2);
        assert!(top_margin >= 5 && bottom_margin >= 5);
        assert!(left_margin.abs_diff(right_margin) <= 1);
        assert!(top_margin.abs_diff(bottom_margin) <= 1);

        // 三圆剪影不透明占比应明显低于整块圆角方形底板，防止误用不透明 app_icon.png 回退。
        let opaque_ratio = opaque_count as f32 / (w * h) as f32;
        assert!(
            opaque_ratio > 0.15 && opaque_ratio < 0.45,
            "unexpected opaque ratio {opaque_ratio:.3} for macOS tray silhouette"
        );
    }

    #[test]
    fn layout_macos_tray_glyph_centers_offcenter_artwork_and_handles_empty_image() {
        let mut src = image::RgbaImage::from_pixel(64, 64, image::Rgba([0, 0, 0, 0]));
        for y in 2..22 {
            for x in 4..24 {
                src.put_pixel(x, y, image::Rgba([0xFF, 0xFF, 0xFF, 0xFF]));
            }
        }
        let (raw, w, h) = layout_macos_tray_glyph_rgba(
            &image::DynamicImage::ImageRgba8(src),
            MACOS_TRAY_CANVAS_WIDTH,
            MACOS_TRAY_CANVAS_HEIGHT,
            MACOS_TRAY_GLYPH_MAX_PX,
        );
        assert_eq!((w, h), (MACOS_TRAY_CANVAS_WIDTH, MACOS_TRAY_CANVAS_HEIGHT));
        // 偏置源图应被裁切并重新居中到画布中心。
        let center_idx = (((h / 2) * w + (w / 2)) * 4) as usize;
        assert_eq!(raw[center_idx + 3], 0xFF);
        assert_eq!(raw[3], 0);

        let empty = image::RgbaImage::new(32, 32);
        let (empty_raw, ew, eh) = layout_macos_tray_glyph_rgba(
            &image::DynamicImage::ImageRgba8(empty),
            MACOS_TRAY_CANVAS_WIDTH,
            MACOS_TRAY_CANVAS_HEIGHT,
            MACOS_TRAY_GLYPH_MAX_PX,
        );
        assert_eq!((ew, eh), (MACOS_TRAY_CANVAS_WIDTH, MACOS_TRAY_CANVAS_HEIGHT));
        assert!(empty_raw.iter().all(|&b| b == 0));
    }

    #[test]
    fn tint_tray_icon_rgba_applies_color_and_clears_transparent_rgb() {
        let base = vec![
            0xFF, 0x67, 0x00, 0xC8, 0x12, 0x34, 0x56, 0x00, 0x34, 0x78, 0xF6, 0xFF, 0xAA, 0xBB,
            0xCC, 0x40,
        ];
        let tinted = tint_tray_icon_rgba(&base, 2, 2, MACOS_TRAY_FLASH_RGB);
        assert_eq!(
            tinted,
            vec![
                0x34, 0x78, 0xF6, 0xC8, 0x00, 0x00, 0x00, 0x00, 0x34, 0x78, 0xF6, 0xFF, 0x34,
                0x78, 0xF6, 0x40,
            ]
        );
    }

    #[test]
    fn tray_left_click_behavior_matches_menu_mode() {
        let click = |button, button_state| TrayIconEvent::Click {
            id: tray_icon::TrayIconId::new("test"),
            position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
            rect: tray_icon::Rect::default(),
            button,
            button_state,
        };
        let left_up = click(
            tray_icon::MouseButton::Left,
            tray_icon::MouseButtonState::Up,
        );
        let left_down = click(
            tray_icon::MouseButton::Left,
            tray_icon::MouseButtonState::Down,
        );
        let right_up = click(
            tray_icon::MouseButton::Right,
            tray_icon::MouseButtonState::Up,
        );
        let left_double = TrayIconEvent::DoubleClick {
            id: tray_icon::TrayIconId::new("test"),
            position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
            rect: tray_icon::Rect::default(),
            button: tray_icon::MouseButton::Left,
        };

        // 菜单模式（macOS）下点击和抬起均不直接弹出主窗口，避免展开或关闭菜单时误触发。
        for event in [&left_up, &left_down, &right_up, &left_double] {
            assert!(!should_open_window_on_tray_event(event, true));
        }
        // 非菜单模式（Windows/Linux）仅左键抬起或左键双击激活主窗口。
        assert!(should_open_window_on_tray_event(&left_up, false));
        assert!(should_open_window_on_tray_event(&left_double, false));
        assert!(!should_open_window_on_tray_event(&left_down, false));
        assert!(!should_open_window_on_tray_event(&right_up, false));

        #[cfg(target_os = "macos")]
        assert!(MENU_ON_LEFT_CLICK);
    }

    #[test]
    fn non_macos_tray_icon_resizes_to_aligned_64px_and_applies_flash_badge() {
        let img = image::load_from_memory(APP_ICON_PNG).expect("valid app_icon.png");
        let (normal, flash, w, h) = layout_non_macos_tray_rgba(&img, NON_MACOS_TRAY_ICON_PX);
        assert_eq!((w, h), (64, 64));
        assert_eq!(w % 16, 0);
        assert_eq!(normal.len(), (w * h * 4) as usize);
        assert_eq!(flash.len(), normal.len());
        assert_ne!(normal, flash);

        // 圆角图标四角应保持透明，中心区域应不透明。
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
            let idx = ((y * w + x) * 4) as usize;
            assert_eq!(normal[idx + 3], 0, "corner ({x}, {y}) should be transparent");
        }
        let center_idx = (((h / 2) * w + (w / 2)) * 4) as usize;
        assert_eq!(normal[center_idx + 3], 0xFF);
    }

    #[test]
    fn windows_app_icon_ico_contains_valid_dib_and_png_layers() {
        const ICO_BYTES: &[u8] = include_bytes!("../../assets/images/app_icon.ico");
        assert!(ICO_BYTES.len() >= 6);
        let reserved = u16::from_le_bytes([ICO_BYTES[0], ICO_BYTES[1]]);
        let kind = u16::from_le_bytes([ICO_BYTES[2], ICO_BYTES[3]]);
        let count = u16::from_le_bytes([ICO_BYTES[4], ICO_BYTES[5]]) as usize;
        assert_eq!(reserved, 0);
        assert_eq!(kind, 1);
        assert_eq!(count, 6);

        let expected_dims = [16u32, 24, 32, 48, 64, 256];
        let mut actual_dims = Vec::with_capacity(count);
        for i in 0..count {
            let base = 6 + i * 16;
            let w = if ICO_BYTES[base] == 0 {
                256
            } else {
                u32::from(ICO_BYTES[base])
            };
            let h = if ICO_BYTES[base + 1] == 0 {
                256
            } else {
                u32::from(ICO_BYTES[base + 1])
            };
            let planes = u16::from_le_bytes([ICO_BYTES[base + 4], ICO_BYTES[base + 5]]);
            let bpp = u16::from_le_bytes([ICO_BYTES[base + 6], ICO_BYTES[base + 7]]);
            let size = u32::from_le_bytes([
                ICO_BYTES[base + 8],
                ICO_BYTES[base + 9],
                ICO_BYTES[base + 10],
                ICO_BYTES[base + 11],
            ]) as usize;
            let offset = u32::from_le_bytes([
                ICO_BYTES[base + 12],
                ICO_BYTES[base + 13],
                ICO_BYTES[base + 14],
                ICO_BYTES[base + 15],
            ]) as usize;

            assert_eq!(w, h);
            assert_eq!(planes, 1, "ICO 目录项 wPlanes 必须为 1 ({w}x{h})");
            assert_eq!(bpp, 32, "ICO 目录项 wBitCount 必须为 32 ({w}x{h})");
            assert!(offset + size <= ICO_BYTES.len());
            let payload = &ICO_BYTES[offset..offset + size];

            if w < 256 {
                // 标准 40 字节 BITMAPINFOHEADER DIB 头。
                assert!(payload.len() >= 40);
                let bi_size = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let bi_width = i32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let bi_height =
                    i32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
                let bi_planes = u16::from_le_bytes([payload[12], payload[13]]);
                let bi_bpp = u16::from_le_bytes([payload[14], payload[15]]);
                assert_eq!(bi_size, 40);
                assert_eq!(bi_width, w as i32);
                assert_eq!(bi_height, (h * 2) as i32);
                assert_eq!(bi_planes, 1);
                assert_eq!(bi_bpp, 32);
            } else {
                assert_eq!(&payload[..8], b"\x89PNG\r\n\x1a\n");
                let decoded = image::load_from_memory(payload)
                    .expect("valid 256x256 PNG layer in app_icon.ico")
                    .into_rgba8();
                assert_eq!(decoded.dimensions(), (256, 256));
                assert!(decoded.pixels().any(|p| p[3] == 255));
            }
            actual_dims.push(w);
        }
        assert_eq!(actual_dims, expected_dims);
    }
}
