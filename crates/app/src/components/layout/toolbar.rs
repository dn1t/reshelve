use gpui_kit::component::ActiveTheme;
use gpui_kit::*;

use crate::components::common::drag_area::drag_area;

#[derive(IntoElement)]
pub struct Toolbar;

impl RenderOnce for Toolbar {
  fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
    drag_area()
      .h(px(52.))
      .w_full()
      .bg(cx.theme().title_bar)
      .border_b_1()
      .border_color(cx.theme().title_bar_border)
  }
}
