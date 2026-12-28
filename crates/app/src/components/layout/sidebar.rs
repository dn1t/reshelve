use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{ActiveTheme, Icon, StyledExt};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::components::common::drag_area::drag_area;
use crate::state::nav::{Nav, Page};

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
      .child(drag_area().h(px(52.)).w_full())
      .child(
        v_flex()
          .px(px(10.))
          .child(heading("Library", cx))
          .child(link(IconName::Disc, "Albums", Page::Albums, cx))
          .child(link(IconName::UserRound, "Artists", Page::Artists, cx))
          .child(link(IconName::Music, "Songs", Page::Songs, cx)),
      )
  }
}

fn heading(text: &'static str, cx: &App) -> Div {
  div()
    .px(px(8.))
    .pb(px(4.))
    .text_size(px(11.))
    .line_height(px(16.))
    .font_medium()
    .text_color(cx.theme().muted_foreground)
    .child(text)
}

fn link(icon: IconName, name: &'static str, page: Page, cx: &App) -> Stateful<Div> {
  let selected = Nav::global(cx).read(cx).page() == page;

  h_flex()
    .id(name)
    .role(Role::TreeItem)
    .aria_label(name)
    .aria_selected(selected)
    .h(px(28.))
    .px(px(8.))
    .gap(px(7.))
    .rounded(cx.theme().radius)
    .when(selected, |this| this.bg(cx.theme().sidebar_accent))
    .child(
      Icon::new(icon)
        .size_4()
        .text_color(cx.theme().sidebar_primary),
    )
    .child(name)
    .on_click(move |_, _, cx| Nav::global(cx).update(cx, |nav, cx| nav.go(page, cx)))
}
