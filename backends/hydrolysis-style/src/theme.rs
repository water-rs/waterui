//! Hydrolysis's theme contract: what a style package implements, and how the
//! runtime assembles the environment's theme tokens.
//!
//! A style package (Material 3, a glass theme, a test theme) is a
//! [`Style`](crate::Style): a [`WidgetTheme`] plus a token installer. The
//! contract is everything a style package names from Hydrolysis:
//!
//! - [`WidgetTheme`], the declarative widget looks the renderer measures,
//!   places, hit-tests, records and animates from;
//! - the motion and metric token tables a theme returns, such as
//!   [`InteractionMotion`] and [`ListMetrics`];
//! - the looks a theme returns for each widget family (water-rs/waterui#1434),
//!   such as [`ButtonLook`] for a
//!   [`ButtonSpec`], [`SwitchLook`] for a [`ToggleSpec`], [`StepperLook`]
//!   for a [`StepperSpec`], [`SegmentedLook`] for a [`SegmentedSpec`],
//!   [`MenuLook`] for a [`MenuSpec`], [`MenuPickerLook`] and
//!   [`RadioGroupLook`] for a [`PickerSpec`] and [`LinearProgressLook`] for a
//!   [`ProgressSpec`], [`NavigationBarLook`] for a [`NavigationSpec`],
//!   [`TabsLook`] for a [`TabsSpec`] and [`GlassLook`] for a
//!   `.background(Glass…)`, built from the look vocabulary: [`Driven`] values over
//!   the widget's [`Inputs`] with their [`Motion`], [`Custom`] parts,
//!   [`Label`] styling and [`HitRegion`]s;
//! - the engine-provided chrome primitives a theme describes interactive
//!   chrome with instead of drawing it — [`Surface`] with its [`Fill`] or
//!   [`Backdrop`], [`CornerShape`], [`Elevation`], [`StateLayer`],
//!   [`PressFeedback`] and [`FocusIndicator`], bundled per widget part as
//!   [`Chrome`] — which Hydrolysis records once and animates through live
//!   operands;
//! - the presentation plugins a style package installs on composed controls:
//!   [`Chrome`], [`InteractionFocusBinding`] and [`ModalInteraction`].
//!
//! Drawing goes through the render-target-neutral recording vocabulary of
//! `cherenkov-record` ([`Recorder`](cherenkov_record::Recorder),
//! [`Paint`](cherenkov_record::Paint),
//! [`MaterialRegistry`]), never through a
//! render engine, so a theme renders on every target Hydrolysis draws
//! through. A style package depends on Hydrolysis, the framework crates whose
//! configuration types the contract names, and `cherenkov-record`.
//!
//! # Token assembly
//!
//! `install_theme_tokens` installs the runtime's theme tokens in precedence
//! order: framework defaults < [`Style::install_tokens`](crate::Style) < the
//! application's own environment. Every runner calls it — the rendered
//! runners with their style, the semantic runtime with `None` — so the same
//! precedence holds whether or not a style package is present.
//!
//! The framework defaults are *not* a theme: they carry no widget theme and
//! no presentation decisions beyond the framework's baseline palette and
//! type scale. A `Style` may overwrite any of them, and the application
//! overwrites both.

mod avatar;
mod badge;
mod card;
mod chrome;
mod code;
mod dialog;
mod disclosure;
mod floating;
mod glass;
#[cfg(waterui_feature = "list")]
mod list;
#[doc(hidden)]
pub mod live;
mod look;
#[cfg(waterui_feature = "slider")]
pub use look::{
    DragMapping, Knob, SliderDrag, SliderLayout, SliderLook, SliderSpec, ValueIndicator,
};
#[cfg(waterui_feature = "menu")]
mod menu;
#[cfg(waterui_feature = "navigation")]
mod navigation;
mod pager;
mod picker;
mod progress;
mod resizable_split;
mod scroll_indicator;
#[cfg(waterui_feature = "picker")]
mod segmented;
mod sheet;
mod snackbar;
mod stepper;
#[cfg(waterui_feature = "table")]
mod table;
#[cfg(waterui_feature = "navigation")]
mod tabs;
mod text_field;
mod titlebar;
mod toggle;
mod tooltip;
mod widget;

