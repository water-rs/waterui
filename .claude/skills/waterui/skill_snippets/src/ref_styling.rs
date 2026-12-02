//! Snippets from `.claude/skills/waterui/references/styling.md`, in file order.
//! Transcription conventions are documented in the crate README.
//!
//! The Material 3 blocks need the `hydrolysis-m3` dev-dependency, so they
//! live behind the `compile-gate-tests` feature at the bottom of this file.

use waterui::prelude::*;

// ---------------------------------------------------------------------------
// styling.md § "## Theme color tokens" — rust block 1/19
// Listing: three token applications.
// ---------------------------------------------------------------------------
pub fn styling_block_01() {
    use waterui::theme::color::{Accent, Foreground, Surface};

    let _: Option<Accent> = None;

    let _ = { text("Title").foreground(Foreground) };
    let _ = { text("Caption").caption().muted() };
    let card = Divider;
    let _ = { card.background(Surface) };
    let _ = { button("Delete").action(|| {}).tint(Color::red()) };
}

// ---------------------------------------------------------------------------
// styling.md § "## Theme color tokens" (prose): converting a token to a value,
// `let indicator: Color = SurfaceVariant.into();`, and the complete token set.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn styling_token_as_value_prose() {
    use waterui::theme::color::{
        AccentContainer, AccentForeground, Background, Border, DisabledForeground, Error,
        ErrorForeground, Scrim, SelectionContainer, SelectionForeground, SurfaceVariant, Tertiary,
        TertiaryContainer, TertiaryForeground, UnemphasizedSelection,
    };

    let indicator: Color = SurfaceVariant.into();
    let _ = indicator;

    let _ = (Background, Border, AccentContainer, AccentForeground);
    let _ = (
        Tertiary,
        TertiaryContainer,
        SelectionContainer,
        SelectionForeground,
    );
    let _ = (Error, ErrorForeground);
    let _ = (
        TertiaryForeground,
        DisabledForeground,
        UnemphasizedSelection,
        Scrim,
    );
    let _ = SurfaceVariant.size(80.0, 40.0);
}

// ---------------------------------------------------------------------------
// styling.md § "## Installing a theme (dark mode, custom fonts)" — rust block 2/19
// ---------------------------------------------------------------------------
pub mod styling_block_02 {
    use waterui::app::{App, Windows};
    use waterui::prelude::*;
    use waterui::text::font::{FontWeight, ResolvedFont};

    fn root(_dark: Binding<bool>) -> impl View {
        text("root")
    }

    pub fn app(mut env: Environment) -> App<impl Windows> {
        let dark = Binding::new(true);
        env.install(
            Theme::new()
                .color_scheme(dark.select(ColorScheme::Dark, ColorScheme::Light))
                .colors(ColorSettings::new().accent(Srgb::from_hex("#0066CC"))) // per-token setters
                .fonts(FontSettings::new().body(ResolvedFont::with_family(
                    16.0,
                    FontWeight::Normal,
                    "Inter",
                ))),
        );
        App::new(env).window(Window::new("Themed", move || root(dark.clone())))
    }
}

// ---------------------------------------------------------------------------
// styling.md § "## Installing a theme (dark mode, custom fonts)" (prose): reading
// the active color scheme. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn styling_color_scheme_read_prose(env: &Environment) {
    let _: Computed<ColorScheme> = waterui::theme::current_color_scheme(env);
    let _: Option<Computed<ColorScheme>> = waterui::theme::installed_color_scheme(env);
    let _: Computed<ColorScheme> = waterui::theme::system_color_scheme(env);
    let _: Option<Computed<ColorScheme>> = waterui::theme::installed_system_color_scheme(env);
    let _: SystemColorScheme = SystemColorScheme::new(ColorScheme::Light);
}

