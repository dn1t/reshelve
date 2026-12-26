use gpui_kit::component::ActiveTheme;
use gpui_kit::*;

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
  }
}
