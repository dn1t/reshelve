use gpui_kit::base::h_flex;
use gpui_kit::component::ActiveTheme;
use gpui_kit::*;

#[derive(IntoElement)]
pub struct StatusBar {
  text: SharedString,
}

impl StatusBar {
  pub fn new(text: impl Into<SharedString>) -> Self {
    Self { text: text.into() }
  }
}

impl RenderOnce for StatusBar {
  fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
    h_flex()
      .h_6()
      .w_full()
      .px(px(14.))
      .bg(cx.theme().status_bar)
      .border_t_1()
      .border_color(cx.theme().status_bar_border)
      .text_size(px(11.))
      .text_color(cx.theme().muted_foreground)
      .child(self.text)
  }
}
