use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::label::Label;
use gpui_kit::*;

use crate::components::layout::{sidebar::Sidebar, status_bar::StatusBar, toolbar::Toolbar};
use crate::model::library::Library;

pub struct Shell {
  library: Option<Library>,
}

impl Shell {
  pub fn new(library: Option<Library>) -> Self {
    Self { library }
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
  fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
    h_flex()
      .size_full()
      .items_stretch()
      .text_size(px(13.))
      .child(Sidebar)
      .child(
        v_flex()
          .flex_1()
          .min_w_0()
          .child(Toolbar)
          .child(div().flex_1().min_h_0().child(Label::new("Hello, world!")))
          .child(StatusBar::new(self.status())),
      )
  }
}
