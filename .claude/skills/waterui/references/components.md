# Component catalog

Signatures verified against the WaterUI source and compiled. Everything here is reachable
from `use waterui::prelude::*;` unless an explicit import is shown.

**Feature gates.** `waterui`'s default features are `avatar`, `cpu-time`, `link`, `list`,
`table`, `navigation`, `menu`, the standard form/control features (`calendar`, `color-picker`,
`date-picker`, `file-picker`, `multi-date-picker`, `picker`, `secure-field`, `slider`,
`stepper`, `text-field`, `toggle`, `validation`), `canvas`, `gpu`, `assets`, `dialog`,
`snackbar`, `highlight`, `locale-datetime`, `locale-list`, and `locale-relative-time`.
Everything else is opt-in, chiefly `image`, `video`, `video-gpu`, `camera`, `map`, `map-gpu`,
`webview`, `flow-markdown` (also gates `RichText` and `include_markdown!`), `math`,
`markdown-math`, `navigation-restoration`, `haptics`, `hotkey`, `capture`, `inspector`,
`remote`, `ts`, `ts-ota`, `widgets`, `transition`, and the component features `chart`,
`barcode`, and `particle`. `all` turns on the full set except `ts`, `ts-ota`, `math`,
`markdown-math`, `widgets`, `camera`, and `erased-dispatch`. A missing module here is
usually a missing feature in `Cargo.toml`, not a wrong path:

```toml
waterui = { version = "…", features = ["webview"] }
```

**Component crates.** Charts, barcodes, particles, math formulas, and maps are re-exported behind
facade features — `waterui::chart::LineChart`, `waterui::barcode::Barcode`,
`waterui::particle::ParticleSystem`, `waterui::math::view::Math`, `waterui::map::Map`, and
`waterui::canvas` for the drawing API. A direct dependency on the crate (`waterui-chart`,
`waterui-math`, `waterui-map`) names the same types. "Could not find `chart` in `waterui`"
therefore means the feature is off:

```toml
waterui = { version = "…", features = ["chart", "barcode", "particle", "canvas", "math", "map"] }
```

One more manifest fact worth knowing: `default-features = false` is a real pattern for
lean builds, but then *every* needed feature must be listed explicitly. Inside a Cargo
workspace, feature unification from sibling crates can make an under-declared manifest
compile anyway — a green build there is not evidence the manifest is right.

## Contents

- Naming conventions
- Layout containers
- Absolute placement and overlays
- Anchored overlays (popovers, tooltips)
- Scrolling
- Controls
- Menus, commands, context menus
- Text
- Lists and collections
- Forms and pickers
- Overlays: snackbars, cards, suspense, full screen
- Badges, avatars, tables, focus
- Accessibility modifiers
- Dialogs (alerts, confirmations)

Media, web views, GPU graphics, charts, and maps have their own reference:
[media.md](media.md).

## Naming conventions

Two entry points per component, deliberately:

- **`Type::new(...)`** is the general constructor. It accepts the most general shape the
  component can render — arbitrary label views, raw configuration.
- **`lowercase(...)`** is the ergonomic constructor. It takes narrower, friendlier input
  (`impl IntoLabel`, `impl IntoText`) so string literals flow into the localized text
  pipeline, arbitrary reactive signals (`map`, `zip`, `select`, `s!(..)`, `Binding`,
  `Computed`) work directly without `.computed()`, and controls pick up correct default
  accessibility semantics.

The types behind the everyday lowercase constructors: `button` → `Button`, `toggle` →
`Toggle`, `slider` → `Slider`, `stepper` → `Stepper`, `field` → **`TextField`** (not
`Field`), `progress` → `Progress`, `picker` → `Picker`, `label` → `Label`. All are in the
prelude. `Toggle::new`, `TextField::new` and `Picker::new` take the same `impl IntoLabel`
as their lowercase forms; `Button::new`, `Slider::new` and `Stepper::new` take a finished
`Label`, so write `slider("Volume", &level)` rather than `Slider::new("Volume", &level)`.

There is no `Type::custom(...)` anywhere; if you find yourself looking for one, `new` is
it. `progress(..)` takes its label as a `.label(..)` modifier rather than a
first argument — the one control that does.

## Layout containers

```rust
hstack((a, b, c))        // horizontal
vstack((a, b, c))        // vertical
zstack((back, front))    // depth, later children on top
```

Common modifiers on stacks:

```rust
.spacing(8.0)
.leading()   // or .alignment(Leading); hstack aligns vertically: .top() / .centered() / .bottom()
.padding()  /  .padding_with(16.0)  /  .padding_with(EdgeInsets::vertical(10.0).with_horizontal(16.0))
.padding_on(EdgeSet::TOP, 8.0)  /  .padding_on(EdgeSet::LEADING | EdgeSet::TOP, 12.0)
```

