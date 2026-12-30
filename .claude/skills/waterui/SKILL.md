---
name: waterui
description: Build cross-platform native apps with the WaterUI Rust framework. Use this skill whenever writing, reviewing, or debugging WaterUI code — views, reactive state (Binding/Computed/signals), layout, styling, navigation, lists, forms, gestures, drag and drop, menus, windows, media, charts, maps, localization/i18n/RTL, animation, accessibility, tests — or when running the `water` CLI (`water create`, `water run`, `water preview`, `water build`, `water bench`). Trigger on any Rust file that imports `waterui`, any project containing a `Water.toml`, and any mention of WaterUI, `text!`, `vstack`/`hstack`, `Binding<T>`, `impl View`, or a `water` command, even when the framework is not named explicitly.
---

# Building apps with WaterUI

WaterUI is a Rust UI framework that renders to real native widgets (UIKit/AppKit) or
to its own GPU renderer — Hydrolysis, which is also the Android backend — from one
view tree. The GTK4, WinUI and TUI backends are experimental and live in their own
repositories. It is
**fine-grained reactive**: a value change updates exactly the widget that reads it,
without rebuilding the surrounding tree.

Almost every mistake in WaterUI code comes from writing it as if it were React or
SwiftUI. The five rules below are what actually differ. Read them before writing code.

## Reference map

Read the file that matches the task. Each is self-contained; none reference each other
beyond pointers.

| Topic | File |
|---|---|
| Signals, `Binding`, `Computed`, collections, async tasks, animation, conditionals | [references/reactivity.md](references/reactivity.md) |
| Component catalog with real signatures: layout, controls, menus, text, lists, forms, overlays | [references/components.md](references/components.md) |
| Photos, video, media picking, web views + JS bridge, shaders, particles, charts, maps | [references/media.md](references/media.md) |
| Gestures, taps, hover, cursor, drag & drop | [references/interaction.md](references/interaction.md) |
| Tabs, navigation stacks, toolbars, transitions, split views, windows | [references/navigation.md](references/navigation.md) |
| Colors, theme tokens, dark mode, icons, shapes, gradients, Material 3 | [references/styling.md](references/styling.md) |
| Translations, plurals, locale switching, formatting, RTL | [references/i18n.md](references/i18n.md) |
| `#[waterui::test]`, `#[waterui::bench]`, `#[preview]`, snapshots | [references/testing.md](references/testing.md) |
| `water mcp` tool surface, animation stepping, agent drive loop | [references/mcp.md](references/mcp.md) |
| `water` CLI, packaged services, `Water.toml`, Cargo features, assets, permissions, platforms, embedded | [references/project.md](references/project.md) |
| WaterUI lints, Dylint setup, automatic fixes, diagnostic names | [references/lints.md](references/lints.md) |
| Compile errors, silent bugs, and their fixes | [references/troubleshooting.md](references/troubleshooting.md) |

When an API is still unclear, the compiled examples in `examples/*/src/lib.rs` of the
WaterUI repository are ground truth — they are built in CI, so they are never stale.
The prose companion to this skill is the book at <https://book.waterui.dev>, which goes
deeper on the topics here and covers ones this skill does not (plugins, resolvers and
hooks, shaders, error handling, library authoring). Each book release is pinned to an
exact WaterUI commit, shown in the book itself — check that pin against the version you
depend on before copying from it.

## The five rules

### 1. Pass the signal, never a snapshot of it

Reactive APIs take `impl IntoSignal<T>`, `impl IntoSignalF32`, or `&Binding<T>`.
Handing them `.snapshot()` reads the value once and freezes it — the UI then never updates,
and nothing fails at compile time, so this bug is silent.

```rust
view.opacity(fade.clone())              // reacts
view.opacity(fade.snapshot())                // frozen forever — a plain f32
Photo::new(url).blur(blur.clone())      // reacts
text!("Count: {count}")                 // reacts
```

`.snapshot()` belongs inside event handlers and `.map()` closures, where you genuinely want
the value at that instant. It does not belong in a view body.

### 2. `watch` is not the reactive primitive — it is the escape hatch

`watch(signal, |v| ...)` tears down and rebuilds its entire subtree on every change, so
any state living inside that subtree is destroyed. Three things replace nearly every use:

```rust
text!("{status}")                               // reactive text — not watch + format!
Photo::new(url).blur(blur.clone())              // reactive value — pass the signal
VStack::for_each(rows.clone(), row_view)        // dynamic set of views — a collection
```

Reach for `watch` only for a genuinely one-off structural swap where no signal-aware API
and no collection applies. Check those three first, every time.

### 3. Inject handler state with `.state()`, do not capture clones

`.action()` takes a *handler*: a function whose parameters are extractors resolved from
the environment. `.state(&value)` puts a value in that environment; an extractor pulls it
out. `State<T>` is the wrapper for a type the app does not own — `Binding`, `Rc`, a
third-party value; a `Clone` type the app *does* own gets `#[state]` once and is then
written bare. This keeps handlers as plain named functions instead of a thicket of `move`
closures. The same machinery drives every callback in the framework — `.on_tap`, gestures,
drops, menu commands, list edits — not just buttons.

```rust
button("Increment")
    .action(|State(count): State<Binding<i32>>| *count.get_mut() += 1)
    .state(&count)
```

