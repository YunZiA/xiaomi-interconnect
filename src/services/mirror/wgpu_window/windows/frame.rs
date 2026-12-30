//! Win32 无边框透明投屏窗口样式、DWM 去外框配置、最大化工作区裁剪与拖动辅助。
//!
//! 非客户区由 `WM_NCCALCSIZE` 清零，系统边框/标题栏/外圆角全部关闭，
//! 仅保留着色器自绘的圆角手机壳与 DirectComposition 每像素透明合成。

use super::super::geometry::{compute_initial_window_geometry, compute_window_size_for_aspect};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
    DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowRect, IsIconic, IsZoomed, PostMessageW, SetWindowPos, HTCAPTION,
    MINMAXINFO, SM_CXSCREEN, SM_CYSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, WINDOW_EX_STYLE, WINDOW_STYLE, WM_NCLBUTTONDOWN, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_NOREDIRECTIONBITMAP, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

/// 最小窗口宽高（物理像素）。竖屏视频可能比客户区更窄，顶栏另按可见外壳宽度缩放。
const MIN_WINDOW_WIDTH: i32 = 220;
const MIN_WINDOW_HEIGHT: i32 = 220;

/// 无标题栏、支持八向缩放与任务栏/贴靠行为的基础窗口样式；初始保持隐藏，首帧渲染后再显示。
pub(super) fn style() -> WINDOW_STYLE {
    WS_POPUP
        | WS_THICKFRAME
        | WS_SYSMENU
        | WS_MINIMIZEBOX
        | WS_MAXIMIZEBOX
        | WS_CLIPCHILDREN
        | WS_CLIPSIBLINGS
}

/// 扩展样式：在任务栏独立显示，且关闭 GDI 重定向位图以配合 DirectComposition 透明合成。
pub(super) fn ex_style() -> WINDOW_EX_STYLE {
    WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP
}

/// 关闭 DWM 非客户区渲染、系统外圆角裁切与 1px 外边框，并刷新非客户区缓存。
///
/// Windows 10 不支持 `DWMWA_WINDOW_CORNER_PREFERENCE` / `DWMWA_BORDER_COLOR` 时静默忽略错误。
pub(super) fn configure_frameless_shell(hwnd: HWND) {
    let ncrp = DWMNCRP_DISABLED;
    let corner = DWMWCP_DONOTROUND;
    let border_color = DWMWA_COLOR_NONE;
    // SAFETY: `hwnd` 为当前线程创建的有效 Win32 窗口句柄，传入的三个属性指针均指向栈上
    // 4 字节 POD 值，长度与 Win32 DWM API 契约严格一致。
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            std::ptr::from_ref(&ncrp).cast(),
            std::mem::size_of_val(&ncrp) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::from_ref(&corner).cast(),
            std::mem::size_of_val(&corner) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            std::ptr::from_ref(&border_color).cast(),
            std::mem::size_of_val(&border_color) as u32,
        );
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 处理 `WM_GETMINMAXINFO`：限制最小尺寸并让 `WS_POPUP` 最大化时严格贴合当前显示器工作区，不遮挡任务栏。
pub(super) fn apply_minmax_info(hwnd: HWND, info: &mut MINMAXINFO) {
    info.ptMinTrackSize.x = MIN_WINDOW_WIDTH;
    info.ptMinTrackSize.y = MIN_WINDOW_HEIGHT;
    let mut monitor = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `hwnd` 为当前有效窗口句柄，`monitor.cbSize` 已按 Win32 契约初始化。
    let ok = unsafe {
        let handle = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(handle, &mut monitor).as_bool()
    };
    if ok {
        let work = monitor.rcWork;
        let full = monitor.rcMonitor;
        info.ptMaxPosition.x = work.left - full.left;
        info.ptMaxPosition.y = work.top - full.top;
        info.ptMaxSize.x = work.right - work.left;
        info.ptMaxSize.y = work.bottom - work.top;
    }
}

/// 处理 `WM_NCCALCSIZE` 最大化溢出：将客户区收缩到当前显示器工作区，防止上下控制栏被裁切。
pub(super) fn adjust_maximized_client_rect(hwnd: HWND, rect: &mut RECT) {
    // SAFETY: `hwnd` 为当前有效窗口句柄，`IsZoomed` 与 `GetMonitorInfoW` 均在所属 UI 线程执行。
    unsafe {
        if !IsZoomed(hwnd).as_bool() {
            return;
        }
        let mut monitor = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let handle = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(handle, &mut monitor).as_bool() {
            *rect = monitor.rcWork;
        }
    }
}

fn screen_size() -> (u32, u32) {
    // SAFETY: `GetSystemMetrics` 为无前置条件的 Win32 只读屏幕尺寸查询。
    unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN).max(0) as u32,
            GetSystemMetrics(SM_CYSCREEN).max(0) as u32,
        )
    }
}

pub(super) fn initial_bounds(aspect: f32) -> (i32, i32, i32, i32) {
    let (sw, sh) = screen_size();
    let (width, height, x, y) = compute_initial_window_geometry(sw, sh, aspect);
    // `WM_NCCALCSIZE` 将非客户区清零后，窗口外尺寸与客户区严格 1:1 相等，不再叠加系统边框厚度。
    (x, y, width as i32, height as i32)
}

/// 旋转时由 `WM_SIZE` 同步实际客户区和交换链，避免仅改纹理后命中坐标错位。
pub(super) fn resize_for_aspect(hwnd: HWND, aspect: f32) {
    // SAFETY: `hwnd` 为当前 Win32 窗口线程持有的有效窗口句柄，`monitor` 已填写 `cbSize` 字段，
    // 所有 Win32 布局查询与 `SetWindowPos` 均在窗口所属 UI 线程执行。
    unsafe {
        if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return;
        }
        let mut monitor = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut window = RECT::default();
        let handle = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(handle, &mut monitor).as_bool()
            || GetWindowRect(hwnd, &mut window).is_err()
        {
            return;
        }
        let work = monitor.rcWork;
        let sw = work.right - work.left;
        let sh = work.bottom - work.top;
        let (width, height) = compute_window_size_for_aspect(sw as u32, sh as u32, aspect, 1.0);
        // 竖转横后优先保持原位置，仅在越出当前显示器工作区时移动。
        let width = (width as i32).min(sw);
        let height = (height as i32).min(sh);
        let _ = SetWindowPos(
            hwnd,
            None,
            window.left.clamp(work.left, work.right - width),
            window.top.clamp(work.top, work.bottom - height),
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// `WM_NCLBUTTONDOWN` 需要屏幕坐标，副屏位于主屏左上时两个分量都可能为负。
pub(super) fn start_drag(hwnd: HWND, mut point: POINT) {
    // SAFETY: `hwnd` 为当前线程有效窗口句柄，`&mut point` 为栈上坐标，转换为屏幕坐标后向同一窗口投递 `WM_NCLBUTTONDOWN`。
    unsafe {
        if ClientToScreen(hwnd, &mut point).as_bool() {
            let packed = (point.x as u16 as u32) | ((point.y as u16 as u32) << 16);
            let _ = PostMessageW(
                Some(hwnd),
                WM_NCLBUTTONDOWN,
                WPARAM(HTCAPTION as usize),
                LPARAM(packed as isize),
            );
        }
    }
}
