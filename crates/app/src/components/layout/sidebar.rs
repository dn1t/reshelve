use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Icon, StyledExt};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::components::common::drag_area::drag_area;
use crate::model::library::Playlist;
use crate::state::nav::{Nav, Page};

pub const WIDTH: Pixels = px(208.);

#[derive(IntoElement)]
pub struct Sidebar {
  playlists: Vec<Playlist>,
}

impl Sidebar {
  pub fn new(playlists: Vec<Playlist>) -> Self {
    Self { playlists }
  }
}

impl RenderOnce for Sidebar {
  fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
    let playlists: Vec<_> = self
      .playlists
      .into_iter()
      .map(|playlist| {
        let id = ("playlist", u64::from(playlist.id.0));
        let page = Page::Playlist(playlist.id);
        link(id, IconName::ListMusic, playlist.name, page, cx)
      })
      .collect();

    v_flex()
      .h_full()
      .w(WIDTH)
      .bg(cx.theme().sidebar)
      .border_r_1()
      .border_color(cx.theme().sidebar_border)
      .child(drag_area().flex_none().h(px(52.)).w_full())
      .child(
        v_flex()
          .flex_1()
          .min_h_0()
          .px(px(10.))
          .pb(px(12.))
          .child(heading("Library", cx))
          .child(link("albums", IconName::Disc, "Albums", Page::Albums, cx))
          .child(link(
            "artists",
            IconName::UserRound,
            "Artists",
            Page::Artists,
            cx,
          ))
          .child(link("songs", IconName::Music, "Songs", Page::Songs, cx))
          .when(!playlists.is_empty(), |this| {
            this
              .child(heading("Playlists", cx).pt(px(16.)))
              .children(playlists)
          })
          .overflow_y_scrollbar(),
      )
  }
}

fn heading(text: &'static str, cx: &App) -> Div {
  div()
    .flex_none()
    .px(px(8.))
    .pb(px(4.))
    .text_size(px(11.))
    .line_height(px(16.))
    .font_medium()
    .text_color(cx.theme().muted_foreground)
    .child(text)
}

fn link(
  id: impl Into<ElementId>,
  icon: IconName,
  name: impl Into<SharedString>,
  page: Page,
  cx: &App,
) -> Stateful<Div> {
  let name = name.into();
  let selected = Nav::global(cx).read(cx).page() == page;

  h_flex()
    .id(id)
    .role(Role::TreeItem)
    .aria_label(name.clone())
    .aria_selected(selected)
    .flex_none()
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
    .child(div().flex_1().min_w_0().truncate().child(name))
    .on_click(move |_, _, cx| Nav::global(cx).update(cx, |nav, cx| nav.go(page, cx)))
}
