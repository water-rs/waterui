//! The runners' theme-token assembly must order framework defaults <
//! `Style::install_tokens` < the application's own environment
//! (water-rs/hydrolysis#203): a `Theme` the application installs is never
//! replaced by the runtime, a style installing its tokens sees the
//! application's colour scheme, and a reactive scheme keeps the resolved
//! tokens live.

use std::cell::RefCell;
use std::rc::Rc;

use hydrolysis::testing::TestStyle;
use hydrolysis::{FontFamilyResolution, HeadlessRuntime, SemanticRuntime};
use waterui::app::App;
use waterui::color::WorkingColor;
use waterui::graphics::color::Srgb;
use waterui::reactive::binding;
use waterui::theme::color::{Background, Foreground};
use waterui::theme::{
    ColorDerivation, ColorScheme, Theme, install_color_derivation, installed_color_scheme,
    installed_color_signal,
};
use waterui::{Computed, Signal};
use waterui_core::handler::AnyViewBuilder;
use waterui_core::{AnyView, Environment, View};

/// The probe style's projected background under a Light scheme — a colour no
/// framework default produces, so a resolved match proves the style's tokens
/// landed and saw the scheme.
fn probe_light_background() -> WorkingColor {
    Srgb::from_u32(0xEA_EF_F5).resolve()
}

/// The probe style's projected background under a Dark scheme.
fn probe_dark_background() -> WorkingColor {
    Srgb::from_u32(0x14_1B_24).resolve()
}

/// The probe style's projected foreground, likewise scheme-keyed.
fn probe_light_foreground() -> WorkingColor {
    Srgb::from_u32(0x22_2B_36).resolve()
}

/// The probe style's projected dark-scheme foreground.
fn probe_dark_foreground() -> WorkingColor {
    Srgb::from_u32(0xE4_E9_F0).resolve()
}

/// A minimal style whose `install_tokens` derives `Background`/`Foreground`
/// from the colour scheme — the same seam a style package's dynamic-colour
/// installer uses, expressed locally so the token-ordering contract is tested
/// without a style package.
fn probe_style() -> TestStyle {
    TestStyle::with_token_installer(|env| {
        install_color_derivation::<Background>(
            env,
            ColorDerivation::new(|scheme| match scheme {
                ColorScheme::Dark => probe_dark_background(),
                ColorScheme::Light => probe_light_background(),
            }),
        );
        install_color_derivation::<Foreground>(
            env,
            ColorDerivation::new(|scheme| match scheme {
                ColorScheme::Dark => probe_dark_foreground(),
                ColorScheme::Light => probe_light_foreground(),
            }),
        );
    })
}

/// What a [`TokenProbe`] read out of the environment it was built under.
#[derive(Default)]
struct CapturedTokens {
    scheme: Option<Computed<ColorScheme>>,
    background: Option<Computed<WorkingColor>>,
    foreground: Option<Computed<WorkingColor>>,
}

/// Records the token signals its environment resolves at build time — a
/// probe into the token layer a runner assembled.
#[derive(Clone)]
struct TokenProbe(Rc<RefCell<CapturedTokens>>);

impl View for TokenProbe {
    fn body(self, env: &Environment) -> impl View {
        let mut captured = self.0.borrow_mut();
        captured.scheme = installed_color_scheme(env);
        captured.background = installed_color_signal::<Background>(env);
        captured.foreground = installed_color_signal::<Foreground>(env);
        AnyView::new(())
    }
}

fn token_probe() -> (TokenProbe, Rc<RefCell<CapturedTokens>>) {
    let captured = Rc::new(RefCell::new(CapturedTokens::default()));
    (TokenProbe(Rc::clone(&captured)), captured)
}

/// The application's environment as every runner receives it —
/// `App::into_parts`. Building the `App` also runs the framework's own
/// composition-root installs, so `env` carries the same entries a real
/// application's environment does.
fn app_environment(env: Environment) -> Environment {
    App::new(env).into_parts().into_env()
}