`.padding()` is 14 pt on every edge. `.padding_with` takes `impl IntoSignal<EdgeInsets>`: a
bare number (every edge), a `[top, leading, bottom, trailing]` array, an `EdgeInsets` (using
`EdgeInsets::vertical(v)` / `EdgeInsets::horizontal(h)` and `.with_horizontal(h)` /
`.with_vertical(v)` / `.with_top(..)` for named axes), or a signal of one.
`.padding_horizontal(x)` / `.padding_vertical(x)` pad one axis, and `.padding_on(edges, x)`
pads any `EdgeSet` combination (`TOP`, `LEADING`, `BOTTOM`, `TRAILING`, `HORIZONTAL`,
`VERTICAL`, combined with `|`) with a signal-valued amount. Bare `(v, h)` pairs do not
convert to `EdgeInsets` — always name both axes. The array order is `[top, leading, bottom,
trailing]` (SwiftUI's order, not CSS).

Alignment is a token or a method, never the qualified constant: `vstack(..).leading()` or
`.alignment(Leading)`, `hstack(..).top()`, `zstack(..).top_leading()`. The tokens
(`Leading`, `Trailing`, `Center`, `Top`, `Bottom`, `FirstBaseline`, `LastBaseline`, and the
corners `TopLeading` …) convert only into the axis they are legal for, so
`vstack(..).alignment(Top)` does not compile.

Children are a tuple for a fixed set. For a runtime-length static set, collect — the
iterator item must be a single concrete type, so a helper whose branches differ returns
a `OneOfN`:

```rust
let row: HStack<_> = tabs.iter().map(|t| button(t.label()).action(|| {})).collect();
let tiles: VStack<_> = (0..6).map(photo_tile).collect();   // photo_tile: fn(usize) -> impl View
```

Spacing and separation:

```rust
spacer()                    // flexible, absorbs leftover space
spacer_min(12.0)            // flexible with a floor
spacer().height(16.0)       // fixed vertical gap; .width(12.0) for horizontal
Divider                     // a separator line (a unit struct, no call)
```

Frame modifiers exist per-axis as well as paired:

```rust
.size(w, h) / .width(w) / .height(h)
.min_size(w, h) / .max_size(w, h)
.min_width(w) / .min_height(h)                     // single-axis floors
.max_width(w) / .max_height(h)                     // single-axis caps
.max_width(f32::INFINITY)                          // idiom: stretch to full container width
```

Every sizing shortcut on a view takes a literal or signal (`IntoSignalF32`) and returns a
`Frame`, so `.height(height_signal)` and `.width(120.0).max_height(height_signal)` are both
reactive; `.alignment(...)` accepts `Alignment` or an alignment token (`TopLeading`, `Center`,
…). `.min_width`/`.min_height` are how you reserve stage space for a scaled or rotated child
that overflows its intrinsic size. Views also take `.ideal_width(w)` / `.ideal_height(h)`
(signals): the size requested when the parent proposes nothing. Unlike `.width(w)`, which pins
the minimum, ideal and maximum together, it leaves the frame free to be smaller or larger when
the parent does propose a size.

Two more sizing modifiers:

```rust
.aspect_ratio(16.0 / 9.0)                          // width : height; defaults to ContentMode::Fit
.aspect_ratio(1.0).content_mode(ContentMode::Fill) // returns AspectRatio; Fill covers the offer
.layout_priority(1)                                // a stack compresses its lowest-priority children first
```

To read back a view's committed placed size (for adaptive layouts driven by available width rather than window or platform checks), attach `.report_size(&Binding<Size>)`. The binding is written after layout commits only when the size changes and never feeds back into layout proposals:

```rust
let size = Binding::container(Size::zero());
let adaptive = when(size.map(|s| s.width > 600.0), two_column)
    .otherwise(one_column)
    .max_width(f32::INFINITY)
    .report_size(&size);
```

`.horizontal_alignment_guide(HorizontalAlignment::Leading, |d| d.size.width / 2.0)` and
`.vertical_alignment_guide(VerticalAlignment::Center, |d| ..)` move where a view's guide
sits, so a stack aligned on that guide lines the view up there; the size and placement of the
view itself are unchanged. The closure is `Fn(&ViewDimensions) -> f32` and returns points;
`d.horizontal(guide)` / `d.vertical(guide)` read another guide's current value.

Safe areas: content is inset from notches and home indicators by default; a full-bleed
layer opts out with `.ignore_safe_area(EdgeSet::ALL)` (`EdgeSet` has `top`/`leading`/
`bottom`/`trailing` fields and the consts `ALL`, `NONE`, `TOP`, `BOTTOM`, `HORIZONTAL`,
`VERTICAL`). The safe area has two regions per edge — `container` (bars, cutouts, window
chrome) and `keyboard` (the software keyboard) — and `.ignore_safe_area` takes an
`Into<IgnoreSafeArea>`: `SafeAreaRegions::KEYBOARD.on(EdgeSet::BOTTOM)` lays a view under
the keyboard but above the container inset, `SafeAreaRegions::CONTAINER` / `ALL` name the
other combinations, and a bare `EdgeSet` ignores every region.

Visual transforms never affect layout. `.scale(factor)` / `.scale_xy(x, y)` and `.rotation(angle)` pivot on the
centre; `.scale_from(factor, Anchor::TOP_LEFT)` / `.scale_xy_from(x, y, Anchor::TOP_LEFT)` and `.rotation_from(Angle::degrees(45.0), Anchor::TOP_LEFT)`
pivot on an `Anchor` (in the prelude; normalized, `(0, 0)` top-left: `CENTER`, `TOP_LEFT`,
`TOP_RIGHT`, `BOTTOM_LEFT`, `BOTTOM_RIGHT`, or `Anchor::new(x, y)`). Factors and angles take
signals (`Angle::degrees(..)`, `Angle::radians(..)`, `Angle::turns(..)`, `Angle::{ZERO, QUARTER, HALF, FULL}`); the anchor is a plain value.

Grid — `Grid`, `grid`, and `grid_row` are in the prelude. Static rows go in
a tuple (different view types per row) or an array/`Vec` (uniform row type). For
dynamic `Identifiable` collections, `Grid::for_each(columns, data, builder)` builds a
reactive grid that diffs per item and virtualizes visible rows inside a vertical
`scroll(..)` or a `scroll_both(..)` (call `.eager()` to realize all cells upfront).
Under `scroll_both` the width proposal is unspecified, so each column sizes to the
widest cell realized in it so far — growing only as newly visible cells report
wider widths; under a finite width proposal columns divide equally like a static
grid. Both static and reactive
grids accept `.spacing(gap)` or separate `.horizontal_spacing(x).vertical_spacing(y)`:

```rust
grid(3, (
    grid_row((a, b, c)),
    grid_row((d, e)),          // short rows are fine
))
.spacing(10.0)

scroll(
    Grid::for_each(2, items, |item| text(item.title))
        .horizontal_spacing(8.0)
        .vertical_spacing(12.0),
)
```

## Absolute placement and overlays

`absolute((a, b, c))` fills its parent and hands every child the full bounds — what a
window-filling overlay layer needs; a content-sized `zstack` mis-anchors its children as
soon as the window is larger than the content. Children place themselves with the
`PositionExt` methods and `PinConstraints` (both in the prelude):

```rust
absolute((
    map_view().pin(PinConstraints::all(0.0)),                 // stretch to fill
    status_panel()
        .size(220.0, 64.0)
        .position_in(UnitPoint::TOP_LEADING)
        .anchor(UnitPoint::TOP_LEADING)
        .offset(16.0, 16.0),                                  // offsets — these are signal slots
    controls()
        .position_in(UnitPoint::BOTTOM_TRAILING)
        .anchor(UnitPoint::BOTTOM_TRAILING),
    dot().pin(PinConstraints::new().trailing(12.0).bottom(12.0).width(28.0).height(28.0)),
))
```

For a two-view stack where one just floats above the other, the `overlay` free function
is simpler — sizing follows the base:

```rust
overlay(player, buffering_indicator).height(360.0)
```

## Anchored overlays (popovers, tooltips)

`.anchored_overlay(...)` presents content next to the view it modifies — above all other
content in the window — while its `Binding<bool>` is true. The backend places it against
the anchor's declared edge, flips to the opposite edge when the preferred side has no
room, and clamps it inside the window. By default a pointer or touch down outside it writes
`false` back to the binding (the event still reaches its target):

```rust
use waterui::metadata::anchored_overlay::{
    AnchoredOverlay, AnchorEdge, EdgeAlignment, Clamp, Dismissal,
};

let open = Binding::bool(false);
let placed = binding(AnchorEdge::Top);
button("Options")
    .action(|State(open): State<Binding<bool>>| open.toggle())
    .state(&open)
    .anchored_overlay(
        AnchoredOverlay::new(&open, move || popover_body()) // a fresh view per presentation
            .edge(AnchorEdge::Top)                     // Top / Bottom / Leading / Trailing
            .alignment(EdgeAlignment::Center)          // Start / Center / End along the edge
            .gap(4.0)                                  // points away from the anchor
            .flip(true)                                // flip to the opposite edge on overflow
            .clamp(Clamp::Window { margin: 2.0 })      // stay inside the window
            .dismissal(Dismissal::OutsideInteraction)  // or Manual — only the binding closes it
            .placed_edge(&placed),                     // the edge actually used, after any flip
    )
```

Leading/trailing follow the layout direction; `Start`/`End` are leading/trailing along
the top and bottom edges and top/bottom along the leading and trailing edges. Unlike
`.context_menu`, the overlay takes a `move ||` builder producing arbitrary `impl View`
content — every presentation calls it, so state shared between presentations lives in
`Binding`s the caller owns and the builder captures. `placed_edge` lets the content grow
out of, or point at, the anchor from the right side after a flip, and handlers inside
the overlay can extract `Dismiss` (`|dismiss: Dismiss| dismiss.dismiss()`) to close it.
This is the popover primitive; for plain hover/focus/long-press text tooltips, attach
`.tooltip("Close tab")` (any `impl IntoText`, empty string hides) directly to any view.

## Scrolling

```rust
scroll(content)              // vertical
scroll_horizontal(content)
scroll_both(content)
```

Programmatic scrolling goes through a `ScrollController`, which is explicit and
repeatable. `List` addresses row identity (`ScrollController<Id>` matching the
`Identifiable::Id` or `.tag(id)` of its rows); `ScrollView` accepts either
`&ScrollController<Point>` for content coordinates or `&ScrollController<Id>`
to scroll to an item by identity inside any descendant `VStack::for_each` /
`HStack::for_each` / `ZStack::for_each` collection (even when wrapped in
padding or headers). A request carries an optional animation: `scroll_to` jumps,
`animate_to` moves along the animation's curve. An `animate_to` on a `List` or
virtualized stack further than 100 items away jumps to within 100 items of the
target first and animates only the final stretch — it never flies the viewport
through the items between. A controller's `.position()` is a read-only signal of
the last position the backend reported (`None` until the first layout) with
`offset()`, `at_start()` and `at_end()` — a follow-tail view reads `at_end`.
`ScrollView::report_offset(&Binding<Point>)` writes the content offset as it
moves, for chrome that follows the scroll; the binding is written only, never
read.

```rust
let rows = ScrollController::<u64>::new(0);
let list = List::for_each(records.clone(), row_view).scroll_controller(&rows);
rows.scroll_to(50_000);                          // jump by item id — does not materialize rows 0..50_000
rows.animate_to(50_000, Animation::default());   // glide with the platform's smooth scroll
let at_end = rows.position().map(|p| p.is_some_and(|p| p.at_end()));

let by_id = ScrollController::<u64>::new(0);
let feed = scroll(VStack::for_each(records, row_view)).scroll_controller(&by_id);
by_id.animate_to(50_000, Animation::default());  // scroll a ScrollView to an item by identity

let offset = ScrollController::<Point>::new(Point::zero());
let reported = Binding::container(Point::zero());
let view = scroll(content).scroll_controller(&offset).report_offset(&reported);
let lifted = reported.map(|o| o.y > 0.0);        // e.g. lift a top bar once content passes under it
offset.scroll_to(Point::new(0.0, 2_400.0));
offset.animate_to(Point::new(0.0, 2_400.0), Animation::ease_in_out(Duration::from_millis(400)));
```

### Paging (`Pager`)

`Pager` is a horizontal paging container with platform snapping physics and an
accessible page indicator shown by default (opt out with `.hide_page_indicator()`).
Pages are addressed by identity — `.tag(...)` on a fixed tuple/list of pages, or
`Identifiable` item ids via `Pager::for_each`:

```rust
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Welcome,
    Sync,
    Done,
}

let step = binding(Step::Welcome);
let onboarding = Pager::new(
    &step,
    (
        text("Welcome").tag(Step::Welcome),
        text("Sync").tag(Step::Sync),
        text("Done").tag(Step::Done),
    ),
);

let selected_card = Binding::u64(1);
let carousel = Pager::for_each(&selected_card, records, |r| text(r.title))
    .hide_page_indicator();
```

## Controls

Every control's first argument is its accessibility label. That is a requirement of the
API, not a convention. To hide a label *visually* while keeping it for assistive tech and
for `waterui-testing` queries, use the display-mode API — never drop the label:

```rust
slider("Sensitivity", &level).range(0.5..=3.0).hide_label()   // exists on every labeled control
button(label("Locate").icon(lucide::locate_fixed())).label_style(LabelDisplayMode::IconOnly).action(|| {})
toolbar_row().install(LabelDisplayMode::IconOnly)             // scope a mode to a whole subtree
```

`LabelDisplayMode` variants: `Automatic`, `TitleAndIcon`, `TitleOnly`, `IconOnly`,
`Hidden`. `.hide_label()` is the shorthand for `Hidden`. `IconOnly` on a label with no icon
renders its title instead, so install it freely on a toolbar and give each label an
`.icon(..)`. The label text remains the test-query key even when hidden.

```rust
button("Save")                              // Button<_, NoAction>: not a View until .action / .action_async is set
    .action(handler)                        // -> Button<_, impl FnMut(&Environment)>
    .action_async(|| async { … })           // single-flight: disables interaction & reports busy until completion or drop
    .pending(&saving)                       // mirrors in-flight state into &Binding<bool>; composes before or after .action_async
    .keyboard_shortcut(Shortcut::new('s').command()) // fires while mounted & enabled; preserved in From<Button> for Command
    .style(ButtonStyle::Plain)              // Automatic | Plain | Link | Borderless | Bordered | BorderedProminent
                                            // | Glass | GlassProminent (Liquid Glass capsules on Apple;
                                            //   bordered / bordered-prominent elsewhere)
    .size(ControlSize::Large)               // ExtraSmall..=ExtraLarge; buttons default to Small
    .state(&value)                          // inject handler state (repeatable)

button(text!("{edit_label}")).action(|| {}) // a text! satisfies IntoLabel: reactive button titles need no watch

// Scope a ControlSize to every control in a subtree; explicit .size(..) overrides it:
hstack((
    button("Apply").action(|| {}),
    toggle("Auto", &enabled),
    stepper("Count", &count),
    field("Tag", &address),
    button("Primary").size(ControlSize::Large).action(|| {}),
))
.control_size(ControlSize::Small)

toggle("Wi-Fi", &enabled)                   // &Binding<bool>
Toggle::new("Wi-Fi", &enabled).style(ToggleStyle::Switch)     // Automatic | Switch | Checkbox; .switch() / .checkbox()
toggle("Select all", &all).checkbox().mixed(some_selected)    // impl IntoSignal<bool>; dash indicator + mixed a11y, tap sets true
slider("Volume", &level).range(0.0..=1.0)   // &Binding<T: SliderValue> (f32, f64, ints); range/step accept signals
slider("Volume", &level).size(ControlSize::Large)      // sliders default ExtraSmall
    .value_formatter(|v| Str::from(format!("{v:.0}"))) // shown above the thumb while dragging
slider("Volume", &level).step(0.1).min_value_label("Quiet").max_value_label("Loud")
stepper("Quantity", &count)                 // &Binding<T: StepperValue> (i32, u32, i64, usize, ...)
stepper("Items", &count).range(0..=100).step(5)   // range and step accept signals
stepper("Items", &count).value_formatter(|n| format!("{n} items"))   // inline value text; T: Into<StyledStr>
field("Email", &address)                    // &Binding<Str>; supports .size(ControlSize)
field("Search", &query).on_submit(handler)  // Return in a line-limited field runs it
field("Search", &query).plain()             // borderless, chromeless field (or .style(TextFieldStyle::Plain))
TextField::new("Username", &name).prompt("Enter your username")   // placeholder ≠ label
TextField::new("Notes", &notes).unlimited_lines() // multi-line: Return inserts a line break
use waterui::component::text_field::{
    Capitalization, ContentType, KeyboardType, SubmitLabel,
};   // NOT in the prelude
// .content_type declares what the field means, for autofill — it is what
// makes Apple offer the received SMS code, and implies keyboard, capitalization
// and autocorrection defaults unless overridden
TextField::new("Verification code", &code)
    .keyboard(KeyboardType::Number)
    .content_type(ContentType::OneTimeCode)
field("Name", &name)
    .autocapitalization(Capitalization::Words)
    .autocorrect(false)
    .submit_label(SubmitLabel::Next)
field("Price", &price).keyboard(KeyboardType::Decimal)
// .selection_menu adds commands to the selected-text menu; a command takes the
// field's live selection as a handler parameter
TextField::new("Note", &note).selection_menu((
    "Bold".action(|selection: TextSelection| {
        let marked = format!("**{}**", selection.selected_text());
        selection.replace(&marked);
    }),
))
progress(fraction)                          // impl IntoSignal<f64>
progress(fraction).label("Downloading")     // its label is a modifier — the one exception
progress(fraction).style(ProgressStyle::Circular)  // or Linear / Loading (shorthands: .circular(), .linear())
loading()                                   // indeterminate progress
link("Docs", "https://waterui.dev")         // a Link-style button that opens the URL
```

Style shorthands on `Button` — `.plain()`, `.link()`, `.borderless()`, `.bordered()`,
`.bordered_prominent()` — equal `.style(..)` and work before or after `.action(..)`.
`.borderless()` is the idiomatic toolbar-button style; `Link` shows the
pointing-hand cursor on pointer platforms. `.size(ControlSize)` is available on
`Button`, `Toggle`, `Menu`, `Slider`, `Picker`, `Stepper`, `TextField`, and
`DatePicker`; omitting it inherits the nearest ambient `.control_size(ControlSize)`
from the surrounding subtree (`ControlSize` is a `Plugin` with concrete variants
`ExtraSmall`..=`ExtraLarge`) before falling back to each control's default (`ExtraSmall`
for `Slider`, `Small` for the other seven). `TextField::line_limit(impl IntoNonZeroUsizeSignal)` caps the
lines — a plain count like `.line_limit(4)`, `.unlimited_lines()` for unlimited multi-line input, or a signal producing `Option<NonZeroUsize>` to toggle it; `TextField::new(label, &value)` accepts both `&Binding<Str>` and `&Binding<StyledStr>` via `TextFieldValue`. `TextField::style(TextFieldStyle)` (shorthand `.plain()` for `TextFieldStyle::Plain`, or subtree `.text_field_style(TextFieldStyle)`) drops platform bezel, border, and fill while keeping input, focus, and accessibility intact. `Switch` and `checkbox` map to different accessibility roles (`SWITCH` vs `CHECKBOX`), which matters to
tests. `ToggleStyle::Automatic` reads the ambient `ToggleStyle` installed in the environment
(`.with(ToggleStyle::...)`) first, then the backend's platform default (`Switch` on
Hydrolysis and iOS, `Checkbox` on macOS AppKit). On Hydrolysis, `Role::toggle(ToggleStyle::Automatic)`
maps to `Role::SWITCH`. A switch with a visible label fills the
width it is offered (label leading, switch trailing); a checkbox and a toggle with a
hidden label are content-sized. Chaining `.mixed(signal)` (`impl IntoSignal<bool>`) on a
checkbox renders the indeterminate dash and reports `CheckedState::Mixed` while the signal
is `true`, and activating it resolves the binding to `true`.

