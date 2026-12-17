//! Snippets from `.claude/skills/waterui/SKILL.md`, in file order.
//!
//! Transcription conventions are documented once, in the crate README.

use waterui::prelude::*;

// ---------------------------------------------------------------------------
// SKILL.md § "## Quick start" — rust block 8/18
//
// At module scope because the skill presents these as the imports later
// snippets in the same file rely on.
// ---------------------------------------------------------------------------
use waterui::cursor::CursorStyle;
use waterui::drag_drop::{Files, Transferable};
use waterui::env::with; // scope a value to a subtree
use waterui::gesture::{DragGesture, LongPressGesture, TapGesture};
use waterui::task::{sleep, spawn_local}; // async utilities
use waterui::views::ForEach; // the collection itself
use waterui::widget::condition::when; // conditionals

use waterui::media::Photo;

/// Glue: the row type SKILL.md's rule-2 and rule-3 snippets refer to.
#[derive(Clone, Identifiable)]
pub struct GlueRow {
    #[id]
    pub id: u64,
    pub title: Str,
}

/// Glue: the `row_view` free function rules 2 and 3 hand to a container.
fn glue_row_view(row: GlueRow) -> impl View {
    text(row.title)
}

// ---------------------------------------------------------------------------
// SKILL.md § "### 1. Pass the signal, never a snapshot of it" — rust block 1/18
// Listing: four independent one-line examples.
// ---------------------------------------------------------------------------
// `fade.snapshot()` is SKILL.md's deliberate broken line — the section teaches that
// passing a snapshot freezes the view while still compiling.
#[allow(unknown_lints, signal_get_in_view)]
pub fn skill_block_01() {
    let fade = Binding::f32(1.0);
    let blur = Binding::f64(4.0);
    let count = Binding::i32(0);
    let url = "https://waterui.dev/logo.png";

    let view = Divider;
    let _ = {
        view.opacity(fade.clone()) // reacts
    };
    let view = Divider;
    let _ = {
        view.opacity(fade.snapshot()) // frozen forever — a plain f32
    };
    let _ = {
        Photo::new(url).blur(blur.clone()) // reacts
    };
    let _ = {
        text!("Count: {count}") // reacts
    };
}

// ---------------------------------------------------------------------------
// SKILL.md § "### 2. `watch` is not the reactive primitive — it is the escape
// hatch" — rust block 2/18
// Listing: three independent replacements for `watch`.
// ---------------------------------------------------------------------------
pub fn skill_block_02() {
    let status = Binding::container(Str::from("idle"));
    let blur = Binding::f64(4.0);
    let url = "https://waterui.dev/logo.png";
    let rows = BindingList::<GlueRow>::new();
    let row_view = glue_row_view;

    let _ = {
        text!("{status}") // reactive text — not watch + format!
    };
    let _ = {
        Photo::new(url).blur(blur.clone()) // reactive value — pass the signal
    };
    let _ = {
        VStack::for_each(rows.clone(), row_view) // dynamic set of views — a collection
    };
}

// ---------------------------------------------------------------------------
// SKILL.md § "### 3. Inject handler state with `.state()`" — rust block 3/18
// ---------------------------------------------------------------------------
pub fn skill_block_03() -> impl View {
    let count = Binding::i32(0);

    button("Increment")
        .action(|State(count): State<Binding<i32>>| *count.get_mut() += 1)
        .state(&count)
}

// ---------------------------------------------------------------------------
// SKILL.md § "### 3. Inject handler state with `.state()`" — rust block 4/18
// ---------------------------------------------------------------------------
pub fn skill_block_04() -> impl View {
    let query = Binding::container(Str::from(""));
    let history = Binding::container(Vec::<Str>::new());

    button("Search")
        .action(
            |State(q): State<Binding<Str>>, State(hist): State<Binding<Vec<Str>>>| {
                hist.with_mut(|h| h.push(q.snapshot()));
            },
        )
        .state(&query) // -> first parameter
        .state(&history) // -> second parameter
}