Repeated parameters of the **same state type** bind positionally — bare `#[state]` types
and `State<T>` spellings share one sequence: the first `.state()` call feeds the first
parameter of that type.

```rust
button("Search")
    .action(|State(q): State<Binding<Str>>, State(hist): State<Binding<Vec<Str>>>| {
        hist.append(q.snapshot());
    })
    .state(&query)      // -> first parameter
    .state(&history)    // -> second parameter
```

**Beyond two or three pieces of state, stop threading them individually.** Put them in
one `Clone` struct, inject it once on a container, and write handlers as free functions.
This is the idiomatic shape for a real screen:

```rust
#[state]
#[derive(Clone)]
struct Editor {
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
    .state(&state)          // injected once, visible to every handler below
}
```

Async is the same shape: `.action_async(|State(x): State<Binding<Str>>| async move { … })` — single-flight (disables the button and reports busy until the future completes or drops; chain `.pending(&saving)` in either order to observe it).

### 4. A changing set of views is a collection, not a `watch`

`ForEach`/`List` diff by `Identifiable` id, so inserting one row touches one row.
`watch` over a `Vec` rebuilds everything and can escalate to a full-window rebuild.
The list's mutators take `&mut self`; a clone shares the same list, so a handler mutates
its own clone (`mut state: Editor`).

```rust
#[derive(Clone, Identifiable)]
struct Row { #[id] id: u64, title: Str }

let rows = BindingList::from(seed_rows);                 // bulk-seed; .push/.insert/.remove (&mut self) diff by id

scroll(VStack::for_each(rows.clone(), |row| text(row.title))) // virtualized inside scroll
List::for_each(rows.clone(), |row| text(row.title))           // platform list: lazy, editable; .style(ListStyle::...) or .list_style(...); Section::expanded(&binding)
```

Note the shape: **`ForEach` is a *collection of views*, not a view.** A container consumes
it — `VStack::for_each(data, f)` / `HStack::for_each(data, f)` (virtualized when enclosed
by a co-axial `scroll` / `scroll_horizontal`, or opt out with `.eager()`), and
`List::for_each` for the list-control equivalent. Writing `ForEach::new(..)` where a
view is expected is a trait-bound error, not a runtime surprise.

`List` realizes only the visible window — it handles 100,000 rows, including after a
programmatic jump. Use it whenever the data is a list of rows; use `VStack::for_each` /
`HStack::for_each` (inside `scroll` / `scroll_horizontal` when you want viewport
virtualization) when you need a reactive sequence inside your own layout. A **derived** row set (filtered
or sorted from other state) is still a collection: wrap the derived signal in
`SignalCollection` rather than watching a `Vec`.

### 5. Rebuild-driven state loss is correct behavior, not a bug to patch

A component's `body` may be expensive and may do one-time setup. When a parent's control
flow (`when`, `watch`, a route change) reconstructs a component, that instance is *gone*
and a new one initializes — losing its internal state is the intended semantics.

If some state must survive, that state was owned at the wrong level: lift it into a
`Binding` held by the parent and pass it down. Never try to preserve it with hidden
caches, hook-like slots, or position-keyed storage. Those do not exist in WaterUI and
adding them is an architectural error.

## Design for each platform, not one-size-fits-all

WaterUI shares one reactive model and semantic component vocabulary across platforms,
like SwiftUI — the goal is **not** identical pixel chrome everywhere, but adapting each
app to each target platform's idioms so every platform feels native (`apple` AppKit on
macOS and UIKit on iOS/iPadOS; `hydrolysis` with Material 3 or Glass on Android, Linux,
Windows, and Web; optional `gtk4`/`winui` where chosen).

- **Declare chrome, never hand-draw it.** Put titles, subtitles, search fields, and bar
  actions in `NavigationView` (`.navigation_title`, `.navigation_toolbar`, `.searchable`),
  `NavigationStack`, `NavigationSplitView`, `Tabs`, and `Window::toolbar` — never imitate a
  title bar or toolbar with an `hstack` + `Divider`.
- **Adapt the shell per platform.** Use adaptive containers (`Tabs` with
  `TabStyle::Automatic` becomes a bottom bar on phones and a sidebar on wide windows;
  `NavigationSplitView` collapses on compact widths), add desktop ergonomics (`App::menu_bar`,
  `MenuItem::CloseWindow`/`Quit`, `Shortcut`, `.control_size(...)`, `Window::state`) and
  mobile ergonomics (`.large_title()`, `Sheet` detents, `TabRole::Search`), and use
  `#[cfg(...)]` where platform conventions genuinely differ — such as `SfSymbol` on Apple vs
  `waterui-icons-lucide`/`waterui-icons-material-icon` elsewhere, or macOS window-level
  toolbars vs Android/mobile app bars.
- **Use semantic primitives and theme tokens.** Read theme color tokens (`Foreground`,
  `MutedForeground`, `Surface`, `SurfaceVariant`, `Accent`, `Border`, `Error`) instead of
  hardcoding RGB values so light/dark and platform palettes work automatically; use native
  `Sheet`, `Dialog`, `AnchoredOverlay`, `Menu`, `List`, and `Table` instead of hand-rolled
  modals or card-stacked `vstack`s.

## Performance by default

- **Optimize dependencies in dev; judge feel in `--release`.** Unoptimized (`-O0`) builds of
  wgpu, text shaping, and layout drop frames. Add `[profile.dev.package."*"] opt-level = 2`
  (and `debug = false`) in the app workspace for smooth development runs, and always evaluate
  scrolling, animations, GPU views, or video with `water run --release` /
  `water package --release`.