### Custom button and toggle styles

Implement `CustomButtonStyle`, `PrimitiveButtonStyle`, or `CustomToggleStyle`, and pass an
instance either to a single control with `.style(..)` or to an entire subtree with
`.button_style(..)` / `.toggle_style(..)`. `CustomButtonStyle` and `CustomToggleStyle`
receive the semantic `label()` / `into_label()`, interaction-state signals (`is_pressed()`,
`is_hovered()`, `is_focused()`, `is_disabled()`, `interaction_state()`), `role()` / `is_on()` / `mixed()`,
and automatically preserve tap activation, disabled gating, and accessibility semantics;
`PrimitiveButtonStyle` receives `trigger()` so the style owns its gesture.
An explicit `.style(..)` on a control wins over an enclosing subtree hook, and an inner
`.button_style(ButtonStyle::Bordered)` or `.toggle_style(ToggleStyle::Checkbox)` overrides
an outer custom style.

```rust
use waterui::gesture::TapGesture;
use waterui::theme::color::{Accent, Error, SurfaceVariant};

struct PillButtonStyle;

impl CustomButtonStyle for PillButtonStyle {
    fn make_body<L: View>(&self, configuration: ButtonStyleConfiguration<L>) -> impl View + use<L> {
        let base = if configuration.role() == Some(ButtonRole::Destructive) {
            Color::new(Error)
        } else {
            Color::new(SurfaceVariant)
        };
        let bg = configuration
            .is_pressed()
            .select(Color::new(Accent), base);
        configuration
            .into_label()
            .padding_with(EdgeInsets::vertical(8.0).with_horizontal(16.0))
            .background(bg)
            .clip(Capsule)
    }
}

struct DoubleTapButtonStyle;

impl PrimitiveButtonStyle for DoubleTapButtonStyle {
    fn make_body<L: View>(
        &self,
        configuration: PrimitiveButtonStyleConfiguration<L>,
    ) -> impl View + use<L> {
        let trigger = configuration.trigger().clone();
        configuration
            .into_label()
            .padding_with(EdgeInsets::vertical(8.0).with_horizontal(16.0))
            .gesture(
                TapGesture::repeat(NonZeroU32::new(2).unwrap()),
                move |_: TapEvent| {
                    trigger.trigger();
                },
            )
    }
}

struct PillToggleStyle;

impl CustomToggleStyle for PillToggleStyle {
    fn make_body<L: View>(&self, configuration: ToggleStyleConfiguration<L>) -> impl View + use<L> {
        let bg = configuration
            .is_on()
            .select(Color::new(Accent), Color::new(SurfaceVariant));
        hstack((
            configuration.into_label(),
            spacer(),
            ().size(44.0, 26.0)
                .background(bg)
                .clip(Capsule),
        ))
    }
}

let styled = button("Delete")
    .role(ButtonRole::Destructive)
    .style(PillButtonStyle)
    .action(|| {});

let scoped = vstack((
    button("Save").action(|| {}),
    button("Reset").style(DoubleTapButtonStyle).action(|| {}),
    toggle("Wi-Fi", &enabled),
))
.button_style(PillButtonStyle)
.toggle_style(PillToggleStyle);
```

