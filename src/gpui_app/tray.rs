//! Unified cross-platform system tray implementation using `tray-icon`.

use anyhow::Result;
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

pub struct TrayActions {
    pub open_item_id: tray_icon::menu::MenuId,
    pub quit_item_id: tray_icon::menu::MenuId,
}

pub struct AppTrayManager {
    _tray: TrayIcon,
    actions: TrayActions,
}

impl AppTrayManager {
    pub fn init() -> Result<Self> {
        // Windows keeps Win32 popup menus light unless the process opts into
        // dark mode; do it before the menu is created.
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

        let icon = load_tray_icon()?;

        let tray = TrayIconBuilder::new()
            .with_id("xiaomi-interconnect-tray")
            .with_menu(Box::new(menu))
            // Left click belongs to "open the window"; only the right button
            // should pop the tray menu.
            .with_menu_on_left_click(false)
            .with_tooltip("小米互联")
            .with_icon(icon)
            .build()?;

        Ok(Self { _tray: tray, actions })
    }

    pub fn poll_events<FOpen, FQuit>(&self, on_open: FOpen, on_quit: FQuit)
    where
        FOpen: Fn(),
        FQuit: Fn(),
    {
        // Drain the whole queue every tick: hover movement floods it with
        // `Move` events, and leaving them queued pushes a real click seconds
        // into the future.
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.actions.open_item_id {
                on_open();
            } else if event.id == self.actions.quit_item_id {
                on_quit();
            }
        }

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            let open_requested = match event {
                TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                } => true,
                _ => false,
            };
            if open_requested {
                on_open();
            }
        }
    }
}

/// Opts this process into the Windows dark-mode menu renderer.
///
/// Native popup menus (including the shell-drawn tray context menu) are always
/// rendered light unless the process calls the undocumented
/// `uxtheme!SetPreferredAppMode`/`FlushMenuThemes` ordinals; `AllowDark` (1)
/// makes them follow the Windows app theme instead of forcing a colour.
#[cfg(target_os = "windows")]
fn enable_system_dark_menus() {
    use windows::core::{PCSTR, s};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

    // Undocumented ordinals, stable since Windows 10 1809.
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

fn load_tray_icon() -> Result<Icon> {
    let bytes = super::assets::embedded_bytes("app_icon.png")
        .ok_or_else(|| anyhow::anyhow!("embedded app_icon.png missing"))?;
    let img = image::load_from_memory(bytes.as_ref())?;
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    Icon::from_rgba(rgba.into_raw(), w, h).map_err(Into::into)
}