pub use avatar::{AvatarLook, AvatarMetrics};
pub use badge::BadgeLook;
pub use card::{CardLayout, CardLook};
pub use cherenkov_record::MaterialRegistry;
#[doc(hidden)]
pub use chrome::path_commands_to_path;
pub use chrome::{
    Backdrop, Border, Chrome, ContentEffect, CornerShape, Corners, DragDeformation, Elevation,
    Fill, FocusIndicator, PressFeedback, Ripple, StateLayer, Surface, Wash,
};
pub use code::{CodeLook, CodeMetrics, default_code_look};
pub use dialog::{DialogActionsLayout, DialogLook, default_dialog_look};
pub use disclosure::{DisclosureLayout, DisclosureLook, DisclosureSpec};
pub use floating::{
    FloatingElevation, FloatingLook, FloatingOverride, FloatingScope, FloatingStyle,
};
pub use glass::GlassLook;
#[cfg(waterui_feature = "list")]
pub use list::{
    ListControls, ListGestures, ListLook, ListRowLayoutMetrics, ListSeparatorMode, ListSpec,
    ListStyleMetrics,
};
pub use look::{
    ButtonLook, ButtonSpec, Custom, Driven, DrivenSet, HitRegion, Inputs, Label, Motion, SpecTint,
    Transition, ValueMotion, smoothstep,
};
#[doc(hidden)]
pub use look::{
    Change, CustomPart, LayerRotation, LiveDriven, RealizedCustom, Retarget, windowed_keyframes,
};
#[cfg(waterui_feature = "menu")]
pub use menu::{MenuLayout, MenuLook, MenuPresentationMotion, MenuPresentationSample, MenuSpec};
#[cfg(waterui_feature = "navigation")]
pub use navigation::{
    BarSurface, NavigationBarLook, NavigationMetrics, NavigationMotion, NavigationSpec,
};
pub use pager::{PagerIndicatorLook, PagerIndicatorMetrics, default_pager_indicator_look};
pub use picker::{
    MenuPickerLayout, MenuPickerLook, PickerSpec, RadioGroupLook, RadioLayout, WheelPickerLayout,
    WheelPickerLook,
};
pub use progress::{
    IndicatorLayout, IndicatorLook, LinearLayout, LinearProgressLook, ProgressControl, ProgressSpec,
};
pub use resizable_split::{SplitDividerLook, default_split_divider_look};
pub use scroll_indicator::ScrollIndicatorLook;
#[cfg(waterui_feature = "picker")]
pub use segmented::{
    Segment, SegmentLabel, SegmentedDrag, SegmentedLayout, SegmentedLook, SegmentedSpec,
    SegmentedValue,
};
pub use sheet::{SheetLook, default_sheet_look};
pub use snackbar::SnackbarLook;
pub use stepper::{StepperLook, StepperSpec};
#[cfg(waterui_feature = "table")]
pub use table::TableLook;
#[cfg(waterui_feature = "navigation")]
pub use tabs::{
    TabBarWidth, TabItem, TabItemGeometry, TabItemLayout, TabsDrag, TabsLook, TabsMetrics,
    TabsSpec, TabsValue,
};
pub use text_field::{Caret, FloatingLabel, TextFieldLook, TextFieldSpec};
pub use titlebar::{ResolvedTitlebarLook, TitlebarButtons, TitlebarLook, TitlebarSpec};
#[cfg(waterui_feature = "toggle")]
pub use toggle::ToggleSpec;
pub use toggle::{CheckboxLook, SwitchDrag, SwitchLook, ToggleBackdrop, ToggleControl};
pub use tooltip::{TooltipLook, default_tooltip_look};
pub use widget::{
    BadgeMetrics, InputFieldMetrics, InteractionFocusBinding, InteractionMotion,
    ListDividerMetrics, ListMetrics, ListRowMetrics, ListSectionMetrics,
    ListTrailingControlMetrics, ModalInteraction, TableMetrics, TextCaretMotion, WidgetTheme,
};

