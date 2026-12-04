# Styling: colors, themes, icons, shapes

## Contents

- The default-appearance rule
- Theme color tokens
- Installing a theme (dark mode, custom fonts)
- Concrete colors
- Reactive colors
- HDR
- Backgrounds, materials, gradients
- Shapes
- Borders and shadows
- Floating surfaces
- Icons
- Material 3 with the Hydrolysis renderer

## The default-appearance rule

View code that writes `.foreground()`, `.background()`, or `text("…")` with no extra
modifiers must already look right on every platform. Producing platform-correct defaults
is the framework's job, not the app's.

So: **reach for a theme token first, a concrete color only when the design genuinely calls
for that specific hue.** A screen built out of `Foreground`, `MutedForeground`, `Surface`,
`Border`, and `Accent` adapts to light and dark mode, to the platform's own palette, and to
a Material 3 theme, with no conditional code.

If defaults look wrong somewhere, that is a backend bug to report, not something to paper
over by hardcoding a color in the view.

## Theme color tokens

```rust
use waterui::theme::color::{Accent, Foreground, Surface};

text("Title").foreground(Foreground)
text("Caption").caption().muted()   // `.muted()` is `.foreground(MutedForeground)`
card.background(Surface)
text("Link").foreground(Color::accent())            // shorthand constructors exist for every token
button("Delete").action(|| {}).tint(Color::red())   // this subtree's controls draw with red
```

`.tint(color)` sets the tint the controls in a subtree draw with — buttons, sliders,
progress indicators — instead of the theme's `Accent`. The nearest `.tint` wins, and a
subtree with none uses `Accent`. The color may be a signal, and a change updates the
controls in place.

`.control_size(ControlSize)` installs an ambient `ControlSize` (`ExtraSmall`, `Small`,
`Medium`, `Large`, `ExtraLarge`) on a subtree for `Button`, `Toggle`, `Menu`, `Slider`,
`Picker`, `Stepper`, `TextField`, and `DatePicker`. Any control without an explicit
`.size(...)` inherits the nearest enclosing `.control_size(...)`, while an explicit
`.size(...)` overrides it.

The complete set:

| Token | Meaning |
|---|---|
| `Background` | Primary window or page background |
| `Surface` | Elevated surface — cards, sheets |
| `SurfaceVariant` | Alternate surface |
| `Border` | Borders and dividers |
| `Foreground` | Primary text and icons |
| `MutedForeground` | Secondary / dimmed text |
| `TertiaryForeground` | Tertiary text, fainter than `MutedForeground` |
| `DisabledForeground` | Text and glyphs of a control or item that cannot be used |
| `Accent` | Interactive accent |
| `AccentContainer` | Container associated with the accent |
| `AccentForeground` | Foreground drawn on accent backgrounds |
| `Tertiary` | Complementary emphasis accent |
| `TertiaryContainer` | Container associated with the tertiary accent |
| `SelectionContainer` | Fill painted behind a selected item |
| `SelectionForeground` | Foreground drawn on the selection container |
| `UnemphasizedSelection` | Fill behind a selected item while its control is not focused |
| `Error` | Destructive / error emphasis — badges, destructive buttons, validation |
| `ErrorForeground` | Foreground drawn on the error color |
| `Scrim` | Dimming backdrop a modal layer paints behind a presented dialog |

Each token is a zero-sized unit struct that is *also* a `View`, so `Surface.size(80.0, 40.0)`
paints a themed rectangle. To use a token as a *value* — say, one arm of a `.select` —
convert it: `let indicator: Color = SurfaceVariant.into();`.

Project-level defaults for these slots go in `Water.toml` under `[theme]` — see
`references/project.md`.

## Installing a theme (dark mode, custom fonts)

`Theme` is a builder and a `Plugin`; install it in `app(mut env)`. `.color_scheme(..)`
takes a **signal**, which is how a runtime dark-mode toggle works with no rebuild:

```rust
use waterui::text::font::{FontWeight, ResolvedFont};

pub fn app(mut env: Environment) -> App<impl Windows> {
    let dark = Binding::bool(true);
    env.install(
        Theme::new()
            .color_scheme(dark.select(ColorScheme::Dark, ColorScheme::Light))
            .colors(ColorSettings::new().accent(Srgb::from_hex("#0066CC")))   // per-token setters
            .fonts(FontSettings::new().body(ResolvedFont::with_family(16.0, FontWeight::Normal, "Inter"))),
    );
    App::new(env).window(Window::new("Themed", move || root(dark.clone())))
}
```