// ---------------------------------------------------------------------------
// SKILL.md § "### 3. Inject handler state with `.state()`" — rust block 5/18
// ---------------------------------------------------------------------------
pub mod skill_block_05 {
    use super::{GlueRow as Row, glue_row_view as row_view};
    use waterui::prelude::*;

    #[state]
    #[derive(Clone)]
    pub struct Editor {
        rows: BindingList<Row>,
        editing: Binding<bool>,
    }

    fn toggle_editing(state: Editor) {
        state.editing.toggle();
    }

    fn content(state: Editor) -> impl View {
        vstack((
            button("Edit").action(toggle_editing),
            List::for_each(state.rows.clone(), row_view),
        ))
        .state(&state) // injected once, visible to every handler below
    }

    /// Glue: constructs an `Editor` and hands it to the snippet's `content`.
    pub fn use_it() -> impl View {
        content(Editor {
            rows: BindingList::new(),
            editing: Binding::bool(false),
        })
    }
}

// ---------------------------------------------------------------------------
// SKILL.md § "### 4. A changing set of views is a collection, not a `watch`"
// — rust block 6/18
// Prefix is a real statement sequence; the last two lines are a listing.
// ---------------------------------------------------------------------------
pub fn skill_block_06() {
    #[derive(Clone, Identifiable)]
    struct Row {
        #[id]
        id: u64,
        title: Str,
    }

    let seed_rows = vec![Row {
        id: 1,
        title: Str::from("Hello"),
    }];

    let rows = BindingList::from(seed_rows); // bulk-seed; .push/.insert/.remove (&mut self) diff by id

    let _ = {
        scroll(VStack::for_each(rows.clone(), |row| text(row.title))) // virtualized inside scroll
    };
    let _ = {
        // platform list: lazy, editable
        List::for_each(rows.clone(), |row| text(row.title)) // [ellipsis filled]
    };
}

// ---------------------------------------------------------------------------
// SKILL.md § "## Quick start" — rust block 7/18
// ---------------------------------------------------------------------------
pub mod skill_block_07 {
    use waterui::app::{App, Windows};
    use waterui::navigation::{
        NavigationToolbar, NavigationToolbarItem, NavigationToolbarPlacement,
    };
    use waterui::prelude::*;

    fn counter() -> impl View {
        let count = Binding::i32(0);

        vstack((
            text!("Count: {count}").headline(),
            button("+1")
                .bordered_prominent()
                .action(|State(count): State<Binding<i32>>| *count.get_mut() += 1)
                .state(&count),
        ))
        .spacing(8.0)
        .padding()
        .navigation_title("Counter")
        .navigation_toolbar(
            NavigationToolbar::default().item(NavigationToolbarItem::new(
                NavigationToolbarPlacement::PrimaryAction,
                button("Reset")
                    .borderless()
                    .action(|State(count): State<Binding<i32>>| count.set(0))
                    .state(&count),
            )),
        )
    }

    pub fn app(env: Environment) -> App<impl Windows> {
        App::new(env).window(Window::new("Counter", counter))
    }
}

// ---------------------------------------------------------------------------
// SKILL.md § "### Views" — rust block 9/18
// ---------------------------------------------------------------------------
pub fn skill_block_09() -> impl View {
    fn card(title: &'static str) -> impl View {
        vstack((text(title).title(), Divider))
    }

    vstack((card("Hello"), card("World"), "a bare literal is a view"))
}

// ---------------------------------------------------------------------------
// SKILL.md § "### Views" — rust block 10/18
// ---------------------------------------------------------------------------
pub mod skill_block_10 {
    use waterui::prelude::*;

    pub struct ColorSwatch {
        pub color: Binding<Color>,
    }

    impl View for ColorSwatch {
        fn body(self, _env: &Environment) -> impl View {
            ().size(64.0, 32.0).background(self.color)
        }
    }
}

