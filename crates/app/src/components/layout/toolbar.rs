use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, Icon, Sizable, StyledExt};
use gpui_kit::*;

use crate::components::common::drag_area::drag_area;

#[derive(IntoElement)]
pub struct Toolbar {
  title: SharedString,
  search: Option<Entity<InputState>>,
}

impl Toolbar {
  pub fn new(title: impl Into<SharedString>, search: Option<Entity<InputState>>) -> Self {
    Self {
      title: title.into(),
      search,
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
      .children(self.search.map(|search| search_field(&search, cx)))
  }
}

fn search_field(search: &Entity<InputState>, cx: &App) -> Div {
  let icon = Icon::new(IconName::Search)
    .size(px(13.))
    .mb(px(1.))
    .text_color(cx.theme().muted_foreground);

  div()
    .flex_none()
    .w(px(190.))
    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
    .child(
      Input::new(search)
        .small()
        .min_h(px(28.))
        // moves the text down by half a pixel, the icon's margin keeps it in place
        .pt(px(3.))
        .gap(px(6.))
        .text_size(px(13.))
        .aria_label("Search")
        .prefix(icon)
        .cleanable(true),
    )
}