`Label` composes text with an icon; `Label::new` makes a whole composed row read as one
accessibility node:

```rust
use waterui::component::label::label;       // also in the prelude
use waterui_icons_material_icon as mdi;     // icons come from an icon-set crate (styling.md)

label("Compose").icon(mdi::pencil())
label("Delete").icon(mdi::delete()).trailing()      // icon after the text; .leading() is the default side
label("Mode").icon(mdi::tune()).display_mode(LabelDisplayMode::TitleAndIcon)

// General form: semantic text + arbitrary content, ONE node for assistive tech.
// The content is a builder closure — it may run again, so clone what it captures.
Label::new(text!("{sender}, {subject}"), move || message_row(message.clone()))
```

`.icon(..)` accepts any cloneable view, not only an icon-set glyph. On Apple
platforms, `SfSymbol::HOUSE` (defined in `waterui-backend-core` under
`target_vendor = "apple"` and re-exported by both `waterui-apple` and
`hydrolysis`) is realized natively by the Apple backend — and projected directly
into menus, toolbars, and tab bars — as well as through the OS symbol catalog by
Hydrolysis on macOS and iOS; other icons are rasterized when placed in platform
chrome. `.icon(..)` panics on a `Label::new` label.

## Menus, commands, context menus

`Menu` is a view (a popup surface) whose items are a `MenuView`: tuples, arrays, `Vec`,
or `Option` of `Command`, `Button`, `Divider`, `MenuItem`, or a nested `Menu`. The trigger
button takes `.style(ButtonStyle)` and `.size(ControlSize)`:

```rust
Menu::new("Choose an Option", (
    "Option A"
        .action(|State(sel): State<Binding<String>>| sel.set_from("A"))
        .state(&selected),
    Divider,                                   // becomes a separator inside a menu
    Menu::new("More", ( "Nested".action(nested_handler), )),
))
```

That `"Option A".action(..)` is `CommandExt`, blanket-implemented for every
`impl IntoLabel`: the receiver is the *label* and the result is a `Command` — not a
button. A `Button` also converts into `MenuItem` and `Command`, so one definition can serve
a toolbar, a menu, and a keyboard shortcut. `Command` has its own builder chain:

```rust
"Copy"
    .action(copy_handler)
    .state(&clipboard)                         // handler state, per command
    .disabled(nothing_selected)                // signal of bool
    .selected(checked)                         // signal of bool: a checked / toggled row
    .subtitle("Copy the selection")            // secondary line under the label
    .shortcut(Shortcut::new('c').command())
"Delete".action(delete_handler).destructive()  // red in every menu; == .role(ButtonRole::Destructive)
"Delete".action(delete_handler).shortcut(Shortcut::new(ShortcutNamedKey::Delete))
Shortcut::new('s').command().shift()           // ⇧⌘S; also .option() and .control()
```

A shortcut key is a `char` or a `ShortcutNamedKey` (or `ShortcutKey::try_from(NamedKey)`). `.command()` is the platform's primary
modifier: ⌘ on Apple, Ctrl elsewhere. Use `Button::keyboard_shortcut(shortcut)` to bind a
chord directly on a mounted button (it fires while the button is mounted and enabled, respects
modal occlusion, and carries over when converting `Button` into `Command`), and
`shortcut.matches(&press)` to match a `Shortcut` against a `KeyPress` in `.on_key_press(..)`
without branching on platform modifiers. When a chord is live depends on where the command
sits: a mounted `Button` or `Menu` arms its chords while mounted, a `.context_menu`
arms them only while it is open, and `App::menu_bar` arms them app-wide. A chord without
Ctrl, Alt or Super does not fire while a text field has focus — that press is typing.

`App::menu_bar(..)` takes a `Menu`, or a tuple, array or `Vec` of them. macOS and Windows
draw it as the system menu bar and iOS feeds it to the system main menu; Linux, the web
and headless hosts draw nothing but keep the shortcuts armed:

```rust
use waterui::app::App;

App::new(env)
    .window(Window::new("", move || content()))
    .menu_bar(Menu::new("File", (
    "Save".action(save).shortcut(Shortcut::new('s').command()),
    Divider,
    MenuItem::CloseWindow,
    MenuItem::Quit,
)))
```