// ---------------------------------------------------------------------------
// styling.md § "## Concrete colors" — rust block 3/19
// Listing: seven `Color` constructors, then the `Srgb` group.
// ---------------------------------------------------------------------------
pub fn styling_block_03() {
    let (r, g, b) = (0.23_f32, 0.51_f32, 0.96_f32);
    let (l, c, h) = (0.6_f32, 0.15_f32, 260.0_f32);

    let _ = { Color::srgb_hex("#3B82F6") };
    let _ = {
        Color::srgb(59, 130, 246) // 0-255 integers
    };
    let _ = {
        Color::srgb_u32(0x3B82F6) // 0xRRGGBB
    };
    let _ = { Color::srgb_f32(0.23, 0.51, 0.96) };
    let _ = { Color::p3(r, g, b) };
    let _ = { Color::oklch(l, c, h) };
    let _ = { Color::transparent() };

    use waterui::color::Srgb;
    const BRAND: Srgb = Srgb::from_hex("#3B82F6"); // const-evaluable — works in const fn too
    let _ = {
        Srgb::new(0.8, 0.9, 1.0) // 0.0-1.0 floats (unlike Color::srgb)
    };
    let _ = { Srgb::WHITE };
    let _ = { Srgb::BLACK };

    let _ = BRAND;
}

// ---------------------------------------------------------------------------
// styling.md § "## Concrete colors" (prose): `Srgb` is itself a view and a
// valid `.foreground()` / `.background()` argument, and the color transforms.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn styling_color_transforms_prose() {
    use waterui::color::Srgb;

    let _ = Divider.foreground(Srgb::from_hex("#3B82F6"));
    let _ = Divider.background(Srgb::from_hex("#3B82F6"));
    let _ = Color::from(Srgb::from_hex("#3B82F6"));
    let _ = Color::try_srgb_hex("#3B82F6");
    let _ = (Color::red(), Color::deep_orange());

    let c = Color::srgb_hex("#3B82F6");
    let _ = c.clone().lighten(0.1);
    let _ = c.clone().darken(0.1);
    let _ = c.clone().saturate(0.1);
    let _ = c.clone().desaturate(0.1);
    let _ = c.clone().hue_rotate(Angle::degrees(30.0));
    let _ = c.clone().mix(Color::transparent(), 0.5);
    let _ = c.with_opacity(Binding::new(0.5_f32));
}

// ---------------------------------------------------------------------------
// styling.md § "## Concrete colors" — rust block 4/19
//
// A bare list of names. Each is a unit struct that is also a `View`, so each is
// transcribed as its own expression.
// ---------------------------------------------------------------------------
pub fn styling_block_04() {
    let _ = Red;
    let _ = Pink;
    let _ = Purple;
    let _ = DeepPurple;
    let _ = Indigo;
    let _ = Blue;
    let _ = LightBlue;
    let _ = Cyan;
    let _ = Teal;
    let _ = Green;
    let _ = LightGreen;
    let _ = Lime;
    let _ = Yellow;
    let _ = Amber;
    let _ = Orange;
    let _ = DeepOrange;
    let _ = Brown;
    let _ = Grey;
    let _ = BlueGrey;
}

// ---------------------------------------------------------------------------
// styling.md § "## Concrete colors" — rust block 5/19
// Listing: three uses of a named palette color.
// ---------------------------------------------------------------------------
pub fn styling_block_05() {
    let view = Divider;
    let _ = { view.background(Blue) };
    let _ = {
        Blue.size(80.0, 80.0) // a colored rectangle
    };
    let _ = { Blue.with_opacity(0.5) };
}

// ---------------------------------------------------------------------------
// styling.md § "## Reactive colors" — rust block 6/19
// ---------------------------------------------------------------------------
pub fn styling_block_06() -> impl View {
    use waterui::theme::color::SurfaceVariant;

    let selected = Binding::new(true);
    let indicator: Color = SurfaceVariant.into();
    let clear = Color::transparent();

    let fill = selected.select(indicator, clear);
    Rectangle.fill(fill).size(64.0, 32.0)
}

