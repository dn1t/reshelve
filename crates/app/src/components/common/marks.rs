use gpui_kit::assets::IconName;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Icon};
use gpui_kit::*;

pub fn explicit(cx: &App) -> Stateful<Div> {
  let badge = include_bytes!("../../../icons/explicit.svg");

  mark("Explicit").child(
    Icon::empty()
      .data(badge)
      .size(px(10.))
      .text_color(cx.theme().muted_foreground),
  )
}

pub fn favorite(cx: &App) -> Stateful<Div> {
  mark("Favorite").child(
    Icon::new(IconName::StarFill)
      .size(px(11.))
      .text_color(cx.theme().sidebar_primary),
  )
}

fn mark(name: &'static str) -> Stateful<Div> {
  div()
    .id(name)
    .role(Role::Image)
    .aria_label(name)
    .flex_none()
    .tooltip(move |window, cx| Tooltip::new(name).build(window, cx))
}