Two items stand for platform commands instead of carrying an action: `MenuItem::Quit`
and `MenuItem::CloseWindow`. Each renders with the platform's own label and chord, acting
through the termination machine or the window's own close path. macOS's menu bar never
shows `Quit` — the standard application menu already has it — but a menu a window mounts
does. A platform that cannot quit or close a window omits them, so a portable menu declares
them unconditionally. The close chord is decided once for the whole application from its
declared menu bar, and every Close Window item carries it. ⌘W is not reserved — an
application may bind it on its own commands (a tabbed app's Close Tab): the chord is
then ⇧⌘W when no declared command binds ⇧⌘W, and no chord at all when the application
binds both.

`.context_menu(items)` attaches a long-press / right-click menu to ANY view and takes the
same `MenuView` content. Attach `.state(..)` to each command, not to the menu:

```rust
text("Long press me").padding().context_menu((
    "Copy".action(copy_handler).state(&clipboard),
    Divider,
    "Paste".action(paste_handler).state(&clipboard),
))
```

For more than rows, pass a `ContextMenu`: `.preview(view)` shows content while the menu is
open (a lifted preview on iOS), and `.accessory(view)` adds an interactive view alongside the
commands — a native row in the macOS `NSMenu` (pointer-only, no text entry), a popover
with the commands on iOS. Choosing an item dismisses the menu; acting in the accessory does
not, so call `DismissContextMenu` (extracted with `Use`) to close it:

```rust
text("Hello").context_menu(
    ContextMenu::new((
        "Reply".action(|| {}),
        "Delete".command().action(|| {}).destructive(),
    ))
    .accessory(button("Like").action(|dismiss: DismissContextMenu| dismiss.dismiss())),
)
```

## Text

```rust
text("Static string")
text!("Reactive {value}")
text!("{n} items", n = count.clone())
```

`text!` is also the translation pipeline — the whole literal is a catalog key, plurals use
a `{#count}` selector, and slot arguments are moved into the macro (pre-clone signals you
still need). See [i18n.md](i18n.md).

Both carry the full font API:

```rust
.title() .headline() .subheadline() .body() .caption() .footnote()
.font_size(18.0) .bold(true) .italic(true) .font(font::Caption) .foreground(color)
.weight(font::FontWeight::SemiBold) .monospaced(true) .underline(true) .strikethrough(true) .color(color)
```

`.bold(..)`, `.monospaced(..)`, `.italic(..)`, `.underline(..)`, and `.strikethrough(..)` all take `impl IntoSignal<bool>` — a `bool` literal or a reactive signal of one.
`.line_limit(impl IntoNonZeroUsizeSignal)` truncates past that many lines — `.line_limit(1)` for a fixed cap, `.unlimited_lines()` or a signal producing `Option<NonZeroUsize>` to expand/collapse. `.text_align(HorizontalAlignment::Center)`
sets the paragraph alignment of multiline text (a signal works too) and
`.background_color(color)` paints behind the text run.

Static text is non-selectable by default so it stays transparent to surrounding button,
row, and gesture hit-testing. Opt in per leaf with `text(..).selectable(impl IntoSignal<bool>)`
or across a subtree with `view.text_selectable(impl IntoSignal<bool>)` (which installs
the `TextSelectable` environment plugin). An explicit leaf `.selectable(..)` overrides an
enclosing `.text_selectable(..)` scope, and reactive `Binding<bool>` / `Computed<bool>`
signals toggle read-only selection and copy in place.

`StyledStr` (`waterui::text::StyledStr`; what `TextField::new` and `text(..)` also accept) takes
`.strikethrough(bool)` beside `.underline(bool)`, and `.on_tap(payload, handler)` makes the
whole string a tappable span: the handler receives the payload (`impl IntoSignal<E>`,
read at tap time, so a `Binding` reports its latest value); a second `.on_tap` replaces the
first: `text(StyledStr::plain("Terms").on_tap("terms", |page: &'static str| open(page)))`.

`.font(..)` takes a slot struct from the prelude's `font` module — `font::Title`,
`Headline`, `Subheadline` (note the spelling; the method is `.subheadline()`), `Body`,
`Caption`, `Footnote` — or any `Font` / reactive font signal (`impl IntoSignal<Font>`).
On a container (`ViewExt::font`, installing `DefaultFont`), `.font(..)` sets the default
font for unstyled `Text` in that subtree while leaving explicitly styled text (`.body()`,
`.title()`, `.caption()`, …) untouched: `vstack((text("a"), text("b"))).font(font::Caption)`.
On `Text`, `.font_size(..)` sets the font size and is reactive (`impl IntoSignal<f64>`), leaving the
two-argument frame `.size(w, h)` available directly on `Text`.

A `font::Font` built from a slot carries the same overrides, and every one of them —
`.family(..)`, `.font_size(..)`, `.weight(..)`, `.design(..)`, `.line_height(..)`,
`.letter_spacing(..)` — takes a plain value or a signal of one. A family that follows a
setting is a signal, never a `watch(..)`:

```rust
let family = Binding::<Option<Str>>::default(); // e.g. a user setting
text("~/src").font(font::Font::from(font::Body).family(family.clone()))
```

`.family(..)` takes a name (`"Menlo"`, a `Str`, a `String`), a signal of one, or a signal
of `Option<Str>` whose `None` (`font::FontFamily::Inherited`) keeps the family the slot
resolves to. Changing the signal re-resolves the font in place; the text is not rebuilt.

Code blocks (feature `highlight`, on by default) are a syntax-highlighted block with a
header naming the language and a copy button. `code(language, content)` and `Code::new`
accept any `impl Into<CodeLanguage>` — a typed `Language` or any string token such as
`"rust"` or `"mermaid"` — and any `impl IntoSignal<Str>` for `content` (static text or a
reactive `Binding<Str>` / `Computed<Str>` that re-highlights in place without `watch`).
Unrecognized language tokens render as `Language::Plaintext` without panicking, keep the
original token as `CodeConfig::info`, and display it in the header. `Code` owns the copy;
`.on_copied(..)` is where the caller tells the user:

```rust
use waterui::prelude::highlight::Language;
use waterui::widget::{Code, code};

code(Language::Rust, "fn main() {}")                   // typed language, static text
code(Language::Rust, source)                           // reactive Binding<Str> / Computed<Str>
code("rust", "fn main() {}")                           // recognized token -> Rust header
code(token, fence_text)                                // any token: unknown renders as plaintext with `token` header
    .on_copied({ let copied = copied.clone(); move |_| copied.set(true) })
```

Richer text (`RichText` and `include_markdown!` need feature `flow-markdown`):

```rust
use waterui::widget::{RichText, rich_text};

include_markdown!("guide.md")               // compile-time: expands to RichText::from_markdown(include_str!(..))
RichText::from_markdown(runtime_str)        // runtime markdown -> RichText
```

`include_markdown!` resolves the path against the calling source file and is used bare
(never `waterui::include_markdown!`), like `text!`.

`FlowMarkdown` (feature `flow-markdown`) renders *streaming* markdown with per-element
animation — built for LLM output. `flow_markdown(source)` takes
`impl IntoSignal<Str>`, so pass the `Binding<Str>` itself and keep appending to it;
`.configuration(..)` also takes a signal, so animation settings retune live:

```rust
use waterui::prelude::flow_markdown::FlowMarkdownConfig;

let config = FlowMarkdownConfig::default()
    .stream(FlowStreamMode::AppendOnly)             // source only ever grows: the LLM fast path
    .preset(FlowAnimationPreset::AssistantDefault)  // | Minimal | None
    .token_fade_in(Some(Animation::ease_out(Duration::from_millis(180))));
flow_markdown(markdown.clone()).configuration(config)
```

`.configuration(..)` takes a *signal* of config — derive one from your control bindings
to retune animation live. A fixed config goes in bare, as above: `FlowMarkdownConfig` is
itself a constant signal, so it needs no `Computed::constant` wrapper. Per-element
overrides:
`.override_animation(FlowElementKind::Text, FlowAnimationPolicy::Typewriter { cps: 40,
batch_ms: 24, fade_in: None })` — `fade_in` is an `Option<Animation>`, not a bool; kinds
are `Text | Heading | ListItem | Quote | CodeBlock | Table | Image | Link | Hr`, and a
policy is `None`, `Fade(Animation)` or `Typewriter { .. }`. `max_pending_bytes(n)` bounds
the buffer kept for partial parsing and `table_policy(FlowTablePolicy::NoAnimationReadablePending)`
keeps an unfinished table readable. The config is a move-builder — reassign it in loops.

## Lists and collections

`ForEach` is the plain reactive sequence; `List` is the platform list control (lazy row
realization, swipe-to-delete, reordering, sections, selection).

```rust
use waterui::component::list::{ListDelete, ListMove};   // NOT in the prelude
use waterui::id::SelfId;
use waterui::layout::scroll::scroll_horizontal;
use waterui::views::ForEach;

#[derive(Clone, Identifiable)]
struct Record { #[id] id: u64, title: Str }

// `ForEach` is a `Views` collection, not a `View`: a container consumes it.
scroll(VStack::for_each(records.clone(), |r| text(r.title)))
scroll_horizontal(HStack::for_each(records.clone(), record_card)) // record_card: fn(Record) -> impl View

List::for_each(records.clone(), |r| text(r.title))
    .editing(is_editing.clone())          // impl IntoSignal<bool>
    .on_delete(|ListDelete(id): ListDelete<u64>, mut s: AppState| {
        if let Some(i) = s.rows.position(&id) {
            let _ = s.rows.remove(i);
        }
    })
    .on_move(|ListMove(m): ListMove<u64>, mut s: AppState| {
        s.rows.move_item(m.from(), m.to());
    })
    .scroll_controller(&controller)

// Each mailbox name is its own ID.
let mailboxes = vec![SelfId::new("Inbox"), SelfId::new("Archive")];
let selected: Binding<Option<&'static str>> = Binding::container(Some("Inbox"));
List::for_each(mailboxes, |name: SelfId<&'static str>| text(*name)).selection(&selected)

// Per-element two-way bindings: mutating fields updates only that row without rebuilding it.
List::for_each(todos.bindings(), |todo: Binding<Todo>| {
    let t = todo.project();
    toggle(text!("{title}", title = t.title), &t.done)
})
```

`VStack::for_each` and `HStack::for_each` automatically virtualize along their stack axis
when enclosed by a co-axial `ScrollView` (`scroll` / `scroll_horizontal` / `scroll_both`)
and stay eager outside one; call `.eager()` to opt out inside a scroll view, and chain
ordinary stack modifiers like `.spacing(8.0)` directly. `ListDelete<Id>(id)` carries the deleted
item's identity; `ListMove<Id>(m)` exposes `.id()`, `.target()` (the item occupying the
destination slot before the move), and part-local `.from()` / post-removal `.to()`. Inside
`List::content`, attach `.on_delete` and `.on_move` directly to each `ForEach` (via
`ForEachExt` in the prelude) or `.on_delete` to an individual `Row`; static rows are not
deletable unless opted in, and moves stay inside their owning part. `AppState` is an owned
`#[state]` type (SKILL.md rule 3), so handlers take it bare.