/// Mounts a probe under the styled headless runtime — the same environment
/// assembly `run` performs — and builds the tree once.
fn headless_probe(
    env: Environment,
    style: impl hydrolysis::Style,
) -> (HeadlessRuntime, Rc<RefCell<CapturedTokens>>) {
    let (probe, captured) = token_probe();
    let content = AnyViewBuilder::new(move || AnyView::new(probe.clone()));
    let mut runtime = HeadlessRuntime::new_for_tests(env, content, 64, 64, style);
    let _ = runtime.pump(false);
    (runtime, captured)
}

/// Mounts a probe under the semantic runtime — the unstyled assembly the
/// other runners share before a style's tokens land.
fn semantic_probe(env: Environment) -> Rc<RefCell<CapturedTokens>> {
    let (probe, captured) = token_probe();
    let content = AnyViewBuilder::new(move || AnyView::new(probe.clone()));
    let mut runtime = SemanticRuntime::new(env, content, 64, 64, FontFamilyResolution::Strict);
    let _ = runtime.pump();
    captured
}

/// `WorkingColor` does not compare for equality; compare channel bits.
fn assert_resolved_eq(actual: WorkingColor, expected: WorkingColor, message: &str) {
    let bits = |color: WorkingColor| color.components.map(f32::to_bits);
    assert_eq!(bits(actual), bits(expected), "{message}");
}

/// The application's `Theme` outranks both the framework defaults and the
/// style's tokens: the probe style's dynamic colours must bind the
/// application's installed scheme, so the resolved tokens are the dark
/// projections.
#[test]
fn application_theme_wins_over_framework_defaults() {
    let mut app_env = Environment::new();
    app_env.install(Theme::new().color_scheme(ColorScheme::Dark));
    let (_runtime, captured) = headless_probe(app_environment(app_env), probe_style());
    let captured = captured.borrow();

    assert_eq!(
        captured.scheme.as_ref().map(Signal::snapshot),
        Some(ColorScheme::Dark),
        "the application's installed scheme must survive environment assembly"
    );
    assert_resolved_eq(
        captured
            .background
            .as_ref()
            .expect("a `Background` token must be installed")
            .snapshot(),
        probe_dark_background(),
        "`Background` must resolve to the probe's dark colour",
    );
}

/// An application that installs no `Theme` resolves the framework defaults:
/// the Light scheme and the framework's own colour baseline.
#[test]
fn bare_application_resolves_framework_defaults() {
    let captured = semantic_probe(app_environment(Environment::new()));
    let captured = captured.borrow();

    assert_eq!(
        captured.scheme.as_ref().map(Signal::snapshot),
        Some(ColorScheme::Light),
        "an application that installs nothing resolves the Light scheme"
    );
    assert_resolved_eq(
        captured
            .background
            .as_ref()
            .expect("a `Background` token must be installed")
            .snapshot(),
        Srgb::from_u32(0xFF_FF_FF).resolve(),
        "`Background` must be the framework default",
    );
    assert_resolved_eq(
        captured
            .foreground
            .as_ref()
            .expect("a `Foreground` token must be installed")
            .snapshot(),
        Srgb::from_u32(0x11_18_27).resolve(),
        "`Foreground` must be the framework default",
    );
}

/// A `Binding`-backed scheme keeps the token layer live: the style's
/// projected tokens re-resolve when the application's binding flips.
#[test]
fn reactive_color_scheme_rethemes_resolved_tokens() {
    let scheme = binding(ColorScheme::Light);
    let mut app_env = Environment::new();
    app_env.install(Theme::new().color_scheme(scheme.clone()));
    let (mut runtime, captured) = headless_probe(app_environment(app_env), probe_style());

    {
        let captured = captured.borrow();
        assert_eq!(
            captured.scheme.as_ref().map(Signal::snapshot),
            Some(ColorScheme::Light),
            "the scheme must start from the application's binding"
        );
        assert_resolved_eq(
            captured
                .background
                .as_ref()
                .expect("a `Background` token must be installed")
                .snapshot(),
            probe_light_background(),
            "`Background` must start at the probe's light colour",
        );
    }

    scheme.set(ColorScheme::Dark);
    let _ = runtime.pump(false);

    let captured = captured.borrow();
    assert_eq!(
        captured.scheme.as_ref().map(Signal::snapshot),
        Some(ColorScheme::Dark),
        "the scheme must follow the application's binding"
    );
    assert_resolved_eq(
        captured
            .background
            .as_ref()
            .expect("a `Background` token must be installed")
            .snapshot(),
        probe_dark_background(),
        "`Background` must follow the binding to the probe's dark colour",
    );
}

