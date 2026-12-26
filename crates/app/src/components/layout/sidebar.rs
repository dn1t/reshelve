use gpui_kit::component::ActiveTheme;
use gpui_kit::*;

use crate::components::common::drag_area::drag_area;

#[derive(IntoElement)]
pub struct Sidebar;

impl RenderOnce for Sidebar {
  fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
    div()
      .h_full()
      .w(px(208.))
      .bg(cx.theme().sidebar)
      .border_r_1()
      .border_color(cx.theme().sidebar_border)
      .child(drag_area().h(px(52.)).w_full())
  }
}
