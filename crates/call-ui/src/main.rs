//! WrenCall — a serverless P2P voice chat.
//!
//! The binary wires three moving parts together:
//! * the GPUI window (this crate),
//! * one `call-net` session thread per call attempt,
//! * one `call-audio` pipeline per active call.

mod state;
mod update;
mod widgets;

use gpui::{App, AppContext, Application, Bounds, WindowBounds, WindowOptions, px, size};

use state::AppState;

fn main() {
    // RUST_LOG=info (or debug) for the session internals.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    Application::new().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1000.), px(680.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|cx| AppState::new(cx)),
        )
        .unwrap();
        cx.activate(true);
    });
}
