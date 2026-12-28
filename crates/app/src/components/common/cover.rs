use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme, Icon};
use gpui_kit::*;
use std::sync::Arc;

pub fn cover(image: Option<Arc<Image>>, size: Pixels, cx: &App) -> Div {
  let theme = cx.theme();

  let content = match image {
    Some(image) => img(image)
      .size_full()
      .rounded(theme.radius)
      .object_fit(ObjectFit::Cover)
      .into_any_element(),
    // placeholder
    None => Icon::new(IconName::Music)
      .size(size * 0.3)
      .text_color(theme.muted_foreground.opacity(0.5))
      .into_any_element(),
  };

  let edge = div()
    .absolute()
    .inset_0()
    .rounded(theme.radius)
    .border_1()
    .border_color(theme.foreground.opacity(0.14));

  div()
    .relative()
    .flex()
    .flex_none()
    .items_center()
    .justify_center()
    .size(size)
    .rounded(theme.radius)
    .bg(theme.muted)
    .shadow_sm()
    .child(content)
    .child(edge)
}