// ---------------------------------------------------------------------------
// styling.md § "## Backgrounds, materials, gradients" — rust block 7/19
// ---------------------------------------------------------------------------
pub fn styling_block_07() {
    use waterui::theme::color::Surface;

    use waterui::background::Material;

    let view = Divider;
    let _ = {
        view.background(Surface) // a color or token
    };
    let view = Divider;
    let _ = {
        view.background(Material::Regular) // platform blur material
    };
    // Material::UltraThin | Thin | Regular | Thick | UltraThick
    let _ = (
        Material::UltraThin,
        Material::Thin,
        Material::Thick,
        Material::UltraThick,
    );
    let view = Divider;
    let _ = {
        // any view is a valid background
        view.background(RoundedRectangle::new(12.0).fill(Surface))
    };
}

// ---------------------------------------------------------------------------
// styling.md § "## Backgrounds, materials, gradients" (prose): `.material_group()`
// over two glass backgrounds. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn styling_material_group_prose() -> impl View {
    use waterui::background::Glass;

    let a = Divider;
    let b = Divider;
    hstack((
        a.background(Glass::regular()),
        b.background(Glass::regular()),
    ))
    .material_group()
}

// ---------------------------------------------------------------------------
// styling.md § "## Backgrounds, materials, gradients" — rust block 8/19
// Listing: three glass backgrounds.
// ---------------------------------------------------------------------------
pub fn styling_block_08() {
    use waterui::theme::color::Accent;

    use waterui::background::Glass;

    let view = Divider;
    let _ = {
        view.background(Glass::regular()) // capsule pill, the default
    };
    let view = Divider;
    let _ = {
        view.background(Glass::clear().interactive(true)) // over media; reacts to touch
    };
    let view = Divider;
    let _ = {
        view.background(
            Glass::regular()
                .tint(Accent)
                .shape(RoundedRectangle::new(16.0)),
        )
    };
}

// ---------------------------------------------------------------------------
// styling.md § "## Backgrounds, materials, gradients" (prose): the prelude
// carries `Gradient`, `GradientStops` and `MeshGradient`.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn styling_prelude_gradients_prose() {
    let _: Option<Gradient> = None;
    let _: Option<GradientStops> = None;
    let _: Option<MeshGradient> = None;
}

// ---------------------------------------------------------------------------
// styling.md § "## Backgrounds, materials, gradients" — rust block 9/19
// ---------------------------------------------------------------------------
pub fn styling_block_09() {
    let view = Divider;

    use waterui::color::Working;
    use waterui::color::working::from_linear_srgb;
    use waterui::gradient::{
        AnimatedMeshGradient, AnimatedMeshGradientConfig, FlowingGradient, Gradient, MeshGradient,
    };
    use waterui::layout::UnitPoint;
    use waterui::theme::color::{Accent, Surface};

    let rose = Color::srgb_hex("#FF4D80");
    let sky = Color::new(Working(from_linear_srgb([0.3, 0.5, 1.0], 1.0)));

    let progress = Binding::new(0.5_f32);
    let stops_signal = progress.map({
        let rose = rose.clone();
        let sky = sky.clone();
        move |p| vec![(0.0, rose.clone()), (p, sky.clone())]
    });
    let colors = Binding::new(vec![rose.clone(); 9]);

    let _ = {
        // theme tokens, evenly spaced
        Gradient::linear(
            [Accent.into(), Surface.into()],
            UnitPoint::TOP,
            UnitPoint::BOTTOM,
        )
    };
    let _ = {
        // reactive (offset, Color) stops
        Gradient::linear(stops_signal, UnitPoint::LEADING, UnitPoint::TRAILING)
    };
    let _ = {
        view.background(Gradient::radial(
            [rose.clone(), sky.clone()],
            UnitPoint::CENTER,
            0.0,
            0.7,
        ))
    };
    let _ = {
        Gradient::angular(
            vec![(0.0, rose), (1.0, sky)],
            UnitPoint::CENTER,
            Angle::ZERO,
            Angle::FULL,
        )
    };
    let _ = {
        // colors: any signal of Colors
        MeshGradient::new(3, 3, colors.clone()).size(300.0, 200.0)
    };
    let _ = {
        // flows with the canvas clock, on every backend
        AnimatedMeshGradient::new(AnimatedMeshGradientConfig::aqua_bloom())
    };
    let _ = {
        // drifting noise bands, GPU only
        FlowingGradient::new()
    };
}