- **Keep reactive writes minimal.** Follow rules 1, 2, and 4. In background pollers or status
  loops, skip `Binding::set` when the value has not changed, and debounce/throttle
  high-frequency streams (resize, hover, search) so idle updates never trigger layout churn.
- **Stay zero-copy on GPU and media paths.** Feed hardware-decoded or GPU-resident frames
  (`CVPixelBuffer`, `AHardwareBuffer`, dmabuf) through `ExternalFrameView` rather than
  reading pixels back to CPU for `Image::new`; prefer native `PropertyTransition` over
  pixel-capture transitions unless a pixel effect is specifically needed.

## Quick start

```rust
use waterui::app::{App, Windows};
use waterui::navigation::{NavigationToolbar, NavigationToolbarItem, NavigationToolbarPlacement};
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
    .navigation_toolbar(NavigationToolbar::default().item(NavigationToolbarItem::new(
        NavigationToolbarPlacement::PrimaryAction,
        button("Reset")
            .borderless()
            .action(|State(count): State<Binding<i32>>| count.set(0))
            .state(&count),
    )))
}

pub fn app(env: Environment) -> App<impl Windows> {
    App::new(env).window(Window::new("Counter", counter))
}
```

`use waterui::prelude::*;` brings in views, layout, colors, text (`IntoText`), controls,
navigation, menus, `App`, `AppPhase`, `Window`, `Binding`, `Computed`, `binding` (the general constructor), `BindingList`,
`SignalCollection`, `State`, `Str`, `AnyView`, `Identifiable` (derive and trait),
`IntoSignal`, `IntoSignalF32`, `SignalExt`, `Animation`, `AnimationExt`, `Transition`,
`PropertyTransition`, `AnyTransition`, `Edge`, `ReduceMotion`,
built-in shapes (`Circle`, `Capsule`, `Rectangle`, `RoundedRectangle`, `ShapeExt`), keyboard
types (`Key`, `KeyHandling`, `KeyPress`, `Modifiers`, `NamedKey`), and, with their features,
`Dialog` and `Snackbar`. Several everyday names live outside it:

```rust
use waterui::widget::condition::when;                  // conditionals
use waterui::views::ForEach;                           // the collection itself
use waterui::gesture::{DragGesture, LongPressGesture, TapGesture};
use waterui::cursor::CursorStyle;
use waterui::drag_drop::{Files, Transferable};
use waterui::env::with;                                // scope a value to a subtree
use waterui::task::{sleep, spawn_local};               // async utilities
```

