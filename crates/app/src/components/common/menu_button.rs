use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::accesskit::Action;
use gpui_kit::assets::IconName;
use gpui_kit::base::{Popover, h_flex, v_flex};
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, ThemeStyled};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

struct Menu {
  focus: FocusHandle,
  highlighted: Option<usize>,
}

pub fn menu_button(
  id: &'static str,
  button: Button,
  labels: Vec<&'static str>,
  current: usize,
  pick: impl Fn(usize, &mut App) + 'static,
  window: &mut Window,
  cx: &mut App,
) -> Popover {
  let menu = window.use_keyed_state((ElementId::from(id), "menu"), cx, |_, cx| Menu {
    focus: cx.focus_handle(),
    highlighted: None,
  });
  let opened = menu.clone();
  let focus = menu.read(cx).focus.clone();
  let button_bounds = Rc::new(Cell::new(Bounds::default()));
  let measured = button_bounds.clone();

  Popover::new(id)
    .anchor(Anchor::TopRight)
    .offset(px(4.))
    .track_focus(&focus)
    .on_position(move |_, button| measured.set(button))
    .on_open_change(move |_, _, cx| opened.update(cx, |menu, _| menu.highlighted = None))
    .trigger(button)
    .content(move |_, _, cx| {
      let popover = cx.entity();
      let released = popover.clone();
      let left = menu.clone();
      let choose = Rc::new(move |ix, window: &mut Window, cx: &mut App| {
        pick(ix, cx);
        popover.update(cx, |popover, cx| popover.dismiss(window, cx));
      });

      let highlighted = menu.read(cx).highlighted;
      let last = labels.len().saturating_sub(1);

      let items = labels.into_iter().enumerate().map(|(ix, label)| {
        let (menu, choose, press) = (menu.clone(), choose.clone(), choose.clone());

        h_flex()
          .id(ix)
          .role(Role::MenuItem)
          .aria_label(label)
          .aria_toggled((ix == current).into())
          .on_a11y_action(Action::Click, move |_, window, cx| press(ix, window, cx))
          .h(px(26.))
          .gap(px(4.))
          .px(px(8.))
          .rounded(px(4.))
          .when(highlighted == Some(ix), |this| {
            this
              .bg(cx.theme().accent)
              .text_color(cx.theme().accent_foreground)
          })
          .on_mouse_move(move |_, _, cx| highlight(&menu, Some(ix), cx))
          .on_mouse_up(MouseButton::Left, move |_, window, cx| {
            choose(ix, window, cx)
          })
          .child(match ix == current {
            true => Icon::new(IconName::Check).xsmall(),
            false => Icon::empty().xsmall(),
          })
          .child(label)
      });

      v_flex()
        .id("items")
        .role(Role::Menu)
        .track_focus(&focus)
        .popover_style(cx)
        .rounded(px(8.))
        .min_w(px(128.))
        .p(px(4.))
        .text_size(px(13.))
        .children(items)
        .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
        .on_hover(move |inside, _, cx| {
          if !inside {
            highlight(&left, None, cx);
          }
        })
        .on_mouse_up_out(MouseButton::Left, move |event, window, cx| {
          if !button_bounds.get().contains(&event.position) {
            released.update(cx, |popover, cx| popover.dismiss(window, cx));
          }
        })
        .on_key_down(
          move |event, window, cx| match (event.keystroke.key.as_str(), highlighted) {
            ("down", at) => highlight(&menu, Some(at.map_or(0, |ix| last.min(ix + 1))), cx),
            ("up", at) => highlight(&menu, Some(at.map_or(last, |ix| ix.saturating_sub(1))), cx),
            ("enter" | "space", Some(ix)) => choose(ix, window, cx),
            _ => {}
          },
        )
    })
}

fn highlight(menu: &Entity<Menu>, item: Option<usize>, cx: &mut App) {
  menu.update(cx, |menu, cx| {
    if menu.highlighted != item {
      menu.highlighted = item;
      cx.notify();
    }
  });
}