// ---------------------------------------------------------------------------
// SKILL.md § "### State" — rust block 11/18
// ---------------------------------------------------------------------------
pub fn skill_block_11() {
    use waterui::media::Media;

    #[derive(Clone)]
    enum Pane {
        Inbox,
    }

    #[form]
    struct Settings {
        display_name: Str,
        volume: f64,
        notifications: bool,
    }

    let count = Binding::i32(0); // bool f32 f64 i32 i64 isize u32 u64 usize
    let flag = Binding::bool(false);
    let name = Binding::container(String::new()); // any Clone type
    let sel: Binding<Option<Media>> = Binding::default(); // empty optional

    let pane: Binding<Pane> = binding(Pane::Inbox); // general form, needs an inferable type
    let settings = Settings::binding(); // #[form] types: inference-free

    let _ = (count, flag, name, sel, pane, settings);
}

// ---------------------------------------------------------------------------
// SKILL.md § "### Text" — rust block 12/18
// Listing: four independent one-line examples.
// ---------------------------------------------------------------------------
pub fn skill_block_12() {
    struct Mail {
        unread: Binding<i32>,
    }
    impl Mail {
        fn count(&self) -> Binding<i32> {
            self.unread.clone()
        }
    }

    let count = Binding::i32(0);
    let blur = Binding::f64(1.25);
    let mail = Mail {
        unread: Binding::i32(3),
    };

    let _ = {
        text("Settings").title() // title/headline/subheadline/body/caption/footnote
    };
    let _ = {
        text!("Count: {count}") // updates automatically
    };
    let _ = {
        text!("{unread} unread", unread = mail.count()) // aliasing an expression into a slot
    };
    let _ = {
        text!("Blur: {blur:.1}") // format specs work
    };
    let _ = {
        text("0x1F60").monospaced(true) // the platform's fixed-pitch face, same size
    };
}

// ---------------------------------------------------------------------------
// SKILL.md § "### Text" — (prose) `s!("{name}-{count}")` from `waterui::reactive::s`
// Prose naming an API, not counted among the file's rust blocks.
// ---------------------------------------------------------------------------
pub fn prose_s_macro() {
    use waterui::reactive::s;

    let name = Binding::container(Str::from("inbox"));
    let count = Binding::i32(3);

    let _ = s!("{name}-{count}");
}

// ---------------------------------------------------------------------------
// SKILL.md § "### Layout" — rust block 13/18
// Listing: six one-line examples plus one `let`.
// ---------------------------------------------------------------------------
pub fn skill_block_13() {
    struct Item {
        label: &'static str,
    }

    let content = text("content");
    let background = text("background");
    let items = [Item { label: "One" }, Item { label: "Two" }];

    let (a, b, c) = (text("a"), text("b"), text("c"));
    let _ = { hstack((a, b, c)).spacing(8.0) };
    let (a, b) = (text("a"), text("b"));
    let _ = { vstack((a, b)).leading().padding() };
    let _ = { zstack((background, content)) };
    let content = text("content");
    let _ = { scroll(content) };
    let _ = {
        spacer() // flexible gap
    };
    let _ = {
        spacer().height(16.0) // fixed gap
    };

    let buttons: HStack<_> = items
        .iter()
        .map(|i| button(i.label).action(|| {}))
        .collect();

    let _ = buttons;
}

