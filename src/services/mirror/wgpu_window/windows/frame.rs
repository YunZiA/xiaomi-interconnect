//! 保留 Win32 的原生调整大小边框，标题栏和窗口按钮由投屏渲染器绘制。

use super::super::geometry::{compute_initial_window_geometry, compute_window_size_for_aspect};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, GetSystemMetrics, GetWindowRect, IsIconic, IsZoomed, PostMessageW,
    SetWindowPos, HTCAPTION, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOZORDER,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_NCLBUTTONDOWN, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP,
    WS_SYSMENU, WS_THICKFRAME, WS_VISIBLE,
};

pub(super) fn style() -> WINDOW_STYLE {
    WS_POPUP | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_VISIBLE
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

fn outer_size(width: u32, height: u32) -> (i32, i32) {
    let mut rect = RECT {
        right: width as i32,
        bottom: height as i32,
        ..Default::default()
    };
    // SAFETY: `&mut rect` 为有效栈上 `RECT`，`AdjustWindowRectEx` 仅按窗口样式调整其边界字段。
    unsafe {
        let _ = AdjustWindowRectEx(&mut rect, style(), false, WINDOW_EX_STYLE::default());
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

pub(super) fn initial_bounds(aspect: f32) -> (i32, i32, i32, i32) {
    let (sw, sh) = screen_size();
    let (width, height, x, y) = compute_initial_window_geometry(sw, sh, aspect);
    let (width, height) = outer_size(width, height);
    (x, y, width, height)
}

/// 旋转时由 WM_SIZE 同步实际客户区和交换链，避免仅改纹理后命中坐标错位。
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
        let (width, height) = outer_size(width, height);
        // 竖转横后优先保持原位置，仅在越出当前显示器工作区时移动。
        let width = width.min(sw);
        let height = height.min(sh);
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

/// WM_NCLBUTTONDOWN 需要屏幕坐标，副屏位于主屏左上时两个分量都可能为负。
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
