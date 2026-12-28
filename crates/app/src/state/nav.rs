use amlib::PlaylistId;
use gpui_kit::{App, AppContext, Context, Entity, Global};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
  Albums,
  Artists,
  Songs,
  Playlist(PlaylistId),
}

pub struct Nav {
  page: Page,
}

struct GlobalNav(Entity<Nav>);

impl Global for GlobalNav {}

impl Nav {
  pub fn init(cx: &mut App) {
    let nav = cx.new(|_| Self { page: Page::Albums });
    cx.set_global(GlobalNav(nav));
  }

  pub fn global(cx: &App) -> Entity<Self> {
    cx.global::<GlobalNav>().0.clone()
  }

  pub fn page(&self) -> Page {
    self.page
  }

  pub fn go(&mut self, page: Page, cx: &mut Context<Self>) {
    self.page = page;
    cx.notify();
  }
}
