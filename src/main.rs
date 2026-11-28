mod agent;
mod auth;
mod cli;
mod session;
mod theme;
mod tools;
mod ui;

use clap::Parser;
use cli::{Cli, RunMode};
use gpui::*;
use ui::QuarkView;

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

    gpui_platform::application().run(move |cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![
                include_bytes!("../assets/fonts/GoogleSansFlex.ttf").as_slice().into(),
                include_bytes!("../assets/fonts/IntelOneMono-Regular.ttf").as_slice().into(),
                include_bytes!("../assets/fonts/IntelOneMono-Medium.ttf").as_slice().into(),
            ])
            .expect("failed to load bundled fonts");
        let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
        let cli = cli.clone();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Quark".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| QuarkView::new(cli, cx));
                view.focus_handle(cx).focus(window, cx);
                view
            },
        )
        .expect("failed to open window");
        cx.activate(true);
    });
}
