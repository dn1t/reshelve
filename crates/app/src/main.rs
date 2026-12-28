use gpui_kit::component::Theme;
use gpui_kit::*;

use crate::components::layout::shell::Shell;
use crate::model::demo;
use crate::state::nav::Nav;

mod assets;
mod components;
mod model;
mod pages;
mod state;
mod theme;

fn main() {
  let library = std::env::args()
    .any(|arg| arg == "--sample")
    .then(demo::library);

  application().with_assets(assets::AppAssets).run(move |cx| {
    init(cx);
    theme::load(cx);
    Nav::init(cx);

    cx.on_window_closed(|cx, _| cx.quit()).detach();

    open_window(window_options(cx), cx, move |window, cx| {
      Theme::sync_system_appearance(Some(window), cx);
      window
        .observe_window_appearance(|window, cx| Theme::sync_system_appearance(Some(window), cx))
        .detach();

      cx.new(|cx| Shell::new(library, window, cx))
    })
    .detach_and_log_err(cx);
    cx.activate(true);
  });
}

fn window_options(cx: &App) -> WindowOptions {
  let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);

  WindowOptions {
    window_bounds: Some(WindowBounds::Windowed(bounds)),
    titlebar: Some(TitlebarOptions {
      appears_transparent: true,
      traffic_light_position: Some(point(px(18.), px(19.))),
      ..Default::default()
    }),
    window_min_size: Some(size(px(1040.), px(640.))),
    app_owns_titlebar_drag: true,
    ..Default::default()
  }
}