`ColorSettings` has one setter per token above (`.accent(..)`, `.muted_foreground(..)`, …,
`.scrim(..)`); `FontSettings` one per font slot (`.body`, `.title`, `.headline`,
`.subheadline`, `.caption`, `.footnote`), each taking a signal. Only the fields you set
overwrite the ambient theme; `FontSettings::default_scale()` starts from the full default
type scale instead of an empty override set. A custom family such as `Inter` is bundled by
declaring it under `[[assets.font]]` in `Water.toml` (see `references/project.md`).
To read the active scheme, `waterui::theme::current_color_scheme(&env)` returns a
`Computed<ColorScheme>` (a contract violation if no backend or theme installed one: panics in
debug, logs and yields light in release); `installed_color_scheme(&env)` returns
`Option<Computed<ColorScheme>>` for code that must tolerate its absence. To observe the
host OS's live ambient appearance independently of any `Theme::color_scheme(..)` or static
style override, read `waterui::theme::system_color_scheme(&env)` (or
`installed_system_color_scheme(&env)`, or extract `SystemColorScheme` as a handler/view
extractor). Hosts install `SystemColorScheme`, `ColorScheme`, `ReduceMotion`, baseline
tokens, and the active style's tokens before invoking `app(env)`.
`env.install(theme)` on the app environment applies globally; `.install(theme)` on a view
scopes it to that subtree. A `.color_scheme(..)` installed on a subtree re-derives the theme
tokens that subtree resolves; a colour set through `ColorSettings` stays the same in every
scheme.

## Concrete colors

```rust
Color::srgb_hex("#3B82F6")
Color::srgb(59, 130, 246)          // 0-255 integers
Color::srgb_u32(0x3B82F6)          // 0xRRGGBB
Color::srgb_f32(0.23, 0.51, 0.96)
Color::p3(r, g, b)
Color::oklch(l, c, h)
Color::transparent()

use waterui::color::Srgb;
const BRAND: Srgb = Srgb::from_hex("#3B82F6");   // const-evaluable — works in const fn too
Srgb::new(0.8, 0.9, 1.0)                          // 0.0-1.0 floats (unlike Color::srgb)
Srgb::WHITE / Srgb::BLACK
```

`Srgb` is itself a view and a valid argument to `.foreground()` / `.background()`; it is
also the *required* color type for chart `.color(..)`. Convert to the semantic type with
`Color::from(srgb)` when an API wants a `Color`.

`Color::srgb_hex` panics on a malformed string; `Color::try_srgb_hex(..)` returns a
`Result` for runtime input. Named material-palette colors are unit structs and views, and
each has a lower-case `Color` constructor (`Color::red()`, `Color::deep_orange()`, …):

```rust
Red Pink Purple DeepPurple Indigo Blue LightBlue Cyan Teal Green LightGreen
Lime Yellow Amber Orange DeepOrange Brown Grey BlueGrey
```

```rust
view.background(Blue)
Blue.size(80.0, 80.0)              // a colored rectangle
Blue.with_opacity(0.5)
```

Colors transform: `.lighten(a)`, `.darken(a)`, `.saturate(a)`, `.desaturate(a)`,
`.hue_rotate(angle)`, `.mix(other, factor)`, `.with_opacity(signal)`. Keep the two
opacities straight: `Color::with_opacity(..)` bakes alpha into the color *value*;
`.opacity(signal)` on a view is the reactive modifier — cross-fades stack both layers and
drive each layer's `.opacity`.

## Reactive colors

Colour-taking modifiers (`.fill(..)`, `.background(..)`, `.foreground(..)`, `.tint(..)`,
`.border(..)`, `Badge::color(..)`, `Avatar::ring(..)`) accept any
colour signal, palette struct, or theme token directly (`impl IntoSignal<Color>`):

```rust
let fill = selected.select(indicator, clear);
Rectangle.fill(fill).size(64.0, 32.0)
```

