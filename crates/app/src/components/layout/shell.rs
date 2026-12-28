use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::*;

use crate::components::common::empty::empty;
use crate::components::layout::{sidebar::Sidebar, status_bar::StatusBar, toolbar::Toolbar};
use crate::model::library::{Library, Playlist};
use crate::pages::albums::Albums;
use crate::state::nav::{Nav, Page};

pub struct Shell {
  library: Option<Library>,
  albums: Option<Entity<Albums>>,
}

impl Shell {
  pub fn new(library: Option<Library>, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let albums = match &library {
      Some(library) if !library.albums().is_empty() => {
        let albums = library.albums().to_vec();
        Some(cx.new(|cx| Albums::new(albums, window, cx)))
      }
      _ => None,
    };

    Self { library, albums }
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
    let (content, search) = match (page, &self.albums) {
      (Page::Albums, Some(albums)) => (
        albums.clone().into_any_element(),
        Some(albums.read(cx).search()),
      ),
      _ => (empty("nothing here yet...", cx).into_any_element(), None),
    };

    h_flex()
      .size_full()
      .items_stretch()
      .text_size(px(13.))
      .child(Sidebar::new(self.playlists()))
      .child(
        v_flex()
          .flex_1()
          .min_w_0()
          .child(Toolbar::new(self.title(page), search))
          .child(div().flex_1().min_h_0().child(content))
          .child(StatusBar::new(self.status())),
      )
  }
}
