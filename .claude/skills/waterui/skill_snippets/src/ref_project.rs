//! Snippets from `.claude/skills/waterui/references/project.md`, in file order.
//! Transcription conventions are documented in the crate README.
//!
//! project.md is mostly shell and TOML; it has five rust blocks.

use waterui::prelude::*;

/// Glue: the root view `App::new(env).window(Window::new("My App", root_view))` refers to.
fn root_view() -> impl View {
    text("root")
}

/// Glue: the app-wide state the second block clones into the builder.
#[derive(Clone)]
pub struct AppState;

impl AppState {
    fn new() -> Self {
        Self
    }
}

fn content(_state: AppState) -> impl View {
    text("content")
}

// ---------------------------------------------------------------------------
// project.md § "## Project shape" — rust block 1/5
// ---------------------------------------------------------------------------
pub mod project_block_01 {
    use super::root_view;

    use waterui::app::{App, Windows};
    use waterui::prelude::*;

    pub fn app(env: Environment) -> App<impl Windows> {
        App::new(env).window(Window::new("My App", root_view))
    }
}

// ---------------------------------------------------------------------------
// project.md § "## Project shape" — rust block 2/5
// ---------------------------------------------------------------------------
pub mod project_block_02 {
    use super::{AppState, content};
    use waterui::app::{App, Windows};
    use waterui::prelude::*;

    pub fn app(env: Environment) -> App<impl Windows> {
        let state = AppState::new();
        App::new(env).window(Window::new("My App", move || content(state.clone())))
    }
}

// ---------------------------------------------------------------------------
// project.md § "## Permissions: declaring and requesting" — rust block 3/5
// ---------------------------------------------------------------------------
pub fn project_block_03() -> impl View {
    let granted = Binding::bool(false);

    use waterkit_permission::{Permission, PermissionStatus, check, request};

    button("Enable microphone")
        .action_async(|State(granted): State<Binding<bool>>| async move {
            let status = check(Permission::Microphone).await; // infallible
            let status = if matches!(status, PermissionStatus::Granted) {
                status
            } else {
                match request(Permission::Microphone).await {
                    // fallible: Result
                    Ok(s) => s,
                    Err(_) => return,
                }
            };
            granted.set(matches!(status, PermissionStatus::Granted));
        })
        .state(&granted)
}

// ---------------------------------------------------------------------------
// project.md § "## Home-screen widgets" — rust block 4/5
// Needs `waterui`'s `widgets` feature (outside `all`); the harness Cargo.toml
// must enable it for this module to compile.
// ---------------------------------------------------------------------------
pub mod project_block_04 {
    use waterui::log::info;
    use waterui::prelude::*;
    use waterui::widgets::*;

    #[waterui::widget_intent(name = "Mark done")]
    pub struct MarkDone {
        id: u32,
    }

    impl WidgetIntent for MarkDone {
        fn perform(self, store: &WidgetStore) {
            let completed: u32 = store.get("completed").unwrap_or(0);
            let _ = store.set("completed", &(completed + 1));
            info!("done {}", self.id);
        }
    }

    #[waterui::widget(name = "Tasks", description = "Open tasks", families = [systemSmall, systemMedium])]
    pub fn tasks(context: WidgetContext) -> impl WidgetContent {
        use waterui::widgets::prelude::*;

        let completed: u32 = context.shared_store().get("completed").unwrap_or(0);
        let header = if context.family() == WidgetFamily::SystemSmall {
            text(format!("Completed: {completed}")).headline()
        } else {
            text(format!("Completed: {completed}")).title()
        };
        vstack((
            header,
            spacer(),
            text(Date::now()).relative(),
            intent(
                &MarkDone { id: 1 },
                image_system("checkmark.circle.fill").a11y_label("Mark done"),
            ),
        ))
        .alignment(HorizontalAlignment::Leading)
        .padding()
        .background(Color::ACCENT)
    }

    pub fn app_view_alongside_widgets() -> impl View {
        vstack((text("Tasks"), spacer())).padding()
    }

    pub fn update_from_app() {
        if let Ok(store) = shared_store() {
            let _ = store.set("completed", &5_u32);
        }
        reload("tasks");
        reload_all();
    }
}

// ---------------------------------------------------------------------------
// project.md § "## Platforms and backends" (prose)
// `waterui-apple` (`AppleContent`, `AppleMount`, `AppleView`),
// `waterui-apple-os` (`apple_available!`), and Android-only `hydrolysis`
// (`AndroidContent`, `AndroidMount`, `AndroidView`) are backend/OS-specific
// types not linked into this cross-platform compile gate (README rule 6).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// project.md § "## Logging and debugging" — rust block 5/5
// ---------------------------------------------------------------------------
pub fn project_block_05() {
    use waterui::log::{debug, info};

    let value = 42_i32;

    debug!(?value, "recomputed layout");
    info!("saved");
}
