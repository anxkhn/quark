mod agent;
mod auth;
mod cli;
mod session;
mod theme;
mod tools;

use clap::Parser;
use cli::{Cli, RunMode};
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
    let cli = Cli::parse();
    if cli.effective_mode() != RunMode::Interactive {
        let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
        if let Err(err) = rt.block_on(cli::run_headless(cli)) {
            eprintln!("Error: {err:#}");
            std::process::exit(1);
        }
        return;
    }

    let initial_theme = Theme::by_name(&cli.theme);
    gpui_platform::application().run(move |cx: &mut App| {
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
            move |_, cx| cx.new(|_| QuarkApp { theme: initial_theme }),
        )
        .expect("failed to open window");
        cx.activate(true);
    });
}
