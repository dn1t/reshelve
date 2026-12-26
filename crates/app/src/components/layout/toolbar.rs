use gpui_kit::component::ActiveTheme;
use gpui_kit::*;

#[derive(IntoElement)]
pub struct Toolbar;

impl RenderOnce for Toolbar {
  fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
    div()
      .h(px(52.))
      .w_full()
      .bg(cx.theme().title_bar)
      .border_b_1()
      .border_color(cx.theme().title_bar_border)
  }
}
