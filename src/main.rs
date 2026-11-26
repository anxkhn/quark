use gpui::*;

struct QuarkApp;

impl Render for QuarkApp {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x1b1a23))
            .text_color(rgb(0xe2e3e8))
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .text_2xl()
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(0xb88ce8))
                    .child("Quark"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0xa4a6b3))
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
            |_, cx| cx.new(|_| QuarkApp),
        )
        .expect("failed to open window");
        cx.activate(true);
    });
}