// ---------------------------------------------------------------------------
// SKILL.md § "### Conditionals" — rust block 14/18
// Listing: independent conditional forms.
// ---------------------------------------------------------------------------
#[expect(
    clippy::redundant_closure,
    reason = "the snippet is transcribed verbatim from the skill; rewriting it to satisfy the lint would defeat this crate's purpose"
)]
pub fn skill_block_14() {
    struct RowFlags {
        flagged: bool,
    }
    fn flag_icon() -> impl View {
        text("flag")
    }
    fn dashboard() -> impl View {
        text("dashboard")
    }
    fn login() -> impl View {
        text("login")
    }
    fn loading() -> impl View {
        text("loading")
    }
    fn ready() -> impl View {
        text("ready")
    }
    fn error() -> impl View {
        text("error")
    }
    fn new_marker() -> impl View {
        text("new")
    }
    fn summary(_items: Binding<Vec<Str>>) -> impl View {
        text("summary")
    }
    fn empty() -> impl View {
        text("empty")
    }

    let row = RowFlags { flagged: true };
    let logged_in = Binding::bool(false);
    let state = Binding::i32(0);
    let is_new = Binding::bool(true);
    let loaded = Binding::bool(true);
    let items = Binding::container(Vec::<Str>::new());

    use waterui::widget::condition::when; // not in the prelude

    // A plain bool: Option<impl View> is itself a View.
    let _ = { row.flagged.then(|| flag_icon()) };

    // A reactive bool: use when(...), or keep the view and drive .visible(..).
    let _ = { when(logged_in.clone(), || dashboard()).otherwise(|| login()) };
    let _ = {
        when(state.equal_to(0), || loading())
            .or(state.equal_to(1), || ready())
            .otherwise(|| error())
    };

    let _ = {
        new_marker().visible(is_new.clone()) // keep the view, drive its visibility
    };

    // Real payloads capture state: the closure is an `Fn` builder, so clone inside it
    let _ = { when(loaded.clone(), move || summary(items.clone())).otherwise(|| empty()) };

    // Static branches of different view types: #[view_builder] (or a view! { .. } block)
    #[waterui::view_builder]
    fn gate(logged_in: bool) -> impl View {
        if logged_in { dashboard() } else { login() }
    }

    #[waterui::view_builder]
    fn page(tab: i32) -> impl View {
        match tab {
            0 => loading(),
            1 => ready(),
            _ => error(),
        }
    }

    // Glue: call both so the nested items are used.
    let _ = gate(true);
    let _ = page(0);
}

// ---------------------------------------------------------------------------
// SKILL.md § "### View transitions" — rust block (between Conditionals & Modifiers)
// ---------------------------------------------------------------------------
pub fn skill_block_transitions() {
    let show_banner = Binding::bool(true);
    let rows = BindingList::<GlueRow>::new();

    use core::time::Duration;
    use waterui::transition::Disintegrate;

    let _ = {
        when(show_banner.clone(), || {
            text("Saved")
                .transition(
                    PropertyTransition::move_in(Edge::Bottom)
                        .combined(PropertyTransition::opacity()),
                )
                .animation(Animation::snappy())
        })
    };

    let _ = {
        VStack::for_each(rows.clone(), |row| {
            text(row.title)
                .transition(AnyTransition::asymmetric(
                    PropertyTransition::move_in(Edge::Leading)
                        .combined(PropertyTransition::opacity()),
                    Disintegrate::new().sweep(Edge::Trailing),
                ))
                .animation(Animation::ease_in_out(Duration::from_millis(320)))
        })
    };
}