Membership animation on a stack's `for_each` is declared per row
with `.transition(...)` plus `.animation(...)` (a removed row's ghost holds its slot
while it fades). `.transition(...)` must be the outermost modifier of the row — or of a
`when`/`watch` branch, or of the conditional itself; one beneath `.padding()`, `.frame()`
or any other modifier is never picked up and panics, so put it last:

```rust
use waterui::PropertyTransition;                        // NOT in the prelude
use waterui::layout::stack::VStack;

let row_view = |record: Record| text(record.title)       // `Record` from above; `Row` is the list row type
    .transition(PropertyTransition::opacity())
    .animation(Animation::ease_in_out(Duration::from_millis(250)));
let drawer = VStack::for_each(rows.clone(), row_view).spacing(4.0);
```

Heterogeneous / sectioned static content — rows are *builders*, so the list can rebuild a
row when it is realized again. `waterui::component::list::row` (not in the prelude) and
`detail_row` take **two** arguments (label, value) and may sit directly in the content tuple:

```rust
use waterui::component::list::row;

List::content((
    Section::new("Recent")
        .footer("Sub-pages push onto this tab's own stack.")
        .content((
            || text("Today"),
            row("Streak", "14 days"),                    // Row is valid content directly
            detail_row("Last entry", "Yesterday"),
        )),
    || text("Footer"),
))
```

A `Row` also takes `.value_color(color)`, `.detail()` / `.inline()` (the two-line and
one-line layouts) and `.deletable(bool)`. A section's content may also be a `ForEach` over
a reactive collection, next to or instead
of static rows — `Section::new("Today").content(ForEach::new(today, |item| text(item.title)))`.
Its rows are inserted and removed in place as the collection changes, the header sits on
whichever row currently opens the section, and a section with no rows draws neither header
nor footer until rows come back. Binding `.expanded(&Binding<bool>)` on a `Section` makes
that section collapsible: the section header shows a native disclosure affordance that
toggles the binding, hides or reveals its rows and footer without losing row tags or list
selection, and reacts to external writes to the binding. A grouped, filtered list is therefore one `List::content`
with a `Section` per group, each over its own `SignalCollection`; sections do not nest.

Row modifiers: `.list_row_deletable(signal)`, `.list_row_insets(insets)`, and
`.swipe_actions(SwipeEdge::Leading | SwipeEdge::Trailing, actions)` (also `Row::swipe_actions`
on static `Row`s). Build actions with `swipe_action("Archive", handler)` / `SwipeAction::new`
(`.icon(...)`, `.tint(color)`, `.destructive()`, `.enabled(signal)` / `.disabled(signal)`), and
pass a single action, array/`Vec`, reactive `Computed<Vec<SwipeAction>>`, or
`SwipeActions::new(actions).allows_full_swipe(signal)`. Chaining leading and trailing
`.swipe_actions(...)` combines both edges on the row; custom trailing actions override built-in
swipe-to-delete for that row, while leading actions leave trailing delete intact, and enabled
actions are also surfaced as accessibility custom actions on the row. `.list_min_row_height(h)` on
any ancestor sets the row-height floor for every list inside (`0.0` sizes rows to their
content). List presentation style is chosen with `.style(ListStyle::...)` on `List` / `ListBuilder`
or ambiently across a subtree with `.list_style(ListStyle::...)` (`Automatic`, `Plain`, `Inset`,
`InsetGrouped`, `Grouped`, `Sidebar`). `ListStyle::Automatic` keeps each platform's default and
resolves to `ListStyle::Sidebar` inside a `NavigationSplitView`'s sidebar column; an explicit
`.style(...)` wins over an ambient `.list_style(...)`. Selection lives on the
list itself and holds the app's own values — `.selection(&Binding<Option<T>>)` or
`.multi_selection(&Binding<BTreeSet<T>>)` on both `List` and `ListBuilder`, `T: Ord + Clone`.
A `ForEach` row — every row of `List::for_each`, or a `ForEach` inside `List::content` —
is selected by its collection id: `Identifiable::Id` for a `BindingList`/`Vec`/`SignalCollection`,
the index for an array or static slice. A static row of `List::content` is selected by the
value it is tagged with, like SwiftUI's `.tag(_:)` — `(|| text("Inbox")).tag(Mailbox::Inbox)`
or `row("Archive", "12").tag(Mailbox::Archive)` — and an untagged static row is not
selectable. Every selectable row of one list is selected by the same type; a selection
of another type does not compile, and neither does a selection over a `List::content`
whose rows are all untagged. Rows carrying the same value are selected together.
At most one mode per list: a later call replaces an earlier one.

In the mailbox example, the row builder gets a `SelfId<T>` and `*name` reads the wrapped
value. The ID is `T`, so single selection holds `Option<T>` and multiple selection holds
`BTreeSet<T>`. Reordering the vector keeps the same mailbox selected. Use a stable, unique
value for each row. An array uses its indices instead, even if its elements are wrapped.

`List::for_each` takes any collection whose items are `Clone`; `List::content` takes the
structural tree above; `List::new(views)` takes pre-built `Views`. An
enum row type implements `Identifiable` by hand (`type Id; fn id(&self)`),
keeping the id ranges of different variants disjoint.

A row whose content sits under `.disabled(true)` is inert to selection the way a
disabled `Button` cannot be pressed: pointer, keyboard and accessibility input leave
the selection unchanged, and the row's accessibility node reports disabled without
offering the click action. There is no per-item selectable flag — selection follows
the row content's own disabled state.

When the row set is *derived* — filtered or sorted from other state — do not fall back to
`watch`: wrap the derived signal in `SignalCollection` (see
[reactivity.md](reactivity.md), Reactive collections).

## Forms and pickers