// ---------------------------------------------------------------------------
// styling.md § "## Shapes" — rust block 10/19
// ---------------------------------------------------------------------------
pub fn styling_block_10() {
    let photo = Divider;

    use waterui::shape::{CornerRadii, CornerRadius, Ellipse, Path};
    use waterui::theme::color::Accent;

    let _ = {
        Circle.fill(Color::srgb_hex("#3B82F6")).size(80.0, 80.0) // solid color fill
    };
    let _ = {
        Capsule.stroke(Accent, 2.0).size(120.0, 40.0) // stroked shape outline
    };
    let _ = {
        Circle
            .fill(Gradient::linear(
                [Color::srgb_hex("#38BDF8"), Color::srgb_hex("#A855F7")],
                UnitPoint::TOP_LEADING,
                UnitPoint::BOTTOM_TRAILING,
            ))
            .size(80.0, 80.0)
    };
    let _ = {
        Gradient::linear(
            [Color::srgb_hex("#38BDF8"), Color::srgb_hex("#A855F7")],
            UnitPoint::LEADING,
            UnitPoint::TRAILING,
        )
        .mask(text("Title").title())
    };
    let _ = {
        photo.clip(Circle) // clip a view to the shape
    };
    let photo = Divider;
    let _ = {
        photo.clip(RoundedRectangle::new(12.0)) // radius in logical points
    };
    let photo = Divider;
    let _ = { photo.clip(RoundedRectangle::new(CornerRadius::fraction(0.1))) };
    let photo = Divider;
    let _ = {
        photo.clip(RoundedRectangle::new(CornerRadii::new(
            12.0, 12.0, 0.0, 0.0,
        )))
    };

    let _: Option<Capsule> = None;
    let _: Option<Ellipse> = None;
    let _: Option<Path> = None;
    let _: Option<Rectangle> = None;
    let _: Option<RoundedRectangle> = None;
    let _ = CornerRadii::new(
        CornerRadius::fraction(0.1),
        CornerRadius::fraction(0.1),
        0.2,
        0.2,
    );
    fn needs_shape_ext<S: ShapeExt>(_s: S) {}
    needs_shape_ext(Circle);
}

// ---------------------------------------------------------------------------
// styling.md § "## Shapes" — rust block 11/19
// ---------------------------------------------------------------------------
pub fn styling_block_11() -> impl View {
    use waterui::shape::{Path, ShapeExt};
    use waterui::theme::color::Accent;

    let triangle = Path::new()
        .move_to(0.5, 0.0)
        .line_to(1.0, 1.0)
        .line_to(0.0, 1.0)
        .close();
    triangle.fill(Accent).size(80.0, 80.0)
}

// ---------------------------------------------------------------------------
// styling.md § "## Shapes" (prose): `quad_to(cx, cy, x, y)`,
// `cubic_to(c1x, c1y, c2x, c2y, x, y)` and `arc(cx, cy, rx, ry, start, sweep)`.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn styling_path_cubic_prose() {
    use waterui::shape::Path;

    let _ = Path::new()
        .move_to(0.0, 0.0)
        .quad_to(0.5, 0.0, 1.0, 0.5)
        .arc(0.5, 0.5, 0.5, 0.5, Angle::ZERO, Angle::HALF)
        .cubic_to(0.2, 0.0, 0.8, 1.0, 1.0, 1.0);
}

