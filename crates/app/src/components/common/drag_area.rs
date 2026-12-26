use gpui_kit::*;

pub fn drag_area() -> Div {
  div()
    .window_control_area(WindowControlArea::Drag)
    .on_mouse_down(MouseButton::Left, |event, window, _| {
      if window.default_prevented() {
        return;
      }

      if event.click_count == 2 {
        window.titlebar_double_click();
      } else {
        window.start_window_move();
      }
    })
}
