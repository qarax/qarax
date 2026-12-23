//! The qarax UI: one GPUI app that runs natively on the desktop and as
//! WebAssembly in the browser.

mod api;
mod assets;
mod connection;
mod find;
mod format;
mod http;
mod live;
mod pages;
mod palette;
mod shell;
mod sign_in;
mod store;
mod theme;
mod widgets;

pub use api::Api;
pub use assets::{Assets, load_fonts};
pub use connection::{Connection, SignIn};
pub use shell::{Route, Shell, init};
pub use store::Store;
pub use theme::{Appearance, Theme};

use gpui::{
    App, AppContext as _, Application, Bounds, QuitMode, TaskExt as _, TitlebarOptions,
    WindowAppearance, WindowBounds, WindowDecorations, WindowOptions, px, size,
};

/// Opens the UI's window on `app`, talking to the control plane `connection`
/// names.
pub fn run(app: Application, connection: Connection) {
    http::with_client(app)
        .with_assets(Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            if let Err(error) = load_fonts(cx) {
                log::error!("the UI's fonts didn't load: {error:#}");
                cx.quit();
                return;
            }
            cx.set_global(Theme::new(Appearance::System, WindowAppearance::Light));
            init(cx);
            let store = cx.new(|cx| Store::new(Api::new(connection, cx.http_client()), cx));
            let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("qarax".into()),
                        appears_transparent: true,
                        traffic_light_position: Some(gpui::point(px(14.), px(18.))),
                    }),
                    window_decorations: Some(WindowDecorations::Client),
                    app_id: Some("qarax".into()),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| Shell::new(store, Route::Overview, window, cx)),
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
