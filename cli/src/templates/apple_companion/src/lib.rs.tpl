//! Native companion crate for {{ ctx.app_display_name }}.

#[cfg(feature = "dev")]
use waterui_dylib as _;

use waterui::app::{App, AppMenuBar, Windows};
use waterui::env::Environment;

fn app(env: Environment) -> App<impl Windows, impl AppMenuBar> {
    {{ ctx.crate_name_ident() }}::app(env)
}

#[cfg(target_vendor = "apple")]
waterui_apple::export_app!(app);