// ---------------------------------------------------------------------------
// SKILL.md § "### Modifiers" — rust block 15/18
//
// A signature listing: every line is a `/`-separated set of alternatives, each
// a bare method fragment. Each fragment is applied to a fresh receiver so the
// method itself is proven to exist. `(..)` markers are ellipsis placeholders.
//
// The receiver is `Divider` to test every `ViewExt` modifier against a bare
// view type.
// ---------------------------------------------------------------------------
pub fn skill_block_15() {
    use waterui::accessibility::AccessibilityRole;
    use waterui::gesture::Gesture;
    use waterui::layout::{EdgeSet, SafeAreaRegions};

    let (w, h) = (100.0_f32, 40.0_f32);
    let (x, y) = (1.5_f32, 2.5_f32);
    let angle = Angle::degrees(30.0);
    let width = 2.0_f32;
    let shape = Circle;

    let view = Divider;
    let _ = { view.padding() };
    let view = Divider;
    let _ = { view.padding_with(16.0) };
    let view = Divider;
    let _ = { view.padding_with(EdgeInsets::vertical(8.0).with_horizontal(16.0)) };
    let view = Divider;
    let _ = { view.padding_horizontal(16.0) };
    let view = Divider;
    let _ = { view.padding_on(EdgeSet::TOP, 8.0) };

    let color = Color::srgb_hex("#3B82F6");
    let view = Divider;
    let _ = { view.background(color) };
    let color = Color::srgb_hex("#3B82F6");
    let view = Divider;
    let _ = { view.foreground(color) };
    let color = Color::srgb_hex("#3B82F6");
    let view = Divider;
    let _ = { view.tint(color) };
    let overlaid = text("overlay");
    let view = Divider;
    let _ = { view.overlay(overlaid) };

    let view = Divider;
    let _ = { view.size(w, h) };
    let view = Divider;
    let _ = { view.width(w) };
    let view = Divider;
    let _ = { view.height(h) };
    let view = Divider;
    let _ = { view.min_width(w) };
    let view = Divider;
    let _ = { view.max_width(w) };
    let view = Divider;
    let _ = {
        view.min_size(w, h) // [ellipsis filled]
    };
    let view = Divider;
    let _ = {
        view.max_size(w, h) // [ellipsis filled]
    };

    let factor = 1.5_f32;
    let view = Divider;
    let _ = { view.scale(factor) };
    let t = PropertyTransition::opacity();
    let view = Divider;
    let _ = { view.transition(t) };
    let view = Divider;
    let _ = { view.scale_xy(x, y) };
    let view = Divider;
    let _ = { view.rotation(angle) };
    let view = Divider;
    let _ = {
        view.offset(x, y) // two arguments, not one
    };

    let color = Color::srgb_hex("#3B82F6");
    let view = Divider;
    let _ = { view.border(color, width) };
    let shadow = Shadow::default();
    let view = Divider;
    let _ = { view.shadow(shadow) };
    let view = Divider;
    let _ = { view.clip(shape) };

    // `.opacity` / `.blur` take numeric signals; `.visible` / `.disabled` take
    // bool signals. The listing spells the free variable `signal` for all of
    // them, so each line gets the signal its own modifier requires.
    let signal = Binding::f32(1.0);
    let view = Divider;
    let _ = { view.opacity(signal) };
    let signal = Binding::bool(true);
    let view = Divider;
    let _ = { view.visible(signal) };
    let signal = Binding::bool(true);
    let view = Divider;
    let _ = { view.disabled(signal) };

    let signal = Binding::f32(2.0);
    let view = Divider;
    let _ = { view.blur(signal) };
    let view = Divider;
    let _ = {
        view.brightness(1.2) // [ellipsis filled]
    };
    let view = Divider;
    let _ = {
        view.contrast(1.1) // [ellipsis filled]
    };
    let view = Divider;
    let _ = {
        view.saturation(0.8) // [ellipsis filled]
    };
    let view = Divider;
    let _ = {
        view.grayscale(0.5) // [ellipsis filled]
    };
    let view = Divider;
    let _ = {
        view.hue_rotation(Angle::degrees(30.0)) // [ellipsis filled]
    };

    let view = Divider;
    let _ = {
        view.a11y_label("Delete") // [ellipsis filled]
    };
    let view = Divider;
    let _ = {
        view.a11y_hint("Opens the thread") // [ellipsis filled]
    };
    let view = Divider;
    let _ = { view.a11y_id("settings.wifi") };
    let view = Divider;
    let _ = {
        view.a11y_role(AccessibilityRole::Button) // [ellipsis filled]
    };
    let view = Divider;
    let _ = { view.a11y_live(LiveRegion::Polite) };
    let view = Divider;
    let _ = { view.a11y_action("Archive", || ()) };
    let view = Divider;
    let _ = { view.a11y_adjustable(|| (), || ()) };

    let signal = Binding::bool(true);
    let view = Divider;
    let _ = {
        view.on_appear(|| ()) // [ellipsis filled]
    };
    let view = Divider;
    let _ = {
        view.on_change(&signal, |_| ()) // [ellipsis filled]
    };
    let view = Divider;
    let _ = {
        view.on_tap(|| ()) // [ellipsis filled]
    };
    use waterui::gesture::GestureEvent;
    let g = Gesture::from(TapGesture::new());
    let handler = |_: GestureEvent| ();
    let view = Divider;
    let _ = { view.gesture(g, handler) };
    let items = ("Copy".action(|| ()),);
    let view = Divider;
    let _ = { view.context_menu(items) };

    let style = CursorStyle::PointingHand;
    let view = Divider;
    let _ = { view.cursor(style) };
    let view = Divider;
    let _ = { view.ignore_safe_area(EdgeSet::ALL) };
    let view = Divider;
    let _ = { view.floating() };
    let view = Divider;
    let _ = {
        view.secure() // .secure(): no screenshots
    };
    let view = Divider;
    let _ = { view.ignore_safe_area(SafeAreaRegions::KEYBOARD.on(EdgeSet::BOTTOM)) };
}

