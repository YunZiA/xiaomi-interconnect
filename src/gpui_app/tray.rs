//! 基于 `tray-icon` 的跨平台统一系统托盘实现。

use anyhow::Result;
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

pub struct TrayActions {
    pub open_item_id: tray_icon::menu::MenuId,
    pub quit_item_id: tray_icon::menu::MenuId,
}

/// 托盘闪烁状态机：触发后在 18 个 tick（约 1.44s）内每 3 帧切换一次高亮状态，结束后恢复常亮图标。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TrayFlashState {
    remaining_ticks: u8,
    flash_on: bool,
}

impl TrayFlashState {
    const TOTAL_TICKS: u8 = 18;
    const PHASE_TICKS: u8 = 3;

    pub fn trigger(&mut self) {
        self.remaining_ticks = Self::TOTAL_TICKS;
        self.flash_on = true;
    }

    /// 取消闪烁并返回状态是否发生改变（若此前处于闪烁态则需要立即切回常态图标）。
    pub fn cancel(&mut self) -> bool {
        let changed = self.flash_on;
        self.remaining_ticks = 0;
        self.flash_on = false;
        changed
    }

    /// 推进一步；若显示态发生变化则返回 `Some(flash_on)`。
    pub fn tick(&mut self) -> Option<bool> {
        if self.remaining_ticks == 0 {
            if self.flash_on {
                self.flash_on = false;
                return Some(false);
            }
            return None;
        }
        self.remaining_ticks -= 1;
        let next = if self.remaining_ticks == 0 {
            false
        } else {
            ((Self::TOTAL_TICKS - self.remaining_ticks) / Self::PHASE_TICKS).is_multiple_of(2)
        };
        if next != self.flash_on {
            self.flash_on = next;
            Some(next)
        } else {
            None
        }
    }

    pub fn is_flashing(&self) -> bool {
        self.remaining_ticks > 0
    }
}

pub struct AppTrayManager {
    tray: TrayIcon,
    normal_icon: Icon,
    flash_icon: Icon,
    flash: TrayFlashState,
    actions: TrayActions,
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

        let actions = TrayActions {
            open_item_id: open_item.id().clone(),
            quit_item_id: quit_item.id().clone(),
        };

        let (normal_icon, flash_icon) = load_tray_icons()?;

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
            actions,
        })
    }

    /// 触发一次托盘图标闪烁提示。
    pub fn trigger_flash(&mut self) {
        self.flash.trigger();
        let _ = self.tray.set_icon(Some(self.flash_icon.clone()));
    }

    /// 关闭开关时立即停止闪烁并恢复原始图标。
    pub fn cancel_flash(&mut self) {
        if self.flash.cancel() {
            let _ = self.tray.set_icon(Some(self.normal_icon.clone()));
        }
    }

    /// 按 80ms 主循环节拍推进托盘闪烁图标切换。
    pub fn tick_flash(&mut self) {
        if let Some(flash_on) = self.flash.tick() {
            let icon = if flash_on {
                self.flash_icon.clone()
            } else {
                self.normal_icon.clone()
            };
            let _ = self.tray.set_icon(Some(icon));
        }
    }

    pub fn poll_events<FOpen, FQuit>(&self, on_open: FOpen, on_quit: FQuit)
    where
        FOpen: Fn(),
        FQuit: Fn(),
    {
        // 每次轮询必须排空整个事件队列：鼠标悬停会刷入大量 `Move` 事件，
        // 若残留未取会导致真实点击延迟数秒才响应。
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.actions.open_item_id {
                on_open();
            } else if event.id == self.actions.quit_item_id {
                on_quit();
            }
        }

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            let open_requested = matches!(
                event,
                TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                }
            );
            if open_requested {
                on_open();
            }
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
        assert!(!state.is_flashing());
        state.trigger();
        assert!(state.is_flashing());

        let mut transitions = Vec::new();
        for _ in 0..20 {
            if let Some(on) = state.tick() {
                transitions.push(on);
            }
        }
        assert!(!state.is_flashing());
        assert_eq!(transitions.last().copied(), Some(false));
        assert!(transitions.contains(&false));
        assert!(transitions.contains(&true));

        state.trigger();
        assert!(state.cancel());
        assert!(!state.is_flashing());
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