use nami::signal::IntoSignal;
use waterui_controls::theme::{ColorSettings, FontSettings, Theme};
#[cfg(waterui_feature = "toggle")]
use waterui_controls::toggle::ToggleStyle;
use waterui_core::{Environment, plugin::Plugin};
use waterui_graphics::color::{
    ColorDerivation, ColorScheme, Srgb, SystemColorScheme, WorkingColor, install_color_derivation,
    install_color_scheme, installed_color_scheme, token,
};

/// The framework's baseline palette for one colour scheme, as encoded sRGB.
///
/// Not a theme: the opaque colour slots a bare application resolves when
/// neither a style package nor the application installs its own. The scrim
/// is the same in both schemes and is not part of it, nor is the disabled
/// foreground, which derives from the scheme's foreground.
struct Palette {
    background: u32,
    surface: u32,
    surface_variant: u32,
    border: u32,
    foreground: u32,
    muted_foreground: u32,
    tertiary_foreground: u32,
    accent: u32,
    accent_container: u32,
    accent_foreground: u32,
    tertiary: u32,
    tertiary_container: u32,
    selection_container: u32,
    selection_foreground: u32,
    unemphasized_selection: u32,
    error: u32,
    error_foreground: u32,
}

/// The disabled foreground is the scheme's foreground at this alpha, the
/// contrast Material gives disabled content (on-surface at 38%).
#[doc(hidden)]
pub const DISABLED_FOREGROUND_ALPHA: f32 = 0.38;

/// Dark content on light surfaces.
const LIGHT: Palette = Palette {
    background: 0xFF_FF_FF,
    surface: 0xFF_FF_FF,
    surface_variant: 0xF3_F4_F6,
    border: 0xD1_D5_DB,
    foreground: 0x11_18_27,
    muted_foreground: 0x4B_55_63,
    tertiary_foreground: 0x6B_72_80,
    accent: 0x25_63_EB,
    accent_container: 0xDB_EA_FE,
    accent_foreground: 0xFF_FF_FF,
    tertiary: 0x7C_3A_ED,
    tertiary_container: 0xED_E9_FE,
    selection_container: 0x25_63_EB,
    selection_foreground: 0xFF_FF_FF,
    unemphasized_selection: 0xD1_D5_DB,
    error: 0xDC_26_26,
    error_foreground: 0xFF_FF_FF,
};

/// Light content on dark surfaces, from the same neutral, blue, violet and
/// red ramps as [`LIGHT`]: the fills lighten so they keep their contrast
/// against the dark background, and the content drawn on them darkens.
const DARK: Palette = Palette {
    background: 0x11_18_27,
    surface: 0x1F_29_37,
    surface_variant: 0x37_41_51,
    border: 0x4B_55_63,
    foreground: 0xF9_FA_FB,
    muted_foreground: 0x9C_A3_AF,
    tertiary_foreground: 0x6B_72_80,
    accent: 0x60_A5_FA,
    accent_container: 0x1E_3A_8A,
    accent_foreground: 0x17_25_54,
    tertiary: 0xA7_8B_FA,
    tertiary_container: 0x4C_1D_95,
    selection_container: 0x60_A5_FA,
    selection_foreground: 0x17_25_54,
    unemphasized_selection: 0x4B_55_63,
    error: 0xF8_71_71,
    error_foreground: 0x45_0A_0A,
};

const fn palette(scheme: ColorScheme) -> &'static Palette {
    match scheme {
        ColorScheme::Light => &LIGHT,
        ColorScheme::Dark => &DARK,
    }
}