// ---------------------------------------------------------------------------
// styling.md § "## Shapes" — rust block 12/19
// Listing: the fill-carrying form, then the progress-driven form.
// ---------------------------------------------------------------------------
pub fn styling_block_12() {
    use core::time::Duration;
    use waterui::animation::Repeat;

    let shape = Circle;
    let target = Rectangle;
    let fill = Color::srgb_hex("#22C55E");
    let t = Binding::new(0.5_f32);

    let _ = {
        Circle
            .morph_to(RoundedRectangle::new(20.0), Color::srgb_hex("#3B82F6"))
            .animation(
                Animation::ease_in_out(Duration::from_millis(600))
                    .repeat(Repeat::Forever { autoreverse: true }),
            )
            .size(90.0, 90.0)
    };

    let _ = {
        // or drive it from a 0..=1 signal instead
        shape.morph_to(target, fill).progress(t.clone())
    };
}

// ---------------------------------------------------------------------------
// styling.md § "## Shapes" (prose): `FilledShape::morph_to(target)` with no
// fill argument keeps an already-applied fill. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn styling_filled_shape_morph_prose() {
    let _ = Circle.fill(Color::transparent()).morph_to(Rectangle);
}

// ---------------------------------------------------------------------------
// styling.md § "## Borders and shadows" — rust block 13/19
// Listing: a plain border, a configured border, a shadow; then the prose's
// `Shadow::new(v)` / `Shadow::splat(v)`.
// ---------------------------------------------------------------------------
pub fn styling_block_13() {
    use waterui::border::Border;
    use waterui::theme::color::Accent;

    let card = Divider;
    let _ = {
        card.border(Color::srgb_hex("#E5E7EB"), 1.0) // all edges, square corners
    };
    let card = Divider;
    let _ = {
        card.border_shape(Capsule, Accent, 1.0) // stroke along any Shape outline
    };
    let card = Divider;
    let _ = {
        card.border_with(Border::new(Accent, 1.0).shape(Circle)) // shape-aware Border builder
    };
    let card = Divider;
    let _ = {
        card.border_with(
            Border::new(Accent, 1.0)
                .corner_radius(12.0)
                .edges(EdgeSet::BOTTOM),
        )
    };
    let avatar = Divider;
    let _ = { avatar.clip(Circle).shadow(Shadow::new(4.0)) };
    let card = Divider;
    let _ = {
        card.shadow(
            Shadow::new(8.0)
                .color(Color::srgb(0, 0, 0).with_opacity(0.2))
                .offset(0.0, 2.0)
                .silhouette(RoundedRectangle::new(8.0)),
        )
    };
}

// ---------------------------------------------------------------------------
// styling.md § "## Floating surfaces" (prose): `.floating()`.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn styling_floating_prose() {
    let _ = Divider.floating();
}

// ---------------------------------------------------------------------------
// styling.md § "## Icons" — rust block 14/19
// ---------------------------------------------------------------------------
// styling.md writes `mdi::`/`lucide::` qualified so the icon set stays visible.
#[allow(unknown_lints, qualified_waterui_path)]
pub fn styling_block_14() {
    use waterui::theme::color::Accent;

    use waterui_icons_lucide as lucide;
    use waterui_icons_material_icon as mdi;

    let _ = { mdi::check_circle() };
    let _ = { mdi::delete().icon_size(20.0) };
    let _ = {
        mdi::flag().foreground(Accent) // theme color
    };
    let _ = { lucide::star().foreground(Color::srgb_hex("#F59E0B")) };
    let _ = {
        lucide::arrow_left().auto_mirror(false) // directional icons mirror in RTL by default
    };
}

