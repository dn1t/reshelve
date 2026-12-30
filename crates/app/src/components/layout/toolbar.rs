use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme, Icon, Sizable, StyledExt};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::components::common::drag_area::drag_area;
use crate::model::library::Sort;
use crate::pages::albums::Albums;

#[derive(IntoElement)]
pub struct Toolbar {
  title: SharedString,
  albums: Option<Entity<Albums>>,
}

impl Toolbar {
  pub fn new(title: impl Into<SharedString>, albums: Option<Entity<Albums>>) -> Self {
    Self {
      title: title.into(),
      albums,
    }
  }
}

impl RenderOnce for Toolbar {
  fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
    drag_area()
      .h_flex()
      .flex_none()
      .h(px(52.))
      .w_full()
      .gap(px(8.))
      .px(px(14.))
      .bg(cx.theme().title_bar)
      .border_b_1()
      .border_color(cx.theme().title_bar_border)
      .child(
        div()
          .flex_1()
          .min_w_0()
          .truncate()
          .text_size(px(15.))
          .font_semibold()
          .child(self.title),
      )
      .when_some(self.albums, |this, albums| {
        let search = albums.read(cx).search();
        this
          .child(sort_button(albums, cx))
          .child(search_field(&search, cx))
      })
  }
}

fn sort_button(albums: Entity<Albums>, cx: &App) -> Div {
  let sort = albums.read(cx).sort();
  let icon = Icon::new(IconName::ArrowUpDown).text_color(cx.theme().muted_foreground);
  // no hover color, like the sidebar links
  let colors = ButtonCustomVariant::new(cx).active(cx.theme().sidebar_accent);

  let button = Button::new("sort")
    .custom(colors)
    .small()
    .size(px(26.))
    .icon(icon)
    .tooltip(format!("Sort by {}", sort.label()))
    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
      Sort::ALL.into_iter().fold(menu, |menu, by| {
        let albums = albums.clone();
        let item = PopupMenuItem::element(move |_, _| div().text_size(px(13.)).child(by.label()))
          .accessibility_label(by.label())
          .checked(by == sort)
          .on_click(move |_, _, cx| albums.update(cx, |albums, cx| albums.sort_by(by, cx)));

        menu.item(item)
      })
    });

  div()
    .flex_none()
    .border_1()
    .border_color(cx.theme().input)
    .rounded(cx.theme().radius)
    .child(button)
}

fn search_field(search: &Entity<InputState>, cx: &App) -> Div {
  let icon = Icon::new(IconName::Search)
    .size(px(13.))
    .mb(px(1.))
    .text_color(cx.theme().muted_foreground);

  div()
    .flex_none()
    .w(px(190.))
    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
    .child(
      Input::new(search)
        .small()
        .min_h(px(28.))
        // moves the text down by half a pixel, the icon's margin keeps it in place
        .pt(px(3.))
        .gap(px(6.))
        .text_size(px(13.))
        .aria_label("Search")
        .prefix(icon)
        .cleanable(true),
    )
}