fn color(rgb: u32) -> WorkingColor {
    Srgb::from_u32(rgb).resolve()
}

/// Installs every palette slot as a derivation from the colour scheme: a
/// scheme change re-resolves exactly the views that read a slot, and a scheme
/// installed on a subtree re-derives the slots that subtree resolves.
fn install_default_colors(env: &mut Environment) {
    macro_rules! slots {
        ($( $slot:ident => $field:ident ),* $(,)?) => {
            $(
                install_color_derivation::<token::$slot>(
                    env,
                    ColorDerivation::new(|scheme| color(palette(scheme).$field)),
                );
            )*
        };
    }
    slots! {
        Background => background,
        Surface => surface,
        SurfaceVariant => surface_variant,
        Border => border,
        Foreground => foreground,
        MutedForeground => muted_foreground,
        TertiaryForeground => tertiary_foreground,
        Accent => accent,
        AccentContainer => accent_container,
        AccentForeground => accent_foreground,
        Tertiary => tertiary,
        TertiaryContainer => tertiary_container,
        SelectionContainer => selection_container,
        SelectionForeground => selection_foreground,
        UnemphasizedSelection => unemphasized_selection,
        Error => error,
        ErrorForeground => error_foreground,
    }
    install_color_derivation::<token::DisabledForeground>(
        env,
        ColorDerivation::new(|scheme| {
            color(palette(scheme).foreground).with_alpha(DISABLED_FOREGROUND_ALPHA)
        }),
    );
}

/// Writes `resolved` into `scheme`, only when it moved.
///
/// The host's appearance feeds reach the scheme binding through this seam —
/// `AppsUseLightTheme` / `WM_SETTINGCHANGE` on Windows, `NSApp` on macOS,
/// and the portal's `color-scheme` on Linux —
/// and a report repeating the held scheme writes nothing, so the token
/// slots never re-resolve for a report that moved nothing.
#[doc(hidden)]
pub fn sync_color_scheme(scheme: &nami::Binding<ColorScheme>, resolved: ColorScheme) {
    use nami::Signal as _;
    if scheme.snapshot() != resolved {
        scheme.set(resolved);
    }
}

/// Installs the platform's ambient [`SystemColorScheme`], the initial active
/// [`ColorScheme`], the framework baseline colour derivations, scrim, default
/// font scale, and default `ToggleStyle` into `env`.
///
/// Hosts that assemble the environment before invoking an external factory
/// (such as Android's `register_app`) install this baseline layer before the
/// style's `install_tokens` runs.
#[doc(hidden)]
pub fn install_baseline_tokens(env: &mut Environment, appearance: impl IntoSignal<ColorScheme>) {
    let appearance = appearance.into_computed();
    env.insert(SystemColorScheme::new(appearance.clone()));
    install_baseline_with_scheme(env, appearance);
}

fn install_baseline_with_scheme(env: &mut Environment, scheme: nami::Computed<ColorScheme>) {
    Theme::new()
        .color_scheme(scheme)
        // Scrim: black at 32% over the content beneath a modal layer, the
        // same in both schemes.
        .colors(ColorSettings::new().scrim(Srgb::BLACK.resolve().with_alpha(0.32)))
        .fonts(FontSettings::default_scale())
        .install(env);
    install_default_colors(env);
    #[cfg(waterui_feature = "toggle")]
    ToggleStyle::install_default(ToggleStyle::Switch, env);
}