// ---------------------------------------------------------------------------
// styling.md § "## Icons" — rust block 15/19
//
//     #[cfg(target_vendor = "apple")]
//     use waterui_apple::SfSymbol;
//
// NOT COMPILABLE BY DESIGN here: proving it would mean adding the
// target-scoped `waterui-apple` dependency the snippet's companion
// TOML fence declares, and this crate is not built for Apple targets only.
// Recorded rather than transcribed.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// styling.md § "## Material 3 with the Hydrolysis renderer" — blocks 16–19
// need the `hydrolysis` and `hydrolysis-m3` dev-dependencies, so they sit
// behind the `compile-gate-tests` feature. They must never be executed.
// ---------------------------------------------------------------------------
#[cfg(all(test, feature = "compile-gate-tests"))]
mod material3 {
    use waterui::prelude::*;

    /// Glue: the `app(env) -> App<impl Windows>` every example library exposes.
    fn app(env: Environment) -> App<impl Windows> {
        App::new(env).window(Window::new("", move || vstack((text("demo"),))))
    }

    // -----------------------------------------------------------------------
    // styling.md § "## Material 3" — rust block 16/19
    // Listing: the style is a `hydrolysis::Style` value the entry point takes.
    // -----------------------------------------------------------------------
    #[test]
    fn styling_block_16() {
        {
            let env = Environment::new();
            hydrolysis::run(app, env, hydrolysis_m3::Material3::defaults()); // light+dark baseline
        }
        {
            let env = Environment::new();
            hydrolysis::run(app, env, hydrolysis_m3::Material3::dark());
        }
    }

    // -----------------------------------------------------------------------
    // styling.md § "## Material 3" — rust block 17/19
    // -----------------------------------------------------------------------
    fn view() -> impl View {
        vstack((text("demo"),))
    }

    #[waterui::test(view, theme = hydrolysis_m3::Material3::defaults(), offscreen)]
    fn styling_block_17(_app: &mut waterui_testing::OffscreenApp) {}

    // -----------------------------------------------------------------------
    // styling.md § "## Material 3" — rust block 18/19
    // Scoped install: the `Style` trait's `install_tokens` on one environment.
    // -----------------------------------------------------------------------
    #[test]
    fn styling_block_18() {
        use hydrolysis::Style;
        use hydrolysis_m3::{Material3, MaterialColorScheme};

        let my_scheme = MaterialColorScheme::baseline_light();
        let mut scoped_env = Environment::new();
        Material3::with_colors(my_scheme).install_tokens(&mut scoped_env);
    }

    // -----------------------------------------------------------------------
    // styling.md § "## Material 3" — rust block 19/19
    // -----------------------------------------------------------------------
    #[test]
    fn styling_block_19() {
        use hydrolysis_m3::{Argb, Material3, MaterialColorMode, MaterialColorSource};

        let _ = Material3::with_seed(Argb(0xFF6750A4)); // light
        let _ = Material3::with_seed_mode(Argb(0xFF6750A4), MaterialColorMode::Dark); // dark

        // Full control: build paired schemes from a source, pick one mode.
        let source = MaterialColorSource::new(Argb(0xFF6750A4)); // variant, contrast, spec version
        let schemes = source.schemes(); // paired light/dark
        let _ = Material3::with_color_schemes(&schemes, MaterialColorMode::Light);
    }

    // -----------------------------------------------------------------------
    // styling.md § "## Material 3" (prose): Material role tokens in
    // `hydrolysis_m3::color::*`. Not counted as a rust block.
    // -----------------------------------------------------------------------
    #[test]
    fn styling_material_role_tokens() {
        use hydrolysis_m3::color::{
            OnPrimary, OnSurfaceVariant, Primary, PrimaryContainer, SurfaceContainerHighest,
        };

        let _ = Primary;
        let _ = OnPrimary;
        let _ = PrimaryContainer;
        let _ = SurfaceContainerHighest;
        let _ = OnSurfaceVariant;
    }
}