/// Counts how many times its body runs while recording the tokens it
/// resolves — a rebuild of the probe would run it again.
#[derive(Clone)]
struct CountingProbe {
    probe: TokenProbe,
    builds: Rc<std::cell::Cell<u32>>,
}

impl View for CountingProbe {
    fn body(self, env: &Environment) -> impl View {
        self.builds.set(self.builds.get() + 1);
        self.probe.body(env)
    }
}

/// With no style, the framework default colours are signals over the
/// installed scheme: flipping the application's scheme binding re-resolves
/// the very token signals the view captured to the dark baseline, and the
/// view's body does not run again.
#[test]
fn framework_defaults_follow_the_scheme_without_a_rebuild() {
    let scheme = binding(ColorScheme::Light);
    let mut app_env = Environment::new();
    app_env.install(Theme::new().color_scheme(scheme.clone()));
    let (probe, captured) = token_probe();
    let builds = Rc::new(std::cell::Cell::new(0));
    let counting = CountingProbe {
        probe,
        builds: Rc::clone(&builds),
    };
    let content = AnyViewBuilder::new(move || AnyView::new(counting.clone()));
    let mut runtime = SemanticRuntime::new(
        app_environment(app_env),
        content,
        64,
        64,
        FontFamilyResolution::Strict,
    );
    let _ = runtime.pump();

    let resolved = |captured: &CapturedTokens| {
        (
            captured
                .background
                .as_ref()
                .expect("a `Background` token must be installed")
                .snapshot(),
            captured
                .foreground
                .as_ref()
                .expect("a `Foreground` token must be installed")
                .snapshot(),
        )
    };
    let (background, foreground) = resolved(&captured.borrow());
    assert_resolved_eq(
        background,
        Srgb::from_u32(0xFF_FF_FF).resolve(),
        "`Background` starts at the light default",
    );
    assert_resolved_eq(
        foreground,
        Srgb::from_u32(0x11_18_27).resolve(),
        "`Foreground` starts at the light default",
    );

    scheme.set(ColorScheme::Dark);
    let _ = runtime.pump();

    let (background, foreground) = resolved(&captured.borrow());
    assert_resolved_eq(
        background,
        Srgb::from_u32(0x11_18_27).resolve(),
        "`Background` follows the scheme to the dark default",
    );
    assert_resolved_eq(
        foreground,
        Srgb::from_u32(0xF9_FA_FB).resolve(),
        "`Foreground` follows the scheme to the dark default",
    );
    assert_eq!(
        builds.get(),
        1,
        "a scheme change updates the bound tokens in place, never rebuilding the view"
    );
}

/// A colour scheme installed on a subtree re-derives the tokens that subtree
/// resolves (water-rs/waterui#4243): a Dark scheme under a Light root
/// resolves the dark defaults, while the root keeps the light ones.
#[test]
fn subtree_color_scheme_rederives_the_default_tokens() {
    let mut root = Environment::new();
    hydrolysis::theme::install_default_tokens(&mut root);
    let mut dark = root.clone();
    dark.install(Theme::new().color_scheme(ColorScheme::Dark));

    let background = |env: &Environment| {
        installed_color_signal::<Background>(env)
            .expect("the framework defaults install every colour slot")
            .snapshot()
    };
    assert_resolved_eq(
        background(&dark),
        Srgb::from_u32(0x11_18_27).resolve(),
        "a Dark scheme on a subtree resolves `Background` to the dark default",
    );
    assert_resolved_eq(
        background(&root),
        Srgb::from_u32(0xFF_FF_FF).resolve(),
        "the root keeps the light default",
    );
}