/// Assembles the runtime environment in causal top-down precedence order
/// before invoking the application factory:
///
/// 1. `host_env` (platform signals and host services)
/// 2. [`SystemColorScheme`] = `appearance` + framework baseline derivations
///    (`ColorScheme`, 18 [`ColorDerivation`] slots, `Scrim`,
///    [`FontSettings::default_scale`], `ToggleStyle::Switch`)
/// 3. [`Style::install_tokens`](crate::Style::install_tokens) (when `style` is `Some`)
/// 4. `caller_env` overlays (re-deriving colour slots via
///    [`install_color_scheme`] when `caller_env` carried its own scheme)
///
/// `Theme::color_scheme(...)` and static styles never overwrite
/// [`SystemColorScheme`], so the live host appearance remains observable even
/// after the style or application overrides the active color scheme.
#[doc(hidden)]
pub fn assemble_app_environment(
    mut host_env: Environment,
    caller_env: &Environment,
    style: Option<&dyn crate::Style>,
    appearance: impl IntoSignal<ColorScheme>,
) -> Environment {
    let appearance = appearance.into_computed();
    let caller_scheme = installed_color_scheme(caller_env);
    host_env.insert(SystemColorScheme::new(appearance.clone()));
    let initial_scheme = caller_scheme.clone().unwrap_or(appearance);
    install_baseline_with_scheme(&mut host_env, initial_scheme);
    let caller_style = caller_env.get::<crate::RuntimeStyle>().cloned();
    if let Some(installed) = caller_style.as_ref() {
        installed.style().install_tokens(&mut host_env);
    } else if let Some(style) = style {
        style.install_tokens(&mut host_env);
    }
    let mut assembled = caller_env.layered_on(&host_env);
    if let Some(installed) = caller_style {
        assembled.insert(installed.mark_tokens_installed());
    }
    if let Some(scheme) = caller_scheme {
        install_color_scheme(&mut assembled, scheme);
    }
    assembled
}

/// Resolves the [`WidgetTheme`] a Hydrolysis runner mounts its renderers with:
/// the [`RuntimeStyle`](crate::RuntimeStyle) the application installed in `env`,
/// falling back to `fallback` when the application installed none. Either way
/// `env` carries the resolved style as its `RuntimeStyle` afterwards, so a
/// renderer mounted from it later — an offscreen session — draws with the
/// same style.
///
/// When the application inserted [`RuntimeStyle`](crate::RuntimeStyle) directly
/// via `Environment::insert` instead of `Environment::install`, its tokens are
/// installed here via [`Plugin::install`] while preserving [`SystemColorScheme`].
#[doc(hidden)]
pub fn resolve_runtime_style(
    env: &mut Environment,
    fallback: std::rc::Rc<dyn crate::Style>,
) -> std::rc::Rc<dyn WidgetTheme> {
    let Some(installed) = env.get::<crate::RuntimeStyle>().cloned() else {
        env.insert(
            crate::RuntimeStyle::from_rc(std::rc::Rc::clone(&fallback)).mark_tokens_installed(),
        );
        return fallback;
    };
    if !installed.tokens_installed() {
        installed.clone().install(env);
    }
    std::rc::Rc::<dyn crate::Style>::clone(installed.style())
}

/// Assembles the runtime environment's theme tokens in precedence order:
/// framework defaults < `Style::install_tokens` < caller `env` overlays
/// (water-rs/hydrolysis#203).
///
/// View-only runtimes (`HeadlessRuntime::new*`, `SemanticRuntime::new*`) and
/// test helpers call this directly; app runners call
/// [`assemble_app_environment`] before invoking `app(env)` and use `parts.env`
/// directly afterwards.
#[doc(hidden)]
pub fn install_theme_tokens(
    env: &mut Environment,
    style: Option<&dyn crate::Style>,
    appearance: impl IntoSignal<ColorScheme>,
) {
    *env = assemble_app_environment(Environment::new(), env, style, appearance);
}

/// Installs the framework default tokens underneath whatever `env` already
/// carries.
///
/// This is the `None`-style arm of `install_theme_tokens`. External test
/// harnesses (`waterui-testing`) call this; the runners go through
/// `install_theme_tokens`.
pub fn install_default_tokens(env: &mut Environment) {
    install_theme_tokens(env, None, ColorScheme::Light);
}

