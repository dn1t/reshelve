use gpui_kit::component::{Theme, ThemeRegistry, label::Label};
use gpui_kit::*;

struct Shell;

impl Render for Shell {
  fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
    div()
      .size_full()
      .flex()
      .items_center()
      .justify_center()
      .child(Label::new("Hello, world!"))
  }
}

fn main() {
  application().with_assets(assets::Assets).run(|cx| {
    init(cx);
    load_theme(cx);

    cx.on_window_closed(|cx, _| cx.quit()).detach();

    open_window(WindowOptions::default(), cx, |window, cx| {
      Theme::sync_system_appearance(Some(window), cx);
      window
        .observe_window_appearance(|window, cx| Theme::sync_system_appearance(Some(window), cx))
        .detach();

      cx.new(|_| Shell)
    })
    .detach_and_log_err(cx);
    cx.activate(true);
  });
}

fn load_theme(cx: &mut App) {
  cx.text_system()
    .add_fonts(vec![
      include_bytes!("../fonts/PretendardJP-Regular.otf")
        .as_slice()
        .into(),
      include_bytes!("../fonts/PretendardJP-Medium.otf")
        .as_slice()
        .into(),
      include_bytes!("../fonts/PretendardJP-SemiBold.otf")
        .as_slice()
        .into(),
    ])
    .expect("bundled fonts");

  ThemeRegistry::global_mut(cx)
    .load_themes_from_str(include_str!("../themes/reshelve.json"))
    .expect("bundled theme");

  let themes = ThemeRegistry::global(cx).themes();
  let light = themes["reshelve Light"].clone();
  let dark = themes["reshelve Dark"].clone();

  Theme::update(cx, |theme| {
    theme.light_theme = light;
    theme.dark_theme = dark;
  });
}
