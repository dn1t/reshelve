use gpui_kit::App;
use gpui_kit::component::{Theme, ThemeRegistry};

pub fn load(cx: &mut App) {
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
