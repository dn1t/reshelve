use gpui_kit::component::{ActiveTheme, StyledExt};
use gpui_kit::*;

use crate::components::common::drag_area::drag_area;

#[derive(IntoElement)]
pub struct Toolbar {
  title: SharedString,
}

impl Toolbar {
  pub fn new(title: impl Into<SharedString>) -> Self {
    Self {
      title: title.into(),
    }
  }
}

impl RenderOnce for Toolbar {
  fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
    drag_area()
      .h_flex()
      .flex_none()
      .h(px(52.))
      .w_full()
      .px(px(14.))
      .bg(cx.theme().title_bar)
      .border_b_1()
      .border_color(cx.theme().title_bar_border)
      .child(
        div()
          .flex_1()
          .min_w_0()
          .truncate()
          .text_size(px(15.))
          .font_semibold()
          .child(self.title),
      )
  }
}
