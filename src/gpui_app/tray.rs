//! 基于 `tray-icon` 的跨平台统一系统托盘实现。

use anyhow::Result;
use std::time::{Duration, Instant};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

/// 三次高亮与常态交替。只在下一次图标切换时安排唤醒，恢复常态后停止计时。
#[derive(Debug, Default, PartialEq, Eq)]
struct TrayFlashState {
    next: Option<Instant>,
    remaining_changes: u8,
}

impl TrayFlashState {
    const PHASE: Duration = Duration::from_millis(240);

    fn trigger(&mut self, now: Instant) {
        self.remaining_changes = 5;
        self.next = Some(now + Self::PHASE);
    }

    fn cancel(&mut self) -> bool {
        let changed = self.remaining_changes % 2 == 1;
        *self = Self::default();
        changed
    }

    /// 其他前台事件可能提早唤醒，不能消耗尚未到期的闪烁阶段。
    fn tick(&mut self, now: Instant) -> Option<bool> {
        if now < self.next? {
            return None;
        }
        self.remaining_changes -= 1;
        self.next = (self.remaining_changes > 0).then_some(now + Self::PHASE);
        Some(self.remaining_changes % 2 == 1)
    }
}

pub struct AppTrayManager {
    tray: TrayIcon,
    normal_icon: Icon,
    flash_icon: Icon,
    flash: TrayFlashState,
}

impl AppTrayManager {
    pub fn init() -> Result<Self> {
        // Windows 默认以浅色主题绘制 Win32 弹出菜单；必须在创建菜单前为进程启用深色菜单支持。
        #[cfg(target_os = "windows")]
        enable_system_dark_menus();

        let menu = Menu::new();
        let open_item = MenuItem::new("打开小米互联", true, None);
        let quit_item = MenuItem::new("退出", true, None);

        menu.append_items(&[
            &open_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ])?;

        let (normal_icon, flash_icon) = load_tray_icons()?;

        // 原生回调可能来自其他线程。创建托盘前安装一次，只通知前台，不操作窗口或图标。
        let open_id = open_item.id().clone();
        let quit_id = quit_item.id().clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == open_id {
                super::desktop_events::OPEN.notify_one();
            } else if event.id == quit_id {
                super::desktop_events::QUIT.notify_one();
            }
        }));
        TrayIconEvent::set_event_handler(Some(|event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                }
            ) {
                super::desktop_events::OPEN.notify_one();
            }
        }));

        let tray = TrayIconBuilder::new()
            .with_id("xiaomi-interconnect-tray")
            .with_menu(Box::new(menu))
            // 左键单击用于激活主窗口，仅右键点击弹出托盘菜单。
            .with_menu_on_left_click(false)
            .with_tooltip("小米互联")
            .with_icon(normal_icon.clone())
            .build()?;

        Ok(Self {
            tray,
            normal_icon,
            flash_icon,
            flash: TrayFlashState::default(),
        })
    }

    /// 触发一次托盘图标闪烁提示。
    pub fn trigger_flash(&mut self) {
        self.flash.trigger(Instant::now());
        let _ = self.tray.set_icon(Some(self.flash_icon.clone()));
    }

    /// 关闭开关时立即停止闪烁并恢复原始图标。
    pub fn cancel_flash(&mut self) {
        if self.flash.cancel() {
            let _ = self.tray.set_icon(Some(self.normal_icon.clone()));
        }
    }

    pub(super) fn next_change(&self) -> Option<Instant> {
        self.flash.next
    }

    pub(super) fn tick_flash(&mut self, now: Instant) {
        if let Some(flash_on) = self.flash.tick(now) {
            let icon = if flash_on {
                self.flash_icon.clone()
            } else {
                self.normal_icon.clone()
            };
            let _ = self.tray.set_icon(Some(icon));
        }
    }
}

/// 为当前进程启用 Windows 暗黑模式原生菜单渲染。
///
/// 原生弹出菜单（含系统托盘右键菜单）默认始终按浅色模式渲染，除非调用未公开的
/// `uxtheme!SetPreferredAppMode` / `FlushMenuThemes` 序号接口；传入 `AllowDark`（1）可随系统应用主题切换。
#[cfg(target_os = "windows")]
fn enable_system_dark_menus() {
    use windows::core::{PCSTR, s};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

    // Windows 10 1809 起稳定的未公开导出序号。
    const SET_PREFERRED_APP_MODE: usize = 135;
    const FLUSH_MENU_THEMES: usize = 136;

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

fn load_tray_icons() -> Result<(Icon, Icon)> {
    let bytes = super::assets::embedded_bytes("app_icon.png")
        .ok_or_else(|| anyhow::anyhow!("embedded app_icon.png missing"))?;
    let img = image::load_from_memory(bytes.as_ref())?;
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    let raw = rgba.into_raw();
    let flash_raw = render_flash_icon_rgba(&raw, w, h);
    let normal = Icon::from_rgba(raw, w, h)?;
    let flash = Icon::from_rgba(flash_raw, w, h)?;
    Ok((normal, flash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_flash_state_alternates_and_restores_normal_icon() {
        let mut state = TrayFlashState::default();
        let now = Instant::now();
        assert_eq!(state.next, None);
        state.trigger(now);
        for (i, on) in [false, true, false, true, false].into_iter().enumerate() {
            let due = now + TrayFlashState::PHASE * (i as u32 + 1);
            assert_eq!(state.next, Some(due));
            assert_eq!(state.tick(due - Duration::from_millis(1)), None);
            assert_eq!(state.tick(due), Some(on));
        }
        assert_eq!(state.next, None);
        state.trigger(now);
        assert!(state.cancel());
        assert_eq!(state.next, None);
        assert!(!state.cancel());
    }

    #[test]
    fn render_flash_icon_rgba_draws_badge_in_top_right_corner() {
        let base = vec![0u8; 32 * 32 * 4];
        let flashed = render_flash_icon_rgba(&base, 32, 32);
        assert_eq!(flashed.len(), base.len());
        assert_ne!(flashed, base);
        // 左下角保持透明未改动
        assert_eq!(&flashed[(31 * 32) * 4..(31 * 32) * 4 + 4], &[0, 0, 0, 0]);
    }
}