/// A reactive scheme installed on a subtree drives that subtree's derived
/// tokens in place, while a colour the application set as a value stays the
/// same in every scheme.
#[test]
fn subtree_color_scheme_binding_rederives_in_place() {
    use waterui::theme::ColorSettings;
    use waterui::theme::color::Accent;

    let accent = Srgb::from_u32(0xFF_00_00).resolve();
    let mut root = Environment::new();
    root.install(Theme::new().colors(ColorSettings::new().accent(accent)));
    hydrolysis::theme::install_default_tokens(&mut root);
    let scheme = binding(ColorScheme::Light);
    let mut subtree = root.clone();
    subtree.install(Theme::new().color_scheme(scheme.clone()));

    let background = installed_color_signal::<Background>(&subtree)
        .expect("the framework defaults install every colour slot");
    assert_resolved_eq(
        background.snapshot(),
        Srgb::from_u32(0xFF_FF_FF).resolve(),
        "`Background` starts at the light default",
    );

    scheme.set(ColorScheme::Dark);
    assert_resolved_eq(
        background.snapshot(),
        Srgb::from_u32(0x11_18_27).resolve(),
        "the subtree's `Background` follows its scheme binding in place",
    );
    assert_resolved_eq(
        installed_color_signal::<Accent>(&subtree)
            .expect("the application installs `Accent`")
            .snapshot(),
        accent,
        "a colour set as a value is the same in every scheme",
    );
}

/// Causal app-environment assembly installs platform signals (`SystemColorScheme`,
/// `ColorScheme`, `ReduceMotion`), baseline derivations, `FontSettings`, and
/// `Style::install_tokens` BEFORE `app(env)` runs. Reading all of them inside
/// `app(env)` succeeds without panicking, and overriding `Theme::color_scheme`
/// inside `app(env)` re-derives slots without overwriting `SystemColorScheme`.
#[test]
fn app_factory_observes_host_signals_and_tokens_before_app_new() {
    use waterui::ReduceMotion;
    use waterui::text::font::{Body, ResolvedFont};
    use waterui::theme::{SystemColorScheme, current_color_scheme, system_color_scheme};
    use waterui_core::resolve::Resolvable;

    let host_appearance = binding(ColorScheme::Light);
    let mut host_env = Environment::new();
    host_env.insert(ReduceMotion::new(true));
    let style = probe_style();
    let assembled = hydrolysis::theme::assemble_app_environment(
        host_env,
        &Environment::new(),
        Some(&style),
        host_appearance.clone(),
    );

    // Simulating `app(mut env)` reading ambient tokens and signals before `App::new(env)`.
    let mut env = assembled;
    let ambient_active = current_color_scheme(&env);
    let ambient_system = system_color_scheme(&env);
    assert_eq!(ambient_active.snapshot(), ColorScheme::Light);
    assert_eq!(ambient_system.snapshot(), ColorScheme::Light);
    assert!(ReduceMotion::is_reduced(&env));
    assert_resolved_eq(
        Foreground.resolve(&env).snapshot(),
        probe_light_foreground(),
        "`Foreground` must resolve to the style's light colour inside `app(env)`",
    );
    assert_resolved_eq(
        Background.resolve(&env).snapshot(),
        probe_light_background(),
        "`Background` must resolve to the style's light colour inside `app(env)`",
    );
    let body_font: ResolvedFont = Body.resolve(&env).snapshot();
    assert!(
        body_font.size() > 0.0,
        "`FontSettings` must be installed before `app(env)`"
    );
    assert_eq!(
        env.get::<SystemColorScheme>().map(Signal::snapshot),
        Some(ColorScheme::Light),
    );

    // Override active scheme to Dark inside `app(env)`.
    env.install(Theme::new().color_scheme(ColorScheme::Dark));
    let parts_env = App::new(env).into_parts().into_env();

    assert_eq!(
        current_color_scheme(&parts_env).snapshot(),
        ColorScheme::Dark,
        "app's `Theme::color_scheme(Dark)` override must win for `current_color_scheme`"
    );
    assert_resolved_eq(
        Background.resolve(&parts_env).snapshot(),
        probe_dark_background(),
        "`Background` must re-derive to dark after `Theme::color_scheme(Dark)`",
    );
    assert_resolved_eq(
        Foreground.resolve(&parts_env).snapshot(),
        probe_dark_foreground(),
        "`Foreground` must re-derive to dark after `Theme::color_scheme(Dark)`",
    );
    assert_eq!(
        system_color_scheme(&parts_env).snapshot(),
        ColorScheme::Light,
        "`system_color_scheme` must stay Light after `Theme::color_scheme(Dark)`"
    );

    // Live host OS appearance flips update `system_color_scheme` without clobbering app's override.
    host_appearance.set(ColorScheme::Dark);
    assert_eq!(
        system_color_scheme(&parts_env).snapshot(),
        ColorScheme::Dark
    );
    assert_eq!(
        current_color_scheme(&parts_env).snapshot(),
        ColorScheme::Dark
    );

    host_appearance.set(ColorScheme::Light);
    assert_eq!(
        system_color_scheme(&parts_env).snapshot(),
        ColorScheme::Light
    );
    assert_eq!(
        current_color_scheme(&parts_env).snapshot(),
        ColorScheme::Dark,
        "host OS appearance flip must not clobber the app's `ColorScheme` override"
    );
}