// ---------------------------------------------------------------------------
// SKILL.md § "### The Environment" — rust block 16/18
// Listing: seeding alternatives, then three independent reading examples.
// ---------------------------------------------------------------------------
pub mod skill_block_16 {
    use waterui::locale::{Locale, locales};
    use waterui::prelude::*;

    use waterui::env::{use_env, with};

    #[state]
    #[derive(Clone)]
    pub struct ApiClient {
        base_url: Str,
    }

    fn send(_client: &ApiClient) {}

    fn glue_client() -> ApiClient {
        ApiClient {
            base_url: Str::from("https://waterui.dev"),
        }
    }

    fn glue_subtree_view() -> impl View {
        text("subtree")
    }

    pub fn seeding() {
        // Seeding, usually in `app(env)` or `.state(&client)` on a container:
        {
            let mut env = Environment::new();
            let client = glue_client();
            env.insert(State(client)); // in place
        }
        {
            let env = Environment::new();
            let client = glue_client();
            let env = env.with(State(client)); // consuming builder, chains
            let _ = env;
        }
        {
            let env = Environment::new();
            let client = glue_client();
            let scoped = env.extending(State(client)); // non-mutating overlay
            let _ = scoped;
        }
        {
            let subtree_view = glue_subtree_view();
            let _ = {
                // free fn: scope a value to one subtree
                with(subtree_view, LayoutDirection::RightToLeft)
            };
        }
    }

    pub fn reading_from_a_view() -> impl View {
        // Reading, from a view:
        use_env(|client: ApiClient| text!("API: {url}", url = Binding::container(client.base_url)))
    }

    pub fn reading_from_a_handler() -> impl View {
        // Reading, from a handler — same extractors, no ceremony:
        button("Send").action(|client: ApiClient| send(&client))
    }

    pub fn reading_optional() {
        let env = Environment::new();

        // Reading, where absence is legitimate — the non-panicking form:
        let locale = env
            .get::<Locale>()
            .cloned()
            .unwrap_or_else(|| locales::EN.clone());

        let _ = locale;
    }
}

/// Glue: keeps the module-scope imports from block 8 that no other snippet in
/// this file consumes proven to resolve.
pub fn skill_block_08_imports_are_live() {
    let _ = DragGesture::new(5.0);
    let _ = LongPressGesture::new();
    let _ = TapGesture::new();
    let _ = CursorStyle::Arrow;
    let _ = Files::new([waterui::Url::from("file:///tmp/payload")]);
    let _ = text("tab").draggable(GlueTab);
    let _ = Animation::default();
    let _ = ForEach::new(BindingList::<GlueRow>::new(), glue_row_view);
    let _ = binding::<i32>(0);
    let _ = when(Binding::bool(true), || text("a")).otherwise(|| text("b"));
    let _ = with(text("x"), 1_i32);
    spawn_local(async { sleep(core::time::Duration::from_millis(1)).await }).detach();
}

/// Glue: an app type made transferable, as the block 8 import implies.
#[derive(Debug, Clone, Transferable)]
struct GlueTab;
