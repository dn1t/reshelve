use gpui_kit::component::label::Label;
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
    cx.on_window_closed(|cx, _| cx.quit()).detach();

    open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| Shell)).detach_and_log_err(cx);
    cx.activate(true);
  });
}
