use gpui_kit::accesskit::Action;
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
  fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
    let drag = window.use_keyed_state("sidebar-drag", cx, |_, _| None);
    let (up, up_out) = (drag.clone(), drag.clone());

    let playlists: Vec<_> = self
      .playlists
      .into_iter()
      .map(|playlist| {
        let id = ("playlist", u64::from(playlist.id.0));
        let page = Page::Playlist(playlist.id);
        link(id, IconName::ListMusic, playlist.name, page, &drag, cx)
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
          .child(link(
            "albums",
            IconName::Disc,
            "Albums",
            Page::Albums,
            &drag,
            cx,
          ))
          .child(link(
            "artists",
            IconName::UserRound,
            "Artists",
            Page::Artists,
            &drag,
            cx,
          ))
          .child(link(
            "songs",
            IconName::Music,
            "Songs",
            Page::Songs,
            &drag,
            cx,
          ))
          .when(!playlists.is_empty(), |this| {
            this
              .child(heading("Playlists", cx).pt(px(16.)))
              .children(playlists)
          })
          .on_mouse_up(MouseButton::Left, move |_, _, cx| {
            if let Some(page) = up.update(cx, |drag, _| drag.take()) {
              go(page, cx);
            }
          })
          .on_mouse_up_out(MouseButton::Left, move |_, _, cx| up_out.write(cx, None))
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
  drag: &Entity<Option<Page>>,
  cx: &App,
) -> Stateful<Div> {
  let name = name.into();
  let (down, over) = (drag.clone(), drag.clone());
  let current = Nav::global(cx).read(cx).page();
  let filled = page == drag.read(cx).unwrap_or(current);

  h_flex()
    .id(id)
    .role(Role::TreeItem)
    .aria_label(name.clone())
    .aria_selected(page == current)
    .flex_none()
    .h(px(28.))
    .px(px(8.))
    .gap(px(7.))
    .rounded(cx.theme().radius)
    .when(filled, |this| this.bg(cx.theme().sidebar_accent))
    .child(
      Icon::new(icon)
        .size_4()
        .text_color(cx.theme().sidebar_primary),
    )
    .child(div().flex_1().min_w_0().truncate().child(name))
    .on_a11y_action(Action::Click, move |_, _, cx| go(page, cx))
    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
      down.write(cx, Some(page))
    })
    .on_hover(move |inside, _, cx| match (*over.read(cx), *inside) {
      (Some(_), true) => over.write(cx, Some(page)),
      (Some(dragged), false) if dragged == page => over.write(cx, Some(current)),
      _ => {}
    })
}

fn go(page: Page, cx: &mut App) {
  Nav::global(cx).update(cx, |nav, cx| nav.go(page, cx));
}
