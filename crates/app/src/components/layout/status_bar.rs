use gpui_kit::component::ActiveTheme;
use gpui_kit::*;

#[derive(IntoElement)]
pub struct StatusBar;

impl RenderOnce for StatusBar {
  fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
    div()
      .h_6()
      .w_full()
      .bg(cx.theme().status_bar)
      .border_t_1()
      .border_color(cx.theme().status_bar_border)
  }
}
