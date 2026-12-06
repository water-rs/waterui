//! The web view, serving a bundled page through its local asset origin.

use waterui::prelude::*;
use waterui::preview;
use waterui::webview::WebView;
use waterui::webview::assets::{AssetRequest, AssetResponse};

/// The page the web view case shows.
const WELCOME: &str = include_str!("welcome.html");

/// The `web_view` case `bundled-page`.
#[preview(component = waterui::catalog::web_view, variant = "bundled-page")]
pub fn web_view_bundled_page() -> impl View {
    WebView::open_assets(
        |request: &AssetRequest| match request.path().as_str() {
            "/index.html" => AssetResponse::ok("text/html; charset=utf-8", WELCOME.into()),
            _ => AssetResponse::not_found(),
        },
        "index.html",
    )
    .size(360.0, 200.0)
}