Passing a signal updates the native colour in place; passing `binding.snapshot()` freezes —
the rule-1 bug in a hat.

## HDR

`color.with_headroom(1.5)` marks a color as extended-range (up to 2.5× SDR white), and
the *view* must additionally opt in: `.dynamic_range(DynamicRange::High)` (`DynamicRange` is
in the prelude; `DynamicRange::Standard` pins a subtree to SDR). `.dynamic_range(..)` accepts
`impl IntoSignal<DynamicRange>`, so the choice can be either a constant or a reactive signal.

## Backgrounds, materials, gradients

```rust
use waterui::background::Material;

view.background(Surface)                  // a color or token
view.background(Material::Regular)        // platform blur material
// Material::UltraThin | Thin | Regular | Thick | UltraThick
view.background(RoundedRectangle::new(12.0).fill(Surface))   // any view is a valid background
```

`Material` is the content-layer frosted pane (SwiftUI's `.regularMaterial`). `UltraThin` and
`Thin` blend what lies behind the window: Hydrolysis realizes them only as a window's
background (`Window::background`), and panics on them as a view's background. Liquid Glass
is a separate type, `Glass`, because it is a different surface with its own parameters,
not a sixth thickness. Glass carries its own outline — a capsule unless you say
otherwise — because a mask over glass would destroy its refraction; do not `.clip()` it.
Apple backends project it onto `UIGlassEffect` / `NSGlassEffectView`; other backends
approximate or ignore it.

`.material_group()` (a `ViewExt` modifier) groups the glass/material backgrounds inside a
subtree: members share one capture of what lies behind the group (so none sees another),
and a style that supports it may merge nearby members into one shape. The nearest enclosing
group wins; a material outside every group is a group of its own; a style that does not
group renders the content unchanged. Merge behaviour and distance belong to the style, never
the view. Example: `hstack((a.background(Glass::regular()), b.background(Glass::regular()))).material_group()`.

```rust
use waterui::background::Glass;

view.background(Glass::regular())                       // capsule pill, the default
view.background(Glass::clear().interactive(true))       // over media; reacts to touch
view.background(Glass::regular().tint(Accent).shape(RoundedRectangle::new(16.0)))
```

Gradients are views in `waterui::gradient` (the prelude carries `Gradient`,
`GradientStops` and `MeshGradient`), so they work anywhere a view does — on
their own or inside `.background(..)`. They are authored in unit space with
`UnitPoint` anchors, `(0, 0)` the top-left, and take unresolved `Color` values
(theme tokens, sRGB/P3/Oklch colours, or `Color::new(Working(..))` for HDR
working-space values) that resolve in the view's environment and update in
place on scheme or signal changes.

```rust
use waterui::color::working::from_linear_srgb;
use waterui::color::Working;
use waterui::gradient::{
    AnimatedMeshGradient, AnimatedMeshGradientConfig, FlowingGradient, Gradient, MeshGradient,
};
use waterui::layout::UnitPoint;

let rose = Color::srgb_hex("#FF4D80");
let sky = Color::new(Working(from_linear_srgb([0.3, 0.5, 1.0], 1.0)));

Gradient::linear([Accent.into(), Surface.into()], UnitPoint::TOP, UnitPoint::BOTTOM)   // theme tokens, evenly spaced
Gradient::linear(stops_signal, UnitPoint::LEADING, UnitPoint::TRAILING)   // reactive (offset, Color) stops
view.background(Gradient::radial([rose.clone(), sky.clone()], UnitPoint::CENTER, 0.0, 0.7))
Gradient::angular(vec![(0.0, rose), (1.0, sky)], UnitPoint::CENTER, Angle::ZERO, Angle::FULL)
MeshGradient::new(3, 3, colors.clone()).size(300.0, 200.0)   // colors: any signal of Colors
AnimatedMeshGradient::new(AnimatedMeshGradientConfig::aqua_bloom())   // flows with the canvas clock, on every backend
FlowingGradient::new()   // drifting noise bands, GPU only
```

A radial gradient's radii are fractions of the box's *shorter side*, so it stays circular
on a non-square box (the end radius must be above `0.0`); an angular sweep is above `Angle::ZERO` and
at most `Angle::FULL`. Violated bounds report a contract violation (panic in debug builds, safe
fallback in release). `MeshGradient` is the single mesh gradient type and follows signals
for its colours, its `UnitPoint` control points (`.points(..)`) and its interpolation
(`.smooths_colors(..)`), and `AnimatedMeshGradient::new` takes a
signal of its whole configuration, so an animated gradient is a signal change, not a
rebuild. An animated mesh with `speed` `0.0` holds still and lets the engine idle.

## Shapes

A shape is an outline, not a view: `.fill(paint)` turns it into a `FilledShape`,
`.stroke(paint, width)` turns it into a `StrokedShape` (both fill the space they are given),
and `.clip(shape)` clips a view to its outline.
Both `.fill(paint)` and `.stroke(paint, width)` accept any [`Paint`] — a concrete `Color`,
theme token, reactive colour signal, or `Gradient` (linear, radial, or angular) — and
`.stroke`'s `width` accepts any `impl IntoSignalF32`. To mask a view with the alpha channel
of an arbitrary view (such as gradient-filled text), use `.mask(mask_view)`:

```rust
use waterui::shape::{CornerRadii, CornerRadius, Ellipse, Path};
use waterui::theme::color::Accent;

Circle.fill(Color::srgb_hex("#3B82F6")).size(80.0, 80.0)   // solid color fill
Capsule.stroke(Accent, 2.0).size(120.0, 40.0)               // stroked shape outline
Circle
    .fill(Gradient::linear(
        [Color::srgb_hex("#38BDF8"), Color::srgb_hex("#A855F7")],
        UnitPoint::TOP_LEADING,
        UnitPoint::BOTTOM_TRAILING,
    ))
    .size(80.0, 80.0)                                       // gradient paint fill
Gradient::linear(
    [Color::srgb_hex("#38BDF8"), Color::srgb_hex("#A855F7")],
    UnitPoint::LEADING,
    UnitPoint::TRAILING,
)
.mask(text("Title").title())                                // alpha-masked gradient text
photo.clip(Circle)                                          // clip a view to the shape
photo.clip(RoundedRectangle::new(12.0))                     // radius in logical points
photo.clip(RoundedRectangle::new(CornerRadius::fraction(0.1)))
photo.clip(RoundedRectangle::new(CornerRadii::new(12.0, 12.0, 0.0, 0.0)))
```

**Corner radii default to logical points.** `RoundedRectangle::new(12.0)` keeps a 12 pt
corner radius as the shape resizes and clamps to half the shorter side; for "fully rounded
at any size", use `Capsule`. Pass `CornerRadius::fraction(r)` when the radius should scale as
a fraction of the shorter side (`0.1` is a subtle round, `0.5` is fully rounded), or
`CornerRadii::new(top_leading, top_trailing, bottom_leading, bottom_trailing)` (each corner
accepts points `f32` or `CornerRadius`) in reading order — *not* clockwise — for independent
corners.

Custom paths are unit-space (0.0–1.0 fractions of the bounds, stretched to fit) and the
builder consumes `self` — reassign when building in a loop:

```rust
let triangle = Path::new()
    .move_to(0.5, 0.0)
    .line_to(1.0, 1.0)
    .line_to(0.0, 1.0)
    .close();
triangle.fill(Accent).size(80.0, 80.0)
```

`quad_to(cx, cy, x, y)` and `cubic_to(c1x, c1y, c2x, c2y, x, y)` add curves, and
`arc(cx, cy, rx, ry, start, sweep)` an elliptical arc (radians, positive sweep
clockwise). Because coordinates are unit-space, a path-drawn corner stretches with the aspect ratio — that is why built-in shapes carry
their kind instead of path commands, and why shape code is tested against a deliberately
non-square rectangle, never a square.

Morphing is a self-animating view over the **built-in shapes only** (`MorphableShape`:
Rectangle, Circle, Ellipse, RoundedRectangle, and Capsule — `Path` does not implement
`MorphableShape` so `morph_to` rejects it at compile time); the shapes' parameters
interpolate and every backend draws the same path:

```rust
Circle
    .morph_to(RoundedRectangle::new(20.0), Color::srgb_hex("#3B82F6"))
    .animation(
        Animation::ease_in_out(Duration::from_millis(600))
            .repeat(Repeat::Forever { autoreverse: true }),
    )
    .size(90.0, 90.0)

shape.morph_to(target, fill).progress(t.clone())   // or drive it from a 0..=1 signal instead
```

`FilledShape::morph_to(target)` (no fill argument) keeps an already-applied fill.

## Borders and shadows

```rust
use waterui::border::Border;
use waterui::theme::color::Accent;

card.border(Color::srgb_hex("#E5E7EB"), 1.0)                       // all edges, square corners
card.border_shape(Capsule, Accent, 1.0)                            // stroke along any Shape outline
card.border_with(Border::new(Accent, 1.0).shape(Circle))           // shape-aware Border builder
card.border_with(Border::new(Accent, 1.0).corner_radius(12.0).edges(EdgeSet::BOTTOM))
avatar.clip(Circle).shadow(Shadow::new(4.0))                       // inherits the caster's `.clip` silhouette
card.shadow(
    Shadow::new(8.0)                                               // blur radius
        .color(Color::srgb(0, 0, 0).with_opacity(0.2))             // color, with alpha
        .offset(0.0, 2.0)                                          // horizontal and vertical offset
        .silhouette(RoundedRectangle::new(8.0)),                   // explicit silhouette override
)
```

`Border`'s `corner_radius` and `RoundedRectangle`'s default radius are both in **points**.
`Border` (`width`, `corner_radius`, `color`) and `Shadow` (`radius`, `offset`, `color`) accept
reactive signals (`impl IntoSignalF32` / `impl IntoSignal<Color>`), so animated metrics update in
place without rebuilding views. `Shadow::new(v)` / `Shadow::splat(v)` / `Shadow::default()` inherit
the caster's `.clip(...)` silhouette automatically (falling back to a rectangle when unclipped)
unless `.silhouette(...)` sets an explicit shape.

## Floating surfaces

`.floating()` promotes any view to a platform-styled elevated floating surface while
preserving the wrapped control's semantic identity — Apple backends realize it with
native floating chrome, and Hydrolysis realizes the active style package's floating
surface look (including state-driven elevation for semantic controls inside).

## Icons

Icons come from packaged icon-set crates. **Pick one set per app** and depend on it:

| Crate | Set |
|---|---|
| `waterui-icons-material-icon` | Material Design Icons (Pictogrammers), SVG default / webfont optional |
| `waterui-icons-lucide` | Lucide, SVG |
| `waterui-icons-fontawesome7` | Font Awesome 7 Free (webfont default / SVG optional) |
| `waterui-backend-core` (`SfSymbol`, re-exported by `waterui-apple` and `hydrolysis` on Apple) | Type-safe Apple SF Symbols (`SfSymbol::HOUSE`, gated by deployment target) — **Apple platforms only** |

```rust
use waterui_icons_material_icon as mdi;
use waterui_icons_lucide as lucide;

mdi::check_circle()
mdi::delete().icon_size(20.0)
mdi::flag().foreground(Accent)                      // theme color
lucide::star().foreground(Color::srgb_hex("#F59E0B"))
lucide::arrow_left().auto_mirror(false)             // directional icons mirror in RTL by default
```

Every pack function returns `waterui_icon::Icon` from a `snake_case` name
(`account-circle` → `account_circle()`, `fa::solid::house()`); whether it draws from
an SVG path or a webfont glyph is controlled by the pack's feature rather than a
separate type. Colour uses `.foreground(..)`, size flows from the shared `IconSize`
channel (`.icon_size(..)`, defaulting to `24.0` points). Directional pack icons
mirror horizontally under `LayoutDirection::RightToLeft` by default without altering
accessibility semantics; call `.auto_mirror(..)` with a `bool` or reactive boolean
signal to override. Font Awesome's default
`webfont` mode draws from bundled Font Awesome fonts (`fa-solid-900.ttf`,
`fa-regular-400.ttf`, `fa-brands-400.ttf`); its `svg` feature needs no font.

Portable `Icon` and `IconGlyph` are decorative (hidden from assistive technology)
by default so screen readers never speak private-use Unicode codepoints or raw
pack slugs; attach `.a11y_label("...")` on a standalone icon to publish an
`AccessibilityRole::Image` node with that localized label, or `.a11y_hidden(true)`
to keep it hidden explicitly. Inside labelled controls such as
`button(label("Delete").icon(mdi::delete()))`, only the semantic control label
is announced.

Match the set to the design language: a Material 3 app uses Material icons, not Lucide.

`SfSymbol` lives in `waterui-backend-core` strictly behind `#[cfg(target_vendor = "apple")]`
(re-exported by both `waterui-apple` and `hydrolysis` on Apple targets, and compile-time
absent on non-Apple targets). It exposes Apple's catalog as typed constants gated by the
build's deployment target (symbols newer than the deployment target fail to compile), realized
natively by `waterui-apple` and through the OS symbol catalog by `hydrolysis` on macOS and iOS.
There is deliberately no cross-platform "system icon" fallback: Apple ships SF Symbols and
Android has no OS-supplied icon catalog. Using `SfSymbol` in portable code takes a *pair* of
gates that must agree — a target-scoped dependency and a `cfg` on every use site — plus
`cfg`-selected sibling functions rather than a `cfg` inside a tuple (stack tuple arity cannot
vary by `cfg`):

```toml
[target.'cfg(target_vendor = "apple")'.dependencies]
waterui-backend-core = { version = "…", default-features = false }
```

```rust
#[cfg(target_vendor = "apple")]
use waterui_backend_core::SfSymbol; // or waterui_apple::SfSymbol / hydrolysis::SfSymbol
```

## Material 3 with the Hydrolysis renderer

Hydrolysis (the self-drawn GPU renderer) is styled by construction: every entry point
takes a `hydrolysis::Style` value, and `Material3` is the Material Design 3 one:

```rust
hydrolysis::run(app, env, hydrolysis_m3::Material3::defaults());   // light+dark baseline
hydrolysis::run(app, env, hydrolysis_m3::Material3::dark());
```

Tests take the same style through `theme =` — see `references/testing.md`:

```rust
#[waterui::test(view, theme = hydrolysis_m3::Material3::defaults(), offscreen)]
```

To install a scheme into a scoped environment instead of running the whole app under
it, call the `Style` trait's `install_tokens` directly:

```rust
use hydrolysis::Style;

Material3::with_colors(my_scheme).install_tokens(&mut scoped_env);
```

Seed-based Material You styles take an `Argb` seed (a tuple struct over `0xAARRGGBB`,
re-exported by `hydrolysis_m3`) and a `MaterialColorMode`:

```rust
use hydrolysis_m3::{Argb, Material3, MaterialColorMode, MaterialColorSource};

Material3::with_seed(Argb(0xFF6750A4));                               // light
Material3::with_seed_mode(Argb(0xFF6750A4), MaterialColorMode::Dark); // dark

// Full control: build paired schemes from a source, pick one mode.
let source = MaterialColorSource::new(Argb(0xFF6750A4));   // variant, contrast, spec version
let schemes = source.schemes();                          // paired light/dark
Material3::with_color_schemes(&schemes, MaterialColorMode::Light);
```

Material-specific role tokens live in `hydrolysis_m3::color::*` (`Primary`, `OnPrimary`,
`PrimaryContainer`, `SurfaceContainerHighest`, `OnSurfaceVariant`, …) and resolve from the
installed scheme. WaterUI's portable `theme::color::*` tokens (and `Color::accent()`,
`Color::surface()`, … constructors) map onto the active theme —
prefer the portable ones in views that should also run on native backends, and use the
Material roles only where the design is specifically Material.

To see it:

Declare `backend = "hydrolysis"` under `[platforms.<platform>]` in `Water.toml`,
or use the flag below if that platform has no declaration. A conflicting declaration
is an error; see [backend selection](project.md#platforms-and-backends).

```bash
water preview my_view --backend hydrolysis --theme material3 --output preview.png
water preview my_view --backend hydrolysis --theme glass --output preview-glass.png
```

Interactive Hydrolysis runs use `[hydrolysis] theme` in `Water.toml`, with
`water run --theme material3|glass` as a one-run override. An application can
also override the managed runner's style directly from Rust by installing
`hydrolysis::RuntimeStyle::new(style)` into `env` inside `app(mut env)` (alongside
any static or reactive `Theme::color_scheme(..)`).
