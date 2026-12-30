use gpui_kit::base::h_flex;
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::InputState;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use std::ops::Range;

use crate::components::common::cover::cover;
use crate::components::common::empty::empty;
use crate::components::common::marks;
use crate::components::layout::sidebar;
use crate::model::library::{Album, Sort};

/// smallest width of a cover
const COVER: f32 = 148.;
const GAP: f32 = 18.;
const PADDING: f32 = 20.;

pub struct Albums {
  albums: Vec<Album>,
  /// albums that match the search, sorted
  shown: Vec<Album>,
  search: Entity<InputState>,
  text: SharedString,
  sort: Sort,
  scroll: UniformListScrollHandle,
}

impl Albums {
  pub fn new(albums: Vec<Album>, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));

    // its change event would leave out a syllable that is still being typed
    cx.observe(&search, |this, search, cx| {
      let text = search.read(cx).value();

      if text != this.text {
        this.text = text;
        this.update_shown(cx);
      }
    })
    .detach();

    let mut this = Self {
      albums,
      shown: Vec::new(),
      search,
      text: SharedString::default(),
      sort: Sort::Artist,
      scroll: UniformListScrollHandle::new(),
    };
    this.update_shown(cx);
    this
  }

  pub fn search(&self) -> Entity<InputState> {
    self.search.clone()
  }

  pub fn sort(&self) -> Sort {
    self.sort
  }

  pub fn sort_by(&mut self, sort: Sort, cx: &mut Context<Self>) {
    self.sort = sort;
    self.update_shown(cx);
  }

  fn update_shown(&mut self, cx: &mut Context<Self>) {
    let albums = self.albums.iter();
    self.shown = albums
      .filter(|album| album.matches(&self.text))
      .cloned()
      .collect();
    self
      .shown
      .sort_by_cached_key(|album| album.sort_key(self.sort));
    self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    cx.notify();
  }
}

impl Render for Albums {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    if self.shown.is_empty() {
      return empty("No Results", cx).into_any_element();
    }

    let width = f32::from(window.viewport_size().width - sidebar::WIDTH) - 2. * PADDING;
    let columns = ((width + GAP) / (COVER + GAP)).floor().max(1.);
    let size = px(((width + GAP) / columns - GAP).floor());
    let columns = columns as usize;

    let grid = uniform_list(
      "albums",
      self.shown.len().div_ceil(columns),
      cx.processor(move |this, rows: Range<usize>, _, cx| {
        rows
          .map(|row| {
            let albums = this.shown.iter().skip(row * columns).take(columns);

            h_flex()
              .items_start()
              .gap(px(GAP))
              .px(px(PADDING))
              .pt(px(GAP))
              .children(albums.map(|album| tile(album, size, cx)))
          })
          .collect()
      }),
    );

    div()
      .relative()
      .size_full()
      .vertical_scrollbar(&self.scroll)
      .child(grid.track_scroll(&self.scroll).size_full().pb(px(GAP)))
      .into_any_element()
  }
}

fn tile(album: &Album, size: Pixels, cx: &App) -> Stateful<Div> {
  div()
    .id(("album", u64::from(album.songs[0].0)))
    .role(Role::ListItem)
    .aria_label(format!("{}, {}", album.title, album.artist))
    .flex_none()
    .w(size)
    .h(size + px(45.))
    .line_height(px(18.))
    .child(cover(album.cover.clone(), size, cx))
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