/// An `app(env)` that does not override `ColorScheme` tracks live host OS
/// appearance flips in place across `current_color_scheme`, `system_color_scheme`,
/// and derived color slots.
#[test]
fn app_without_override_tracks_live_host_appearance_in_place() {
    use waterui::theme::{current_color_scheme, system_color_scheme};
    use waterui_core::resolve::Resolvable;

    let host_appearance = binding(ColorScheme::Light);
    let style = probe_style();
    let env = hydrolysis::theme::assemble_app_environment(
        Environment::new(),
        &Environment::new(),
        Some(&style),
        host_appearance.clone(),
    );

    let parts_env = App::new(env).into_parts().into_env();
    let active = current_color_scheme(&parts_env);
    let system = system_color_scheme(&parts_env);
    let bg = Background.resolve(&parts_env);
    let fg = Foreground.resolve(&parts_env);

    assert_eq!(active.snapshot(), ColorScheme::Light);
    assert_eq!(system.snapshot(), ColorScheme::Light);
    assert_resolved_eq(bg.snapshot(), probe_light_background(), "starts light");
    assert_resolved_eq(fg.snapshot(), probe_light_foreground(), "starts light");

    host_appearance.set(ColorScheme::Dark);
    assert_eq!(active.snapshot(), ColorScheme::Dark);
    assert_eq!(system.snapshot(), ColorScheme::Dark);
    assert_resolved_eq(
        bg.snapshot(),
        probe_dark_background(),
        "flips to dark in place",
    );
    assert_resolved_eq(
        fg.snapshot(),
        probe_dark_foreground(),
        "flips to dark in place",
    );

    host_appearance.set(ColorScheme::Light);
    assert_eq!(active.snapshot(), ColorScheme::Light);
    assert_eq!(system.snapshot(), ColorScheme::Light);
    assert_resolved_eq(
        bg.snapshot(),
        probe_light_background(),
        "flips back to light",
    );
    assert_resolved_eq(
        fg.snapshot(),
        probe_light_foreground(),
        "flips back to light",
    );
}

/// A static style (like `Material3::dark()` or `Glass`) that installs a fixed
/// `ColorScheme` inside `install_tokens` never overwrites `SystemColorScheme`.
#[test]
fn static_style_never_overwrites_system_color_scheme() {
    use waterui::theme::{current_color_scheme, system_color_scheme};

    let host_appearance = binding(ColorScheme::Light);
    let static_dark_style = TestStyle::with_token_installer(|env| {
        env.install(Theme::new().color_scheme(ColorScheme::Dark));
    });
    let env = hydrolysis::theme::assemble_app_environment(
        Environment::new(),
        &Environment::new(),
        Some(&static_dark_style),
        host_appearance.clone(),
    );

    assert_eq!(current_color_scheme(&env).snapshot(), ColorScheme::Dark);
    assert_eq!(system_color_scheme(&env).snapshot(), ColorScheme::Light);
    host_appearance.set(ColorScheme::Dark);
    assert_eq!(system_color_scheme(&env).snapshot(), ColorScheme::Dark);
    host_appearance.set(ColorScheme::Light);
    assert_eq!(system_color_scheme(&env).snapshot(), ColorScheme::Light);
    assert_eq!(current_color_scheme(&env).snapshot(), ColorScheme::Dark);
}