Components behind cargo features are also absent until you enable them. `waterui`'s
defaults are `canvas`, `gpu`, `assets`, `dialog`, `snackbar`, `highlight` (the `Code` widget),
`avatar`, `cpu-time`, `link`, `list`, `table`, `navigation`, `menu`, the standard form/control
features, and the `locale-datetime` / `locale-list` / `locale-relative-time` formatters. Everything else is opt-in in
`Cargo.toml`: `image` (`Photo`, `MediaPicker`), `video` (`Video`, `VideoPlayer`; the
generated project's own `video` feature forwards to it), `video-gpu`, `map`, `map-gpu`
(Hydrolysis GPU vector maps), `remote` (web URLs for `Photo`,
`Url::fetch`), `webview`, `capture`, `flow-markdown`, `math` (`waterui::math`), `markdown-math`, `inspector`,
`inspector-signals`, `widgets` (home-screen widgets, `#[waterui::widget]`), `ts` / `ts-ota`
(TypeScript views and their over-the-air update client `waterui::ts::Ota`),
`navigation-restoration`, `haptics` (`Feedback`, `Haptic`, `Intensity`,
`ViewExt::sensory_feedback`), and `std`. The `all` feature enables every one of these except `ts`,
`ts-ota`, `widgets`, `math`, `markdown-math`, and `erased-dispatch`. Charts,
barcodes, particles, pixel transitions, and math formulas have facade features `chart`, `barcode`, `particle`, `transition`, and `math`, exposing the
independent crates as `waterui::chart`, `waterui::barcode`, `waterui::particle`, `waterui::transition` (`Disintegrate`, `Dissolve`, `Pixelate`, `Burn`, `Shatter`), and `waterui::math` (while
`canvas` is enabled by default and exposes `waterui::canvas`, also at
`waterui::graphics::canvas`). Direct dependencies such as `waterui-chart` remain valid and expose
the same types as the facade, including with dynamic linking. Maps have the facade
features `map` (`waterui::map`, the same types as a direct `waterui-map` dependency) and `map-gpu` (forwarded by the `water` CLI to enable Hydrolysis's GPU vector map at compile time).
Mermaid diagrams use a direct dependency on `waterui-mermaid`, which lives
in its own repository (water-rs/mermaid) and is a git dependency until it can be
published. Mermaid additionally needs one modifier at the root of the app: a
```` ```mermaid ```` fence in Markdown stays plain code until its hook is scoped over it with
`.hooks(waterui_mermaid::MermaidFences)` (on the root view, as the component repository's
`examples/markdown` shows, so `water preview` gets it too). A hook
(`waterui::view::hook::Hook`) realizes one payload type — `CodeConfig` here — or declines
it; `.hooks(..)` takes one hook or a tuple, and the nearest scope is asked first. Non-Windows
host crates generated by `water run` and `water preview` link `waterui-dylib` automatically for
fast dev rebuilds; application manifests need no `dev` feature
([references/project.md](references/project.md)).

## Core building blocks

### Views

Any function returning `impl View` is a view — no wrapper type, no trait to implement.
`&'static str`, `String`, and `Str` are views too, so a bare literal is valid content.

```rust
fn card(title: &'static str) -> impl View {
    vstack((text(title).title(), Divider))
}

vstack((card("Hello"), card("World"), "a bare literal is a view"))
```

`Str` is WaterUI's string type: cheap to clone (a static reference or a ref-counted
buffer), derefs to `str`, and converts from both directions — `Str::from_static("lit")`
for literals, `format!(..).into()` for runtime text. It is in the prelude and is what
`Binding<Str>` text fields hold.

Views are `'static`, so a borrowed `&str` parameter will not compile. Take `&'static str`,
`Str`, or `impl IntoText` instead — the last is the friendliest and is what the built-in
constructors accept. (A helper that only *reads* a `&T` while building may keep the
reference parameter and return `impl View + use<>`.)

When a component needs to read the environment or be stored as a value, implement the
trait directly — `body` takes `self` by value:

```rust
struct ColorSwatch { color: Binding<Color> }

impl View for ColorSwatch {
    fn body(self, _env: &Environment) -> impl View {
        ().size(64.0, 32.0).background(self.color)
    }
}
```

Branches that return different view types return `OneOf2`..`OneOf8` (in the prelude):
`if wide { OneOf2::A(sidebar()) } else { OneOf2::B(tabs()) }`. Each branch keeps its own
type and dispatches statically. `AnyView::new(v)` is the erased view type, for a set of
view types that is genuinely open at run time.

### State

```rust
let count = Binding::i32(0);                    // bool f32 f64 i32 i64 isize u32 u64 usize
let flag  = Binding::bool(false);
let name  = Binding::<String>::default();       // empty string
let sel: Binding<Option<Media>> = Binding::default();   // empty optional

let pane: Binding<Pane> = binding(Pane::Inbox); // general form, needs an inferable type
let settings = Settings::binding();             // #[form] types: inference-free
```

There is no `Binding::new`. Prefer the typed constructors: `binding(v)` takes
`impl Into<T>`, so `T` is frequently ambiguous and you get "type annotations needed"
unless something downstream pins it (an annotation, a turbofish, a struct field, or a
control like `toggle`/`slider` that takes `&Binding<bool>` / `&Binding<f64>`).

Pass bindings to child views by reference (`&Binding<T>`); clone only when a value must be
owned by a closure or a modifier.

### Text

`text()` for static strings, `text!` for anything reactive, interpolated, or plural.
Both localize: `text("Settings")` resolves through the `TranslationCatalog` installed in
the environment at runtime, while `text!` embeds the translations at compile time — the
whole literal is a translation-catalog key, and its placeholder names are slot keys,
bare identifiers aliased with `name = expr` when the local has a different name
([references/i18n.md](references/i18n.md)).

```rust
text("Settings").title()                        // title/headline/subheadline/body/caption/footnote
text!("Count: {count}")                         // updates automatically
text!("{unread} unread", unread = mail.count()) // aliasing an expression into a slot
text!("Blur: {blur:.1}")                        // format specs work
text("0x1F60").monospaced(true)                 // the platform's fixed-pitch face, same size
```

Import the macro and write bare `text!` — never `waterui::text!`. The same goes for every
name, inside macro bodies too: bring it into scope with `use` and write `ForEach`, not
`::waterui_core::views::ForEach`. The prelude's attribute macros follow the same rule
(`#[state]`, `#[form]`, `#[preview]`), with one forced exception: the UI-test attribute is
written `#[waterui::test]`, because the prelude names it `ui_test` so that its glob import
cannot shadow the built-in `#[test]`, and a bare `#[test]` is the standard one. By
convention `#[waterui::bench]`, `#[waterui::widget]`, `#[waterui::widget_intent]` and
`#[waterui::view_builder]` are written qualified too. On a `Text`, `.font_size(..)`
sets the font size (leaving the two-argument frame `.size(w, h)` unshadowed). `.monospaced(bool)` is a
design, not a family: it keeps the slot and size and each backend picks its own monospaced
face, so never spell a font name for code. A reactive string that is not catalog
content (a derived id, a debug label) is `s!("{name}-{count}")` from
`waterui::reactive::s`: it captures signals like `format!` and yields a `String` signal;
displayed text stays `text!`.

### Layout

```rust
hstack((a, b, c)).spacing(8.0)
vstack((a, b)).leading().padding()
zstack((background, content))
scroll(content)
spacer()                    // flexible gap
spacer().height(16.0)       // fixed gap

let buttons: HStack<_> = items.iter().map(|i| button(i.label).action(|| {})).collect();
```

A fixed, known set of children is a tuple — `vstack((a, b, c))`. Reach for `vec!` only
when the length is genuinely runtime-dependent, and for a *changing* set use rule 4.
A layer that must fill the window (overlays, HUDs) uses `absolute((..))`, not a
content-sized `zstack` ([references/components.md](references/components.md)).

### Conditionals

```rust
use waterui::widget::condition::when;   // not in the prelude

// A plain bool: Option<impl View> is itself a View.
row.flagged.then(|| flag_icon())

// A reactive bool: use when(...), or keep the view and drive .visible(..).
when(logged_in.clone(), || dashboard()).otherwise(|| login())
when(state.equal_to(0), || loading())
    .or(state.equal_to(1), || ready())
    .otherwise(|| error())

new_marker().visible(is_new.clone())        // keep the view, drive its visibility

// Real payloads capture state: the closure is an `Fn` builder, so borrow per call
when(loaded.clone(), move || summary(&items))
    .otherwise(|| empty())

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
```

The payloads of `when`, `.or` and `.otherwise` are `Fn() -> impl View` builders that run
again each time their branch becomes active. Borrow a captured binding each invocation
(`summary(&items)`); clone inside the body only when the callee needs an owned value. A
closure that moves a captured value, or a field of a captured struct, out of
itself stops being `Fn`, and the E0525/E0507 points at the `when` call, far from the
capture. A branch is built when it becomes active, so a `.snapshot()` read inside it
stays frozen while the condition holds: pass signals (rule 1).

The distinction matters: `Option<impl View>` is a view, but a *signal* of
`Option<impl View>` is not, so `flag.map(|b| b.then(|| view))` on a `Binding` does not
compile. Reach for `when` or `.visible` there.

For many branches over a plain (non-reactive) value, a `match` whose arms return the
variants of one `OneOfN` is clearer than a long `when` chain.

`#[view_builder]` (a non-async function or method returning `-> impl View`) and
`view! { .. }` (a block expression) let static branches return different view types
without naming a `OneOfN`. They rewrite only tail-position `if`, `if let` and `match`
expressions (and `return` values), keeping the condition or scrutinee as plain Rust
control flow and wrapping each arm in `OneOfN`/`Option` so the types unify (an `if`
without `else` renders nothing when false). Neither emits `watch` or `Dynamic`, so
branches work on plain `bool`s, non-`Signal` enums and `if let` chains without cloning
or capturing into closures; for reactive branching on a `Binding` or `Computed`, use
`when(..)`, `.visible(..)` or `watch(..)`.

### View transitions

Attach `.transition(..)` (paired with `.animation(..)`) to views inside structural boundaries
(`when`, `watch`, `ForEach`) to animate insertion and removal. Property transitions
(`PropertyTransition::opacity`, `scale`, `move_in`, `slide`, `offset`, `blur`, `rotation`)
live in the prelude, compose with `.combined(..)`, and run on native compositor properties
without pixel capture. For different entry and exit effects use `AnyTransition::asymmetric`;
opt-in GPU pixel transitions live behind the `transition` feature in `waterui::transition`
(`Disintegrate`, `Dissolve`, `Pixelate`, `Burn`, `Shatter`). When the environment carries
`ReduceMotion`, backends substitute each transition's reduced form (opacity fade by default).

```rust
use core::time::Duration;
use waterui::transition::Disintegrate;

when(show_banner.clone(), || {
    text("Saved")
        .transition(PropertyTransition::move_in(Edge::Bottom).combined(PropertyTransition::opacity()))
        .animation(Animation::snappy())
})

VStack::for_each(rows.clone(), |row| {
    text(row.title)
        .transition(AnyTransition::asymmetric(
            PropertyTransition::move_in(Edge::Leading).combined(PropertyTransition::opacity()),
            Disintegrate::new().sweep(Edge::Trailing),
        ))
        .animation(Animation::ease_in_out(Duration::from_millis(320)))
})
```

### Modifiers

```rust
.padding() / .padding_with(16.0) / .padding_with(EdgeInsets::vertical(8.0).with_horizontal(16.0)) / .padding_horizontal(16.0) / .padding_on(EdgeSet::TOP, 8.0)
.background(color) / .foreground(color) / .tint(color) / .control_size(size) / .overlay(view)
.size(w, h) / .width(w) / .height(h) / .min_width(w) / .max_width(w) / .min_size(..) / .max_size(..)
.scale(factor) / .scale_xy(x, y) / .rotation(angle) / .offset(x, y) / .transition(t)
.border(color, width) / .shadow(shadow) / .clip(shape)
.opacity(signal) / .visible(signal) / .disabled(signal)
.blur(signal) / .brightness(..) / .contrast(..) / .saturation(..) / .grayscale(..) / .hue_rotation(..)
.a11y_label(..) / .a11y_value(..) / .a11y_hint(..) / .a11y_id("settings.wifi") / .a11y_role(..)
.a11y_live(LiveRegion::Polite) / .a11y_action("Archive", handler) / .a11y_adjustable(increment, decrement)
.on_appear(..) / .on_change(&signal, ..) / .on_tap(..) / .gesture(g, handler) / .context_menu(items)
.cursor(style) / .ignore_safe_area(EdgeSet::ALL) / .floating() / .secure()   // .secure(): no screenshots
.ignore_safe_area(SafeAreaRegions::KEYBOARD.on(EdgeSet::BOTTOM))   // regions × edges
```

Visual modifiers take signals — pass bindings straight in; the filter row works on *any*
view, not just images (it needs the default `gpu` feature or `effects`). About sixty more
named filters live on `FilterViewExt` (`.sepia`, `.vignette`, `.bloom`, `.pixellate`,
`.gaussian_blur`, `.sharpen`, `.invert`, `.exposure`, `.tone_curve`, `.color_matrix`,
`.motion_blur`, …); `.filter(F)` takes any filtrate filter and `.effect(E)` (`gpu` only)
a custom effect, and [references/media.md](references/media.md) covers shader effects. The first frame
modifier on a view (`.size`, `.width`, `.min_width`, `.max_width`, …) takes `f32`;
chained onto the `Frame` it returns, `.width`, `.height`, `.min_*` and `.max_*` take
signals.

### The Environment

`Environment` is a type-indexed container that flows down the view tree: the type *is* the
key, so there is no registration step and no string names. It carries the theme, the
locale, and any service your app installs, which is how a deeply nested button reaches
shared configuration without every intermediate function taking it as a parameter.

```rust
use waterui::env::{use_env, with};

#[state]
#[derive(Clone)]
struct ApiClient { base_url: Str }

// Seeding, usually in `app(env)` or `.state(&client)` on a container:
env.insert(State(client));                     // in place
let env = env.with(State(client));             // consuming builder, chains
let scoped = env.extending(State(client));     // non-mutating overlay
with(subtree_view, LayoutDirection::RightToLeft)   // free fn: scope a value to one subtree

// Reading, from a view:
use_env(|client: ApiClient| text!("API: {url}", url = Binding::container(client.base_url)))

// Reading, from a handler — same extractors, no ceremony:
button("Send").action(|client: ApiClient| send(&client))

// Reading, where absence is legitimate — the non-panicking form:
let locale = env.get::<Locale>().cloned().unwrap_or_else(|| locales::EN.clone());
```

Inserting the same type twice replaces the earlier value; `Store<K, V>` pairs a value with
a marker type when one type genuinely needs several roles. `.install(plugin)` scopes a
value to a subtree rather than the whole app.

Extraction is fast-fail: a missing type panics with a message naming it. That is
deliberate — wrap the parameter in `Option<T>` (or use `env.get`) where absence is
legitimate. Theme tokens and platform appearance are the one absence that cannot happen:
the runtimes install platform signals (`SystemColorScheme`, `ColorScheme`, `ReduceMotion`),
the framework's default colour and font set, and the style's `install_tokens` before calling
`app(env)`, so `current_color_scheme(&env)`, `system_color_scheme(&env)`, and every `Font`
and colour slot resolve from inside `app(env)` onward.

`.state(&value)` from rule 3 is the same machinery with a narrower scope: it installs into
the environment of one view, and a `State<T>` or `#[state]`-marked parameter reads it back.

### Accessibility is part of construction

Every control takes a mandatory label: `button("Save")`, `toggle("Wi-Fi", &on)`,
`slider("Volume", &level)`, `Picker::new("Sort", items, &choice)`. (The one exception:
`progress(value).label("Downloading")` takes its label as a modifier.) This is not
optional decoration — it drives screen readers *and* it is what `waterui-testing`
queries. To hide a label visually while keeping it in the tree, use the display-mode API,
never drop the label: `.hide_label()` on any labeled control, `.label_style(
LabelDisplayMode::IconOnly)` for icon buttons, `.install(LabelDisplayMode::IconOnly)` for
a whole toolbar. Beyond label, value, hint, role and id, `.a11y_action(name, handler)`
(chainable in declaration order for swipe/drag/long-press actions), `.a11y_adjustable(
increment, decrement)` (custom VoiceOver/TalkBack adjustable controls), `.a11y_geometry(AccessibilityGeometry)`
(the rectangle the element reports: the view's own response rectangle by default,
`Allocation` for the whole assigned frame, or `Region(rect)`), `.a11y_children(
AccessibilityChildren)` (`Automatic`, `ExcludeDescendants`, or `Combine` to merge descendants'
labels in reading order and keep their actions on this element), `.a11y_hidden(hidden)` (static `bool` or reactive signal) and
`.a11y_state(state)` (static `AccessibilityState` or reactive signal) set the rest; the types are in `waterui::accessibility`.

## Component index

Look up exact signatures in [references/components.md](references/components.md); media,
web, graphics, and data rows live in [references/media.md](references/media.md).

| Category | Components |
|---|---|
| Layout | `hstack` `vstack` `zstack` `scroll` `spacer` `grid` `absolute` `overlay` `Divider` |
| Controls | `button` `toggle` `slider` `stepper` `field`/`TextField` `progress` `Picker` |
| Menus | `Menu` `Command` `.context_menu` `Shortcut` `GlobalShortcut` |
| Interaction | `.on_tap` `.gesture` `TapGesture` `LongPressGesture` `DragGesture` `.draggable` `.drop_destination` `.on_hover` `.on_hover_enter` `.on_hover_exit` `.on_hover_move` `.cursor` |
| Text | `text` `text!` `StyledStr` `Code` `RichText` `include_markdown!` `FlowMarkdown` |
| Collections | `List` `ForEach` `Lazy` `BindingList` `SignalCollection` `ScrollController` `Table` `TableColumn` `TableSort` `SortDirection` `table` `col` |
| Content | `Avatar` `Link` `Disclosure` `.badge(n)` `loading()` |
| Navigation | `NavigationView` `NavigationToolbar` `NavigationToolbarItem` `NavigationToolbarPlacement` `Tabs` `Tab` `NavigationStack` `NavigationLink` `NavigationSplitView` `Window` `Window::toolbar` |
| Forms | `#[form]` `form()` `DatePicker` `Calendar` `ColorPicker` `FilePicker` |
| Overlays | `.snackbar_host` `.snackbar_host_with_icons` `Snackbar` `SnackbarManager` `.sheet` `Sheet` `SheetDetent` `Dismiss` `Card` `suspense` `.anchored_overlay` `AnchoredOverlay` `.dialog` `Dialog` `DialogAction` |
| Media | `Photo` `Image` `VideoPlayer` `PlaybackSession` `MediaPicker` |
| Data | `waterui::chart` (13 kinds: `line_chart` `bar_chart` `pie_chart` …) `Map` |
| Graphics | `Canvas` `Barcode` `Svg` `shader!` `ParticleSystem` `GpuView` `ExternalFrameView` icon sets |
| Platform | `WebView` `#[js_api]` `waterui-chromium` `waterui_apple::AppleView` `hydrolysis::AndroidView` |

## Verify before declaring done

WaterUI has a fast headless feedback loop; use it instead of reasoning about whether a
view renders. Neither of these needs a device.

```bash
water preview my_view --backend hydrolysis --theme material3 --output preview.png
cargo nextest run -p my-app
water bench --max-rebuild-ratio 0.2      # frame-time and structural-rebuild budgets
```

`#[preview] fn my_view() -> impl View` renders a view to PNG. `#[waterui::test]` drives
the real accessibility tree with taps and assertions — it is simultaneously an
interaction test and an accessibility check, which is why a component that cannot be
tested this way is a bug rather than a gap. `#[waterui::bench]` + `water bench` verify
frame times and catch unintended structural rebuilds (`max_rebuild_ratio`), and
`water inspector` attaches to a running debug build to inspect frame timings, main-thread
occupancy, live accessibility bounds, and the reactive graph. Details in
[references/testing.md](references/testing.md) and [references/project.md](references/project.md).

Backend selection uses `[platforms.<platform>] backend = "..."` in `Water.toml`;
`--backend` may confirm, but not contradict, that declaration. Without either,
the platform default applies. See [platforms and backends](references/project.md#platforms-and-backends),
including the Hydrolysis requirement for Linux previews.

## Driving the app from an agent

`water mcp` serves the running app to an agent over MCP: run it in the project root and
it builds the app headless, then exposes the live accessibility tree, actions, and
screenshots as tools. The server answers `initialize` and `tools/list` immediately, so
a cold first build does not stall the client handshake — tool calls simply wait for the
build. The app renders through Hydrolysis on a wgpu adapter: a hardware GPU when there
is one, otherwise a software adapter such as Mesa lavapipe, with a warning in the log.
Only a host with neither fails — the app panics at startup naming the missing driver,
the panic appears on `water mcp`'s stderr, and tool calls return the launch failure as
a tool error. `WATER_HYDROLYSIS_FORCE_FALLBACK_ADAPTER=1` makes a software adapter win
over a real GPU, to reproduce a software-adapter run. When the client closes stdio the
server stops the app and exits, so the client owns the session's lifetime.

Both `water create` and `water skill` create this project-level `.mcp.json` if it is
missing. Neither replaces an existing configuration:

```json
{
  "mcpServers": {
    "app": {
      "command": "water",
      "args": ["mcp"]
    }
  }
}
```

For clients that do not read `.mcp.json`, register the same server by hand. Codex, in
`~/.codex/config.toml`:

```toml
[mcp_servers.app]
command = "water"
args = ["mcp"]
```

Cursor, in `.cursor/mcp.json`, uses the same shape as the generated file above.

Once connected, the loop is: `snapshot` to read the tree, `act` (or `pointer` / `key` /
`type_text`) by node id — every mutating tool returns the settled tree, so no follow-up
`snapshot` is needed — `screenshot` when layout or appearance matters, `wait` for
conditions instead of polling, then edit the source and `restart` to rebuild and relaunch
with the changes. Node ids are stable across turns within a session. The full tool
surface — state-filtered selectors, element-anchored pointer input, `settle: false` +
`advance` for stepping through animations frame by frame — is in
[references/mcp.md](references/mcp.md).

`preview` renders a `#[preview]` function or an `expr` expression (e.g. `text("hi")`) and
returns the PNG image content directly — use it to check one component without driving the
whole app.

## TypeScript views

A view can be authored in TypeScript — JSX over the same component catalog — and mounted
from Rust with `tsx!`, which returns an ordinary `View` that slots anywhere a view goes.
The application crate needs `waterui`'s opt-in `ts` feature. The authoring guide is
[docs/jsx.md](https://github.com/water-rs/waterui/blob/dev/docs/jsx.md); the rules that
differ from ordinary Rust views:

- The path is relative to the Rust file that mounts the module, and the module id the
  bundle publishes is that file's path relative to the crate root, extension kept —
  `tsx!("./promo.tsx", …)` in `src/lib.rs` mounts `"src/promo.tsx"`. The macro stats the
  file at compile time but never parses it, and records the mount in a
  `waterui_meta_tsx_*` static for tooling. The current `water` CLI does not read those
  records or bundle `.tsx` modules.
- Props are a struct literal naming a `#[derive(TsProps)]` type; the Rust struct and the
  TypeScript interface are checked against each other by contract hash, so a bundle from
  another build is refused rather than mis-mounted. `String` ⇄ `string`,
  `Binding<T>` ⇄ `Signal<T>`, `Box<dyn Fn()>` ⇄ `() => void`, and snake_case fields
  and unit-enum variants project to `camelCase` by default (overridable with
  `#[ts(rename_all = "...")]` or `#[ts(rename = "...")]`). A module
  that takes no props is `tsx!("./about.tsx")`, typed against `NoProps`. A data type
  nested inside props (a struct, or an enum that becomes a string-literal union or tagged
  object) derives `TsType` from the same `waterui::ts::schema` module; it converts both
  ways across the bridge, and a type that only travels outwards (it carries a callback)
  adds `#[ts(one_way)]`.

```rust
use waterui::ts::schema::TsProps;
use waterui::tsx;
use waterui::Binding;

#[derive(TsProps)]
struct PromoProps {
    headline: String,
    unread: Binding<u32>,
    on_dismiss: Box<dyn Fn()>,
}
```

```rust
let view = tsx!(
    "./promo.tsx",
    PromoProps {
        headline: String::from("Welcome back"),
        unread,
        on_dismiss: Box::new(|| {}),
    }
);
```

- **Attribute order is semantic.** `<Text padding={16} background={…}>` is
  `text(…).padding_with(16.0).background(…)` — the same attributes in another order are
  another view, and a modifier attribute may never arrive through a spread.
- Component tags import from `"waterui"` and resolve against the catalog
  (`<VStack>` `<HStack>` `<Text>` `<Button>` `<Toggle>` `<Slider>` `<List>` `<Tabs>` …),
  with `<Show>` `<For by>` `<Suspense>` `<Box>` for control flow and `createSignal`,
  `createMemo`, `createResource`, `createContext`/`useContext`, `useTheme`, `useLocale`, `t` from the same
  module. Runtime JS strings and `<Avatar name>` are verbatim; only JSX literal/interpolated
  text (`{ key }` / `{ key, args }`) and `t` calls look up `TranslationCatalog`.
- Async data is `const [user, { refetch }] = createResource(source, fetcher)`. `user()` is
  `undefined` until the first value, so read it as `user()?.name`; `<Suspense fallback>`
  waits for the resources its children read, once. `user.error` holds a failure. A Rust
  fetcher is a `waterui::ts::AsyncCallback<A, T>` prop, `(arg0: A) => Promise<T>` in TSX.
- Tests are ordinary `#[waterui::test]`s over the mounted tree. The test host loads its
  bundle from the path in the `WATERUI_TS_BUNDLE` environment variable; `water` has no
  `test` subcommand and `water preview` does not set it, so a `tsx!` mount fails naming
  the variable unless the run is given a built bundle. A test that mounts no TypeScript
  needs none.
- The engine differs by platform: JavaScriptCore on iOS, macOS, tvOS and visionOS;
  QuickJS-NG on Android, Linux and Windows; **unsupported on watchOS** — the platform
  has no JavaScriptCore and embedding QuickJS-NG there is not supported.

## Gotchas worth memorizing

| Symptom | Cause | Fix |
|---|---|---|
| UI never updates | `.snapshot()` in a view body | pass the binding |
| State resets on every keystroke | `watch` rebuilding the subtree | `text!` / signal-taking API / `VStack::for_each` |
| `no function or associated item named 'new'` on `Binding` | `Binding::new` does not exist | `Binding::i32(v)` / `Binding::container(v)` / `Binding::default()` |
| `cannot find function 'when'` | not in the prelude | `use waterui::widget::condition::when;` |
| Rounded corners look wrong on non-square sizes | `CornerRadius::fraction(r)` scales with the shorter side | `RoundedRectangle::new(points)` for points, or `Capsule` |
| A background task dies instantly | the `spawn_local` handle cancels on drop | `.detach()` it |
| `LongPressGesture` constructor mismatch | `new()` takes no args; timeout via `.minimum_duration(Duration)` | `LongPressGesture::new().minimum_duration(Duration::from_millis(500))` |
| `.is_empty()` missing on a string signal | different name | `.str_is_empty()`, `.str_len()`, `.str_contains(..)` |
| Wrong binding arrives in a handler | positional `.state()` extraction | first `.state()` → first parameter of that type |
| Scrolling or list updates are janky | `watch` over a `Vec` | `List::for_each` / `VStack::for_each` / `SignalCollection` |
| `ForEach<..>: View is not satisfied` | `ForEach` is a collection, not a view | `VStack::for_each(..)`, or hand it to a container |
| `.title("Inbox")` rejected | navigation titles use `.navigation_title(..)`, `.title()` on `Text` is font style | `.navigation_title("Inbox")` or `NavigationView::new(title, content)` |
| A test's wait can never fail | query `.wait_for_existence(..)` returns `bool` | wrap it in `assert!` |
| `use of undeclared crate 'tracing'` | logging is re-exported | `use waterui::log::debug;` then `debug!(..)` |
| `borrowed data escapes outside of function` | views are `'static` | `&'static str` / `Str` / `impl IntoText`, or `impl View + use<>` |
| type annotations needed after `binding(v)` | `binding` takes `impl Into<T>` | `Binding::i32(0)` etc., turbofish, or annotate |

Rust rules still apply on top of these: no `println!` (import `waterui::log::debug` and
use `debug!`, surfaced by `water run --logs debug`), and nothing blocking on the UI thread — use
`.action_async`, `.task(..)`, or `waterui::task::{spawn_local, sleep}` with `.detach()`.
