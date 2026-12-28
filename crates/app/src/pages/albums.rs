use gpui_kit::base::h_flex;
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use std::ops::Range;

use crate::components::common::marks;
use crate::components::layout::sidebar;
use crate::model::library::Album;

/// smallest width of a cover
const COVER: f32 = 148.;
const GAP: f32 = 18.;
const PADDING: f32 = 20.;

pub struct Albums {
  albums: Vec<Album>,
  scroll: UniformListScrollHandle,
}

impl Albums {
  pub fn new(albums: Vec<Album>) -> Self {
    Self {
      albums,
      scroll: UniformListScrollHandle::new(),
    }
  }
}

impl Render for Albums {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let width = f32::from(window.viewport_size().width - sidebar::WIDTH) - 2. * PADDING;
    let columns = ((width + GAP) / (COVER + GAP)).floor().max(1.);
    let cover = px(((width + GAP) / columns - GAP).floor());
    let columns = columns as usize;

    let grid = uniform_list(
      "albums",
      self.albums.len().div_ceil(columns),
      cx.processor(move |this, rows: Range<usize>, _, cx| {
        rows
          .map(|row| {
            let albums = this.albums.iter().skip(row * columns).take(columns);

            h_flex()
              .items_start()
              .gap(px(GAP))
              .px(px(PADDING))
              .pt(px(GAP))
              .children(albums.map(|album| tile(album, cover, cx)))
          })
          .collect()
      }),
    );

    div()
      .relative()
      .size_full()
      .vertical_scrollbar(&self.scroll)
      .child(grid.track_scroll(&self.scroll).size_full())
  }
}

fn tile(album: &Album, cover: Pixels, cx: &App) -> Stateful<Div> {
  div()
    .id(("album", u64::from(album.songs[0].0)))
    .role(Role::ListItem)
    .aria_label(format!("{}, {}", album.title, album.artist))
    .flex_none()
    .w(cover)
    .h(cover + px(45.))
    .line_height(px(18.))
    .child(
      div()
        .size(cover)
        .rounded(cx.theme().radius)
        .bg(cx.theme().muted),
    )
    .child(
      h_flex()
        .pt(px(7.))
        .gap(px(5.))
        .child(div().min_w_0().truncate().child(album.title.clone()))
        .when(album.explicit, |this| this.child(marks::explicit(cx)))
        .when(album.favorite, |this| this.child(marks::favorite(cx))),
    )
    .child(
      div()
        .truncate()
        .text_size(px(12.))
        .text_color(cx.theme().muted_foreground)
        .child(album.artist.clone()),
    )
}