#[cfg(test)]
mod tests {
    use nami::{Signal as _, binding};
    use waterui_controls::theme::Theme;
    use waterui_core::Environment;
    use waterui_graphics::color::{
        ColorScheme, WorkingColor, installed_color_scheme, installed_color_signal,
        token::{Background, Foreground},
    };

    use super::{DARK, LIGHT, color, install_theme_tokens};

    fn bits(color: WorkingColor) -> [u32; 4] {
        color.components.map(f32::to_bits)
    }

    fn resolved<S: 'static>(env: &Environment) -> [u32; 4] {
        bits(
            installed_color_signal::<S>(env)
                .expect("the framework defaults install every colour slot")
                .snapshot(),
        )
    }

    /// The host's appearance is the installed scheme of an application that
    /// installs none, and the default tokens follow it in place.
    #[test]
    fn host_appearance_drives_the_default_tokens() {
        let appearance = binding(ColorScheme::Light);
        let mut env = Environment::new();
        install_theme_tokens(&mut env, None, appearance.clone());
        let scheme = installed_color_scheme(&env).expect("the scheme installs");
        assert_eq!(scheme.snapshot(), ColorScheme::Light);
        assert_eq!(resolved::<Background>(&env), bits(color(LIGHT.background)));
        assert_eq!(resolved::<Foreground>(&env), bits(color(LIGHT.foreground)));

        appearance.set(ColorScheme::Dark);
        assert_eq!(scheme.snapshot(), ColorScheme::Dark);
        assert_eq!(resolved::<Background>(&env), bits(color(DARK.background)));
        assert_eq!(resolved::<Foreground>(&env), bits(color(DARK.foreground)));
    }

    /// The tertiary, disabled and unemphasized-selection tokens have
    /// framework defaults that follow the scheme: the disabled foreground is
    /// the scheme's foreground at the disabled alpha.
    #[test]
    fn default_tokens_carry_the_tier_colors() {
        use waterui_graphics::color::token::{
            DisabledForeground, TertiaryForeground, UnemphasizedSelection,
        };

        let appearance = binding(ColorScheme::Light);
        let mut env = Environment::new();
        install_theme_tokens(&mut env, None, appearance.clone());
        assert_eq!(
            resolved::<TertiaryForeground>(&env),
            bits(color(LIGHT.tertiary_foreground))
        );
        assert_eq!(
            resolved::<UnemphasizedSelection>(&env),
            bits(color(LIGHT.unemphasized_selection))
        );
        assert_eq!(
            resolved::<DisabledForeground>(&env),
            bits(color(LIGHT.foreground).with_alpha(super::DISABLED_FOREGROUND_ALPHA))
        );

        appearance.set(ColorScheme::Dark);
        assert_eq!(
            resolved::<TertiaryForeground>(&env),
            bits(color(DARK.tertiary_foreground))
        );
        assert_eq!(
            resolved::<UnemphasizedSelection>(&env),
            bits(color(DARK.unemphasized_selection))
        );
        assert_eq!(
            resolved::<DisabledForeground>(&env),
            bits(color(DARK.foreground).with_alpha(super::DISABLED_FOREGROUND_ALPHA))
        );
    }

    /// An application that installs its own scheme overrides the host's
    /// appearance, and the default tokens resolve in the application's
    /// scheme rather than the platform's.
    #[test]
    fn application_scheme_outranks_host_appearance() {
        let appearance = binding(ColorScheme::Light);
        let mut env = Environment::new();
        env.install(Theme::new().color_scheme(ColorScheme::Dark));
        install_theme_tokens(&mut env, None, appearance.clone());
        assert_eq!(resolved::<Background>(&env), bits(color(DARK.background)));

        appearance.set(ColorScheme::Light);
        assert_eq!(
            installed_color_scheme(&env).map(|scheme| scheme.snapshot()),
            Some(ColorScheme::Dark)
        );
        assert_eq!(resolved::<Background>(&env), bits(color(DARK.background)));
    }
}