/// An application that installs `hydrolysis::RuntimeStyle` in `app(mut env)`
/// supplies both its token set and its runtime `WidgetTheme` to the runner,
/// overriding the fallback style passed to `hydrolysis::run` while keeping
/// `SystemColorScheme` intact.
#[test]
fn app_installed_runtime_style_overrides_fallback_theme_and_tokens() {
    use waterui::theme::{current_color_scheme, system_color_scheme};
    use waterui_core::resolve::Resolvable;

    let fallback_bg = Srgb::from_u32(0xAA_BB_CC).resolve();
    let fallback_style = TestStyle::with_token_installer(move |env| {
        install_color_derivation::<Background>(env, ColorDerivation::new(move |_| fallback_bg));
    });
    let host_appearance = binding(ColorScheme::Light);

    let assembled = hydrolysis::theme::assemble_app_environment(
        Environment::new(),
        &Environment::new(),
        Some(&fallback_style),
        host_appearance.clone(),
    );
    assert_resolved_eq(
        Background.resolve(&assembled).snapshot(),
        fallback_bg,
        "before app(env) overrides the style, fallback tokens are active",
    );

    // Inside `app(mut env)`: install the app's own `RuntimeStyle` and override scheme.
    let mut env = assembled;
    env.install(hydrolysis::RuntimeStyle::new(probe_style()));
    env.install(Theme::new().color_scheme(ColorScheme::Dark));

    assert_resolved_eq(
        Background.resolve(&env).snapshot(),
        probe_dark_background(),
        "installing `RuntimeStyle` immediately applies its tokens under the app's scheme",
    );
    assert_eq!(
        system_color_scheme(&env).snapshot(),
        ColorScheme::Light,
        "installing `RuntimeStyle` must preserve `SystemColorScheme`"
    );

    let fallback_rc: Rc<dyn hydrolysis::Style> = Rc::new(fallback_style);
    let resolved_theme =
        hydrolysis::theme::resolve_runtime_style(&mut env, Rc::clone(&fallback_rc));
    let expected_rc = env
        .get::<hydrolysis::RuntimeStyle>()
        .expect("`RuntimeStyle` remains installed")
        .style();
    assert!(
        Rc::ptr_eq(
            &resolved_theme,
            &(Rc::clone(expected_rc) as Rc<dyn hydrolysis::theme::WidgetTheme>)
        ),
        "runner must select the app's installed `RuntimeStyle` instead of the fallback style"
    );
    assert_eq!(current_color_scheme(&env).snapshot(), ColorScheme::Dark);
    host_appearance.set(ColorScheme::Dark);
    assert_eq!(system_color_scheme(&env).snapshot(), ColorScheme::Dark);
}

/// Even when an application inserts `hydrolysis::RuntimeStyle` directly via
/// `Environment::insert` (without `Plugin::install`), `resolve_runtime_style`
/// still installs its tokens over the fallback style and uses its `WidgetTheme`.
#[test]
fn app_inserted_runtime_style_layers_tokens_and_overrides_fallback() {
    use waterui_core::resolve::Resolvable;

    let fallback_bg = Srgb::from_u32(0xAA_BB_CC).resolve();
    let fallback_style = TestStyle::with_token_installer(move |env| {
        install_color_derivation::<Background>(env, ColorDerivation::new(move |_| fallback_bg));
    });
    let host_appearance = binding(ColorScheme::Light);
    let mut env = hydrolysis::theme::assemble_app_environment(
        Environment::new(),
        &Environment::new(),
        Some(&fallback_style),
        host_appearance,
    );
    env.insert(hydrolysis::RuntimeStyle::new(probe_style()));
    env.install(Theme::new().color_scheme(ColorScheme::Dark));

    let fallback_rc: Rc<dyn hydrolysis::Style> = Rc::new(fallback_style);
    let resolved_theme = hydrolysis::theme::resolve_runtime_style(&mut env, fallback_rc);
    let expected_rc = env
        .get::<hydrolysis::RuntimeStyle>()
        .expect("`RuntimeStyle` remains present")
        .style();
    assert!(Rc::ptr_eq(
        &resolved_theme,
        &(Rc::clone(expected_rc) as Rc<dyn hydrolysis::theme::WidgetTheme>)
    ));
    assert_resolved_eq(
        Background.resolve(&env).snapshot(),
        probe_dark_background(),
        "inserted `RuntimeStyle` tokens must replace the fallback style under the app's Dark scheme",
    );
}
