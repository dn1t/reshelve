use gpui_kit::base::h_flex;
use gpui_kit::component::ActiveTheme;
use gpui_kit::*;

/// what a page shows when it has no content
pub fn empty(text: impl Into<SharedString>, cx: &App) -> Div {
  h_flex()
    .size_full()
    .justify_center()
    .text_size(px(15.))
    .text_color(cx.theme().muted_foreground)
    .child(text.into())
}
