use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::*;

use crate::components::common::empty::empty;
use crate::components::layout::{sidebar::Sidebar, status_bar::StatusBar, toolbar::Toolbar};
use crate::model::library::{Library, Playlist};
use crate::state::nav::{Nav, Page};

pub struct Shell {
  library: Option<Library>,
}

impl Shell {
  pub fn new(library: Option<Library>) -> Self {
    Self { library }
  }

  fn playlists(&self) -> Vec<Playlist> {
    match &self.library {
      Some(library) => library.playlists().to_vec(),
      None => Vec::new(),
    }
  }

  fn title(&self, page: Page) -> SharedString {
    match page {
      Page::Albums => "Albums".into(),
      Page::Artists => "Artists".into(),
      Page::Songs => "Songs".into(),
      Page::Playlist(id) => self
        .playlists()
        .into_iter()
        .find(|playlist| playlist.id == id)
        .map(|playlist| playlist.name)
        .unwrap_or_default(),
    }
  }

  fn status(&self) -> SharedString {
    match &self.library {
      Some(library) => format!(
        "{} albums, {} songs",
        library.albums().len(),
        library.songs().len()
      )
      .into(),
      None => SharedString::default(),
    }
  }
}

impl Render for Shell {
  fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let page = Nav::global(cx).read(cx).page();

    h_flex()
      .size_full()
      .items_stretch()
      .text_size(px(13.))
      .child(Sidebar::new(self.playlists()))
      .child(
        v_flex()
          .flex_1()
          .min_w_0()
          .child(Toolbar::new(self.title(page)))
          .child(
            div()
              .flex_1()
              .min_h_0()
              .child(empty("nothing here yet...", cx)),
          )
          .child(StatusBar::new(self.status())),
      )
  }
}