`#[form]` on a struct derives `Default`, `Clone`, `Debug`, `FormBuilder`, and `Project` —
so the struct gains a generated form UI, per-field bindings, and an inference-free
constructor. Field types with a built-in control are `Str` and `String` (text field),
`Secure` (secure field), `bool` (toggle), `i32` (stepper), `f32` / `f64` (slider),
`Color` (color picker), and `jiff::civil::{Date, Time, DateTime}` (date picker); other
widths have no `FormBuilder` and need a conversion or a hand-written impl. Rust doc
comments (`///`) are never turned into placeholders; configure individual fields with
`#[form(label = "...", prompt = "...", secure, range = a..=b, step = s, skip)]`:

```rust
#[form]
struct Settings {
    #[form(label = "Display Name", prompt = "Enter your name")]
    display_name: Str,
    #[form(secure, prompt = "API token")]
    api_token: Str,
    #[form(range = 0.0..=1.0, step = 0.05)]
    volume: f64,
    notifications: bool,
    #[form(skip)]
    revision: u64,
}

let settings = Settings::binding();              // Binding<Settings>, no annotation needed
form(&settings)                                  // whole generated form (Form<Settings>, also Validatable)
field("Name", &settings.project().display_name)  // or drive one field yourself
```

Validation wraps any validatable control (`TextField`, `SecureField`, `Stepper`, `Slider`,
`DatePicker`) or a whole derived `Form<T>` (`form(&binding)`): invalid values mark the
control or form via `AccessibilityState::invalid` and render the failure reason below it.
`Required`, `Range<T>`, and closures `Fn(T) -> Result<(), E>` are validators; combine with
`.and(..)` / `.or(..)`. A text field is backed by styled text, so lift a plain-text
validator with `Plain(..)`. `SecureField` (`secure(label, &Binding<Secure>)`) edits a
password without exposing it in `Debug`; it defaults to `ContentType::Password` and shares
`.prompt(..)`, `.content_type(..)` (e.g. `ContentType::NewPassword`), `.submit_label(..)`,
and `.on_submit(..)` with `TextField`:

```rust
use waterui::form::valid::{Plain, Required, ValidatableView};

ValidatableView::new(field("Name", &name), Plain(Required))
```

Pickers:

```rust
// Options are views carrying their value via .tag(..). The tag type is T: Ord + Clone.
// PickerItem<T> is the nameable item type — an array of them works without collect().
fn sizes() -> [PickerItem<&'static str>; 3] {
    [text("Small").tag("S"), text("Medium").tag("M"), text("Large").tag("L")]
}

picker("Size", sizes(), &choice)                 // ergonomic constructor
Picker::new(text!("Sort by"), options, &choice)  // labels may be localized text!
    .style(PickerStyle::Menu)                    // Automatic | Menu | Radio | Segmented | Wheel
    .hide_label()
picker("Unit", units, &unit).wheel()             // shorthands: .menu() .radio() .segmented() .wheel()
vstack((picker("Size", sizes(), &choice),))
    .picker_style(PickerStyle::Menu)             // subtree default unless overridden by .style(...)
```

Picker style is an attribute, never a separate type — there is no `RadioPicker`. The same
holds for toggles (switch vs checkbox) and lists (plain vs inset vs sidebar).
`.menu()`, `.radio()`, `.segmented()`, and `.wheel()` are shorthands for the corresponding
`PickerStyle` variants, and `ViewExt::picker_style(...)` sets the ambient style for a subtree.
`PickerStyle::Radio` renders a radio button group on every platform (including iOS), while
`PickerStyle::Wheel` renders a scrollable wheel drum (`UIPickerView` on iOS).

Date and color pickers bind typed values. The civil date types are `jiff`'s, re-exported
from `waterui::form::picker::date::{Date, DateTime, Time}` — no `jiff` dependency of your
own is needed to name them or call their constructors, which are fallible:

```rust
use waterui::form::picker::date::Date;

DatePicker::new("Date", &date)                   // generic over T: DatePickable (Date, Time, DateTime)
    .range(min..=max)                            // RangeInclusive<T> of the bound type; clamps immediately
DatePicker::new("Alarm", &time).seconds()        // .seconds() only exists for Time / DateTime
DatePicker::new("Due", &dt).components(DateTimePickerComponents::DateHourMinuteAndSecond)

Calendar::new("Trip Date", &date)                        // month owned by config; `.visible_month(&shown)` optional
    .range(start..=end)
    .decorated(marked_days.clone())                    // impl IntoSignal<BTreeSet<Date>> — passive dots

MultiDatePicker::new("Available", &date_set)             // Binding<BTreeSet<Date>>; `.visible_month(&shown)` optional

ColorPicker::new("Accent", &color).with_alpha().with_hdr()     // Binding<Color>
FilePicker::new("Select Files", &urls).max_count(5)            // Binding<Vec<Url>>; `.import()` copies into app storage
```

Seeding a `Binding<Color>` from a constant: `binding(Color::from(Srgb::from_hex("#4A84F6")))`.
For an empty date selection, use `Binding::<BTreeSet<Date>>::default()`.

## Overlays: snackbars, cards, suspense

Attach `.snackbar_host()` to a root view to install a plain `SnackbarManager` (and
`CodeCopyFeedback` when `flow-markdown` is enabled) into its subtree; it is a `#[state]`-marked
framework type, so descendant handlers take it bare. For snackbars with icons of view type `V`,
attach `.snackbar_host_with_icons::<V>()` (or wrap the subtree in `SnackbarManager::host(|m| ...)`)
and extract `m: SnackbarManager<V>`.

```rust
use core::time::Duration;
use waterui::snackbar::{Snackbar, SnackbarManager, SnackbarPosition};

button("Save").action(|m: SnackbarManager| {
    m.show(
        Snackbar::new("Item moved to trash")
            .action("Undo", || restore())
            .position(SnackbarPosition::BottomCenter)   // BottomCenter | TopCenter | BottomLeading | BottomTrailing
            .closeable()
            .duration(Duration::from_secs(5)),          // default 3 s; Duration::ZERO = until dismissed
    );
});
```

Placements are independent stacks: a top snackbar never evicts a bottom one, and multiple
at one placement stack and reflow. `.icon(|| view)` attaches a typed leading icon builder
(`Snackbar<V>`, so with `use waterui_icons_material_icon::delete;` a modified non-`Clone` view like `|| delete().padding()` works directly),
`.state(&v)` injects state for the `.action(..)` and
`.on_dismiss(..)` handlers; `.on_dismiss(|reason: SnackbarDismissReason| ..)` runs once per
presentation with why it went (`Action`, `Timeout`, `Closed`, `Replaced`, `Programmatic`),
and `manager.dismiss()` dismisses the current one.

Code that is not a WaterUI handler — a callback handed to another component, a
self-drawn view's `on_input` — cannot take the manager as a parameter. Read it from the
environment while the view is built and move it into the callback:

```rust
use waterui::env::use_env;

use_env(|manager: SnackbarManager| {
    text("Copied?").on_tap(move || manager.show(Snackbar::new("Copied")))
})
```

```rust
use waterui::widget::disclosure;                       // not in the prelude

card(content).title("Summary").subtitle("This week")   // Card; .style(CardStyle::Outlined) | Elevated | Filled
suspense(async { load().await })                       // takes a future, not a closure; .loading(view) overrides the spinner
disclosure("Header", || body())                        // Disclosure::new(header, ..).expanded(&open) controls it
view.floating()                                        // backend-realized elevated floating surface
```

`.secure()` on any view marks it as content that must not appear in screenshots. Only the
iOS backend enforces it today; macOS and Hydrolysis (Android included) render the content
unprotected.

An error an author wants rendered as a view uses `waterui::error` (re-exported as
`waterui::widget::error`): `ErrorView::new(err)` (or `ErrorView::from(err)` /
`error_view(err)`) renders the error's `Display` text by default through
`DefaultErrorView`, and `.builder(|err| view)` or `ErrorView::with_builder(err, |err| view)`
customizes it statically with no `Environment` lookup or type erasure;
`result.error_view(|e| text(e.to_string()))` (`ResultExt`) turns a `Result`'s error into a
typed `View`, and `result.default_error_view()` turns it into an `ErrorView<E>`, so a
body can return `Result<impl View, ErrorView<_>>` or `Result<impl View, impl View>`.

## Badges, avatars, tables, focus

