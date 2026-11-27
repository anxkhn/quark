mod agent;
mod auth;
mod session;
mod theme;
mod tools;

use gpui::*;
use theme::Theme;

struct QuarkApp {
    theme: Theme,
}

impl Render for QuarkApp {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.bg)
            .text_color(t.text)
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .text_2xl()
                    .font_weight(FontWeight::BOLD)
                    .text_color(t.accent)
                    .child("Quark"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(t.muted)
                    .child("A coding agent inspired by pi"),
            )
    }
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1100.0), px(740.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Quark".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_, cx| cx.new(|_| QuarkApp { theme: Theme::dark() }),
        )
        .expect("failed to open window");
        cx.activate(true);
    });
}
