use gpui::InteractiveElement;

#[cfg(target_os = "windows")]
use gpui::WindowControlArea;

#[cfg(not(target_os = "windows"))]
use gpui::MouseButton;

/// Marks an element as a draggable window titlebar area.
///
/// Windows drives the move through the non-client hit test. The element must
/// not install a GPUI mouse-down handler there: a handled `WM_NCLBUTTONDOWN`
/// is consumed before `DefWindowProc` can start the native drag loop.
pub trait WindowDragExt: Sized {
    fn window_drag_area(self) -> Self;
}

impl<T: InteractiveElement> WindowDragExt for T {
    fn window_drag_area(self) -> Self {
        #[cfg(target_os = "windows")]
        let element = self.window_control_area(WindowControlArea::Drag);

        #[cfg(not(target_os = "windows"))]
        let element = self
            .on_mouse_down(MouseButton::Left, |event, window, cx| {
                cx.stop_propagation();
                if event.click_count == 2 {
                    window.zoom_window();
                } else {
                    window.start_window_move();
                }
            })
            .on_mouse_down(MouseButton::Right, |event, window, cx| {
                cx.stop_propagation();
                window.show_window_menu(event.position);
            });

        element
    }
}