```rust
text("Inbox").badge(3_u32)                      // 0 hides; BadgeValue::{Hidden, Dot, Count(u32), Text(Text)}; badge::Badge::new(v, view).color(..)
avatar("Grace Hopper")                          // initials when there is no image; the name is always spoken
    .image(photo_url)                           // a signal of Url: the fallback shows until it decodes
    .shape(RoundedRectangle::new(16.0))
    .side(64.0)
    .ring(Color::accent(), 2.0)
field("Email", &email).focused(&focus, Field::Email)    // focused while `focus` holds Some(Field::Email)
```

`avatar(name)` shows the initials; `Avatar::new(name, || view)` takes a fallback view
instead. An avatar renders SDR by default, unlike the framework's HDR default;
`.dynamic_range(DynamicRange::High)` (in the prelude) opts one back
in when the picture is the subject, such as a full-width profile header. `.focused(&Binding<Option<T>>, value)` ties a control to a shared focus binding
(`T: Eq + Clone`): setting the binding moves focus, and focusing a control writes its value.
`Table::new(data, (TableColumn::new("Name", |p: &Person| text(p.name.clone())).sortable(Sort::Name), TableColumn::new("Avatar", |p: &Person| avatar(p.name.clone()))))` builds a row-major table over an identifiable `Collection` with arbitrary view-valued cells; chain `.selection(&Binding<Option<C::Id>>)` or `.multi_selection(&Binding<BTreeSet<C::Id>>)` for identity-based row selection and `.sort_order(&Binding<Option<TableSort<K>>>)` when at least one column is marked `.sortable(key)`. Convenience constructors `table(data, columns)` and `col(label, cell)` are exported in the prelude alongside `Table`, `TableColumn`, `TableSort`, and `SortDirection`.

## Accessibility modifiers

```rust
use waterui::accessibility::{AccessibilityAnnouncer, AccessibilityRole, AccessibilityState, LiveRegion};

.a11y_label("Delete message")          // override the derived label (IntoText: localized & signal-aware)
.a11y_hint("Opens the thread")         // supplemental outcome hint (IntoText)
.a11y_id("inbox.row.3")                // stable automation id — reaches XCUITest and Android
.a11y_role(AccessibilityRole::Button)  // also Status, Alert for live regions
.a11y_live(LiveRegion::Polite)         // Off / Polite / Assertive (or reactive signal)
.a11y_hidden(true)                     // or a reactive boolean signal
.a11y_state(active.map(|a| AccessibilityState::new().selected(a)))
.a11y_action("Archive", archive)       // chainable named actions in declaration order
.a11y_adjustable(increment, decrement) // VoiceOver / TalkBack increment & decrement
// Imperative announcement in any handler:
// button("Upload").action(|a: AccessibilityAnnouncer| a.announce("Upload complete"))
```

The idiom for a composed row that should read as a single node: `.a11y_hidden(true)` on
the inner content, then `.a11y_role(..)` + `.a11y_label(..)` on the wrapper — or better,
build it with `Label::new(semantic_text, || content)`, which does this for you.

Three more modifiers carry explicit semantics. `.a11y_state(..)` accepts either a
constant `AccessibilityState` or a reactive signal of one (including `.invalid(Option<error>)`
to expose validation errors on a control — `ValidatableView` sets it automatically and omits
its visual error row while valid). `.a11y_children(
AccessibilityChildren::ExcludeDescendants)` hides every descendant and exposes only this
node, `.a11y_children(AccessibilityChildren::Combine)` merges descendants' labels in
reading order (unless `.a11y_label(..)` overrides it) and keeps their actions on this
element for any role while hiding the merged descendants as standalone children, and
`Automatic` (the default) leaves child exposure to the backend. `.a11y_geometry(AccessibilityGeometry::Allocation)` reports the
whole frame the parent assigned instead of the view's own rectangle (a canvas whose
drawing fills it, a gap allocated to a spacer), and `AccessibilityGeometry::Region(rect)`
an explicit `Rect`; the default is `Response`. Hit testing, focus and drawing are
unaffected. Both enums live in `waterui::accessibility`.

`.a11y_id` is the escape hatch for views that are hard to label meaningfully; the same
identifier is what `waterui-testing` queries with `.identifier(..)`. Prefer a real label
where one exists — the label serves users, the id only serves tests.

## Dialogs (alerts, confirmations)

`.dialog(...)` presents a window-modal alert while its `Binding<bool>` is true — the
platform's native alert on Apple (`NSAlert` sheet on AppKit, `UIAlertController` on
UIKit), and elsewhere the self-drawn card on a modal layer that dims the window with
the `Scrim` theme colour and leaves the wrapped content inert for pointer, keyboard
and the accessibility tree. Actions declare their role — `Default`, `Cancel`,
`Destructive` — and the platform does the ordering: the primary (first `Default`)
action sits rightmost and answers Return, `Cancel` is visually separated on
iOS, and declaration order holds within each role. Tapping an action runs its handler
then writes `false` to the binding; writing `false` yourself dismisses without a
handler. Escape, Android back and the scrim tap are the *cancel path*: they run the
`Cancel` action's handler, and are no-ops when no `Cancel` exists. At most one
`Cancel` action is allowed — a second panics in a debug build and is logged in a release
build; no actions at all gains a single
acknowledgement in the platform's wording. One dialog presents per window at a time; a
second one presented meanwhile waits until the first closes.

```rust
use waterui::dialog::{Dialog, DialogAction};

let presented = Binding::bool(false);
button("Delete")
    .action(|State(presented): State<Binding<bool>>| presented.set(true))
    .state(&presented)
    .dialog(
        Dialog::new(&presented, "Delete photo?")        // title takes impl IntoText
            .message("This cannot be undone.")          // optional, also IntoText
            .action(DialogAction::cancel("Cancel", || {}))
            .action(DialogAction::destructive("Delete", |_: Environment| trash_photo())),
    )
```

## Sheets (in-window modal presentation)

`.sheet(...)` presents arbitrary view content window-modal while its `Binding<bool>` is
true — `UISheetPresentationController` (or full-screen modal `UIViewController`) on iOS,
`NSWindow` sheet (`beginSheet:`) on macOS, and a self-drawn modal sheet layer with `Scrim`
backdrop on Hydrolysis. While open, content beneath is inert to pointer, keyboard, and
assistive technology; focus enters the sheet on present and returns to the previously
focused control on dismiss. Configure heights with `.detents(...)` (`SheetDetent::Medium`,
`Large`, `Fraction(f32)`, `Height(f32)`, `FullScreen`), opt out of user dismissal with
`.dismissible(false)`, and handle Escape / back / scrim / swipe dismissal with
`.on_dismiss(...)`. Handlers inside the sheet extract `Dismiss` to close it
programmatically (the same `Dismiss` extractor published by `AnchoredOverlay` and pushed
`NavigationStack` pages, always closing the innermost presentation).

```rust
use waterui::sheet::{Sheet, SheetDetent};

let open = Binding::bool(false);
button("Filters")
    .action(|State(open): State<Binding<bool>>| open.set(true))
    .state(&open)
    .sheet(
        Sheet::new(&open, || {
            vstack((
                text("Filter options"),
                button("Done").action(|dismiss: Dismiss| dismiss.dismiss()),
            ))
        })
        .detents([SheetDetent::Medium, SheetDetent::Large])
        .label("Filter options")
        .on_dismiss(|| {}),
    )
```

### `ResizableSplit`

`ResizableSplit` divides space across two or more panes separated by draggable dividers whose normalized positions (`0.0..=1.0`) live in a two-way `Binding`. Use `ResizableSplit::horizontal(&fraction, (a, b))` or `ResizableSplit::vertical(&fraction, (a, b))` for two panes, or `ResizableSplit::panes(orientation, &positions, (a, b, c))` for three or more. Wrap panes in `SplitPane::new(view).min_size(pts)` for per-pane minimum extents, and choose divider appearance with `.divider_style(SplitDividerStyle::Thin | Thick)` (an attribute, never a separate component). Realized natively with `NSSplitView` on macOS, draggable `UIView` split handles on iOS, and cursor-afforded draggable splitters with AccessKit `Splitter` nodes on Hydrolysis.

```rust
let split = Binding::f32(0.35);
ResizableSplit::horizontal(
    &split,
    (
        SplitPane::new(text("Sidebar")).min_size(160.0),
        SplitPane::new(text("Editor")).min_size(240.0),
    ),
)
.divider_style(SplitDividerStyle::Thin)
```
