//! The platform theme in the environment.
//!
//! The AppKit/UIKit appearance is the source of truth: the scheme the
//! application currently draws in, resolved per semantic slot into concrete
//! colors, and the platform's preferred text styles as concrete fonts.
//! Every font slot is a `Binding` behind a `Computed`, and every color slot
//! a derivation from the color scheme over one `Binding` per scheme, so a
//! platform change — the user toggling dark mode, or an accent or contrast
//! setting — lands as a precise per-slot update, and a scheme the app
//! installs on a subtree re-derives that subtree's colors.

use alloc::boxed::Box;
use alloc::vec::Vec;

use cocoa_ui::{ColorScheme, Retained};
use nami::{Binding, SignalExt};
#[cfg(target_os = "macos")]
use nami::{Signal, SignalIdentity};
use waterui_backend_core::Environment;
use waterui_controls::theme::{self, color};
use waterui_graphics::color::{
    WorkingColor, srgb_to_linear,
    working::{self},
};
use waterui_text::font::{self, FontWeight, ResolvedFont};

/// One font slot: the platform text style it follows and the setter that
/// writes a resolved [`cocoa_ui::system_font::FontMetrics`] into its
/// signal.
struct FontSlot {
    style: cocoa_ui::system_font::TextStyle,
    apply: Box<dyn Fn(cocoa_ui::system_font::FontMetrics)>,
}

/// The signals the platform theme is fed through. Keep the returned value
/// alive; every slot's `Computed` also holds its `Binding`, so nothing but
/// [`refresh`] needs to reach it.
pub struct ThemeSignals {
    scheme: Binding<waterui_graphics::color::ColorScheme>,
    /// Each color slot's refresh: re-reads the platform color in both
    /// schemes into the slot's per-scheme signals.
    colors: Vec<Box<dyn Fn()>>,
    fonts: Vec<FontSlot>,
}

impl core::fmt::Debug for ThemeSignals {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ThemeSignals")
            .field("colors", &self.colors.len())
            .field("fonts", &self.fonts.len())
            .finish_non_exhaustive()
    }
}

/// The theme slots that stand for `AppKit`'s dynamic system label colors,
/// keyed by the identity of the signal this backend installed for each.
///
/// A resolved color no longer says where it came from, but the signal that
/// produced it does: a theme token resolves to the very signal installed in
/// its slot, and `.foreground(token)` re-installs that same signal, while an
/// app color, a theme the app installs, or a color derived from a token
/// (`with_opacity`, `lighten`, ...) is a different signal. The text leaf
/// draws a run whose color signal is one of these as the matching dynamic
/// `NSColor`, which `AppKit` renders vibrant inside an
/// `NSVisualEffectView`; every other run draws its resolved value.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy)]
pub struct SystemLabelSlots {
    slots: [(SignalIdentity, cocoa_ui::appkit::colors::AppColor); 4],
}

#[cfg(target_os = "macos")]
impl SystemLabelSlots {
    /// Reads the identities of the `Foreground`, `MutedForeground`,
    /// `TertiaryForeground` and `DisabledForeground` signals installed in
    /// `env`: [`install`]'s, or a test harness's.
    pub(crate) fn installed(env: &Environment) -> Self {
        use cocoa_ui::appkit::colors::AppColor;
        fn identity<S: 'static>(env: &Environment) -> SignalIdentity {
            theme::installed_color_signal::<S>(env)
                .expect("the slot is installed before its identity is read")
                .identity()
                .expect("a theme slot derives from bindings, so it has an identity")
        }
        Self {
            slots: [
                (identity::<color::Foreground>(env), AppColor::Label),
                (
                    identity::<color::MutedForeground>(env),
                    AppColor::SecondaryLabel,
                ),
                (
                    identity::<color::TertiaryForeground>(env),
                    AppColor::TertiaryLabel,
                ),
                (
                    identity::<color::DisabledForeground>(env),
                    AppColor::DisabledControlText,
                ),
            ],
        }
    }

    /// The slots as text inside Liquid Glass draws them: the default
    /// foreground stands for the opaque `NSColor.textColor` rather than
    /// `labelColor`.
    ///
    /// In the light appearance `NSGlassEffectView` gives its content view the
    /// vibrant-light appearance, where `labelColor` is black at 0.698 alpha
    /// and draws plus-darker, so glass text loses almost a third of its ink.
    /// `SwiftUI` draws `.primary` text inside `glassEffect` at full strength: its
    /// `liquid_glass` reference capture reaches pure black at every glyph
    /// stem. `textColor` is the system's opaque primary text color in every
    /// appearance. The other slots keep their system colors.
    #[must_use]
    pub const fn in_glass(self) -> Self {
        let [(foreground, _), muted, tertiary, disabled] = self.slots;
        Self {
            slots: [
                (foreground, cocoa_ui::appkit::colors::AppColor::Text),
                muted,
                tertiary,
                disabled,
            ],
        }
    }

    /// The system label color `signal` stands for: `Some` only when it is
    /// one of this backend's own label slots.
    pub fn system_color(&self, signal: &impl Signal) -> Option<cocoa_ui::appkit::colors::AppColor> {
        let identity = signal.identity()?;
        self.slots
            .iter()
            .find_map(|&(slot, color)| (slot == identity).then_some(color))
    }
}

/// A `WorkingColor` as the platform's extended linear Display-P3 color
/// object.
#[cfg(target_os = "ios")]
#[must_use]
pub fn platform_color(color: &WorkingColor) -> Retained<cocoa_ui::objc2_ui_kit::UIColor> {
    let [red, green, blue, alpha] = color.components;
    cocoa_ui::uikit::colors::extended_linear_display_p3(
        f64::from(red),
        f64::from(green),
        f64::from(blue),
        f64::from(alpha),
    )
}

/// A `WorkingColor` as the platform's extended linear Display-P3 color
/// object, with HDR headroom applied as a content-headroom multiplier — the
/// `AppKit` variant.
#[cfg(target_os = "macos")]
#[must_use]
pub fn platform_color(color: &WorkingColor) -> Retained<cocoa_ui::objc2_app_kit::NSColor> {
    let [red, green, blue, alpha] = color.components;
    cocoa_ui::appkit::colors::extended_linear_display_p3(
        f64::from(red),
        f64::from(green),
        f64::from(blue),
        f64::from(alpha),
    )
}

/// The `NSColor` a theme color signal draws as: the dynamic system label
/// color it stands for when it is one of the backend's label slots — which
/// resolves against the drawing view's own appearance — and its current
/// value otherwise.
///
/// An `env` with no Apple theme installed is a contract violation: a debug
/// build panics, a release build reports it and draws the signal's current
/// value.
#[cfg(all(
    target_os = "macos",
    any(test, feature = "calendar", feature = "multi_date_picker")
))]
#[must_use]
pub fn token_color(
    env: &Environment,
    signal: &impl Signal<Output = WorkingColor>,
) -> Retained<cocoa_ui::objc2_app_kit::NSColor> {
    let Some(slots) = env.get::<SystemLabelSlots>() else {
        waterui_core::contract_violation!(
            "the environment has no Apple theme installed, so no label slot is known; \
             the color's current value is drawn"
        );
        return platform_color(&signal.snapshot());
    };
    slots.system_color(signal).map_or_else(
        || platform_color(&signal.snapshot()),
        cocoa_ui::appkit::colors::dynamic,
    )
}

/// Installs and observes the theme owned by a mounted `UIKit` controller.
#[cfg(target_os = "ios")]
pub fn install_controller(
    env: &mut Environment,
    controller: &cocoa_ui::uikit::ViewController,
    keepalive: &mut crate::contract::KeepAlive,
) {
    let theme = alloc::rc::Rc::new(install(env, controller.color_scheme()));
    let observed = theme.clone();
    keepalive.keep(controller.observe_color_scheme(move |scheme| refresh(&observed, scheme)));
    keepalive.keep(theme);
}

/// Installs the color-scheme signal and every color and font slot, reading
/// the platform's current appearance. The app feeds [`refresh`] each time
/// the platform appearance changes.
pub fn install(env: &mut Environment, scheme: ColorScheme) -> ThemeSignals {
    let scheme_binding = nami::binding(color_scheme(scheme));
    let scheme_computed = scheme_binding.computed();
    env.insert(theme::SystemColorScheme::new(scheme_computed.clone()));
    theme::install_color_scheme(env, scheme_computed);

    let mut signals = ThemeSignals {
        scheme: scheme_binding,
        colors: Vec::new(),
        fonts: Vec::new(),
    };

    // The slot table the Swift ThemeBridge published: each semantic slot
    // reads a concrete platform color in the current scheme.
    macro_rules! colors {
        ($( $slot:ident => $resolver:expr ),* $(,)?) => {
            $( signals.install_color::<color::$slot>(env, $resolver); )*
        };
    }
    #[cfg(target_os = "macos")]
    {
        use cocoa_ui::appkit::colors::{self as colors, AppColor as P};
        colors! {
            Background => |s| colors::resolve(P::WindowBackground, s),
            Surface => |s| colors::resolve(P::ControlBackground, s),
            SurfaceVariant => |s| colors::resolve(P::TertiarySystemFill, s),
            Border => |s| colors::resolve(P::Separator, s),
            Foreground => |s| colors::resolve(P::Label, s),
            MutedForeground => |s| colors::resolve(P::SecondaryLabel, s),
            TertiaryForeground => |s| colors::resolve(P::TertiaryLabel, s),
            // What AppKit draws a disabled control's title in.
            DisabledForeground => |s| colors::resolve(P::DisabledControlText, s),
            Accent => |s| colors::resolve(P::ControlAccent, s),
            // The semantic "text on accent" color: flips to black under accent
            // colors and contrast settings where a constant white would fail.
            AccentForeground => |s| colors::resolve(P::AlternateSelectedControlText, s),
            AccentContainer => |s| colors::resolve(P::ControlAccent, s)
                .map(|c| c.with_alpha(0.16)),
            Tertiary => |s| colors::resolve(P::SystemPurple, s),
            TertiaryContainer => |s| colors::resolve(P::SystemPurple, s)
                .map(|c| c.with_alpha(0.16)),
            // AppKit's own emphasized selection fill, the color a focused table
            // paints behind a selected row.
            SelectionContainer => |s| colors::resolve(P::SelectedContentBackground, s),
            SelectionForeground => |s| colors::resolve(P::AlternateSelectedControlText, s),
            // The fill AppKit paints behind a selected row of a control that
            // is not the first responder.
            UnemphasizedSelection => |s| colors::resolve(P::UnemphasizedSelectedContentBackground, s),
            // White on systemRed is what AppKit draws for destructive fills.
            Error => |s| colors::resolve(P::SystemRed, s),
            ErrorForeground => |s| colors::resolve(P::White, s),
        }
    }
    #[cfg(target_os = "ios")]
    {
        use cocoa_ui::uikit::colors::{self as colors, UiColor as P};
        colors! {
            Background => |s| Some(colors::resolve(P::SystemBackground, s)),
            Surface => |s| Some(colors::resolve(P::SecondarySystemBackground, s)),
            // `tertiarySystemBackground` is pure white in light mode —
            // identical to the Background slot — so an "alternate surface"
            // filled with it is invisible. The system fill is the color
            // intended for input fields and shape fills.
            SurfaceVariant => |s| Some(colors::resolve(P::TertiarySystemFill, s)),
            Border => |s| Some(colors::resolve(P::Separator, s)),
            Foreground => |s| Some(colors::resolve(P::Label, s)),
            MutedForeground => |s| Some(colors::resolve(P::SecondaryLabel, s)),
            TertiaryForeground => |s| Some(colors::resolve(P::TertiaryLabel, s)),
            // UIKit draws disabled text in the tertiary label color too.
            DisabledForeground => |s| Some(colors::resolve(P::TertiaryLabel, s)),
            Accent => |s| Some(colors::resolve(P::Accent, s)),
            AccentForeground => |s| Some(colors::resolve(P::White, s)),
            AccentContainer => |s| Some(colors::resolve(P::Accent, s).with_alpha(0.16)),
            Tertiary => |s| Some(colors::resolve(P::SystemPurple, s)),
            TertiaryContainer => |s| Some(colors::resolve(P::SystemPurple, s)
                .with_alpha(0.16)),
            // The selection fill is the app's accent, and its content is drawn
            // in the same on-accent color the accent pair uses.
            SelectionContainer => |s| Some(colors::resolve(P::Accent, s)),
            SelectionForeground => |s| Some(colors::resolve(P::White, s)),
            // UIKit has no focus state; the gray it paints behind a selected
            // table row is the unemphasized fill.
            UnemphasizedSelection => |s| Some(colors::resolve(P::SystemGray4, s)),
            // White on systemRed is what UIKit draws for destructive fills.
            Error => |s| Some(colors::resolve(P::SystemRed, s)),
            ErrorForeground => |s| Some(colors::resolve(P::White, s)),
        }
    }

    #[cfg(target_os = "macos")]
    env.insert(SystemLabelSlots::installed(env));

    macro_rules! fonts {
        ($( $slot:ident => $style:ident ),* $(,)?) => {
            $( signals.install_font::<font::$slot>(
                env,
                cocoa_ui::system_font::TextStyle::$style,
            ); )*
        };
    }
    fonts! {
        Body => Body,
        Title => Title1,
        Headline => Headline,
        Subheadline => Subheadline,
        Caption => Caption1,
        Footnote => Footnote,
    }

    refresh(&signals, scheme);
    signals
}

/// Re-reads the platform's colors in both schemes and its fonts, and sets
/// the scheme signal to `scheme`.
/// Call it from each surface whose platform reports an appearance change.
pub fn refresh(signals: &ThemeSignals, scheme: ColorScheme) {
    refresh_colors(signals, scheme);
    for slot in &signals.fonts {
        (slot.apply)(cocoa_ui::system_font::preferred_font(slot.style));
    }
}

/// Feeds a host-supplied snapshot: colors for `scheme` and the six resolved
/// font metrics in `HOST_FONT_STYLES` order — no ambient platform font is
/// read a second time and no content-size multiplier is applied.
pub fn refresh_host(
    signals: &ThemeSignals,
    scheme: ColorScheme,
    metrics: &[cocoa_ui::system_font::FontMetrics; 6],
) {
    refresh_colors(signals, scheme);
    for (slot, metrics) in signals.fonts.iter().zip(metrics.iter()) {
        (slot.apply)(*metrics);
    }
}

/// Every color slot in both schemes, then the scheme signal for `scheme` —
/// shared by the ambient and host-driven refreshes.
fn refresh_colors(signals: &ThemeSignals, scheme: ColorScheme) {
    // The per-scheme colors land first, so a scheme change notifies the
    // slots once, with the colors already current.
    for refresh in &signals.colors {
        refresh();
    }
    signals.scheme.set(color_scheme(scheme));
}

impl ThemeSignals {
    /// Installs slot `S` as the platform color `resolver` reads in each
    /// scheme, so a scheme the app installs on a subtree re-derives the slot
    /// there.
    fn install_color<S: theme::ColorSlot>(
        &mut self,
        env: &mut Environment,
        resolver: impl Fn(ColorScheme) -> Option<cocoa_ui::Rgba> + 'static,
    ) {
        let unresolved = working::from_linear_srgb([0.0, 0.0, 0.0], 1.0);
        let light = nami::binding(unresolved);
        let dark = nami::binding(unresolved);
        theme::install_color_derivation::<S>(
            env,
            theme::ColorDerivation::per_scheme(light.clone(), dark.clone()),
        );
        self.colors.push(Box::new(move || {
            for (scheme, binding) in [(ColorScheme::Light, &light), (ColorScheme::Dark, &dark)] {
                if let Some(rgba) = resolver(scheme) {
                    binding.set(into_working(rgba));
                }
            }
        }));
    }

    fn install_font<F: 'static>(
        &mut self,
        env: &mut Environment,
        style: cocoa_ui::system_font::TextStyle,
    ) {
        let binding = nami::binding(ResolvedFont::new(0.0, FontWeight::Normal));
        theme::install_font_signal::<F>(env, binding.computed());
        self.fonts.push(FontSlot {
            style,
            apply: Box::new(move |metrics| {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "platform metrics are f64; ResolvedFont is f32"
                )]
                let font = ResolvedFont::new(metrics.size as f32, font_weight(metrics.weight))
                    .with_bold_weight(font_weight(metrics.bold_weight))
                    .with_typography_metrics(metrics.line_height as f32, 0.0);
                binding.set(font);
            }),
        });
    }
}

/// The waterui color scheme a platform scheme projects to.
const fn color_scheme(scheme: ColorScheme) -> waterui_graphics::color::ColorScheme {
    match scheme {
        ColorScheme::Light => waterui_graphics::color::ColorScheme::Light,
        ColorScheme::Dark => waterui_graphics::color::ColorScheme::Dark,
    }
}

/// A resolved platform color becomes the wire `WorkingColor`: the platform's
/// sRGB channels are decoded and converted into linear Display-P3, with alpha
/// carried straight.
#[expect(
    clippy::cast_possible_truncation,
    reason = "platform color components are f64; WorkingColor is f32"
)]
fn into_working(rgba: cocoa_ui::Rgba) -> WorkingColor {
    working::from_linear_srgb(
        [
            srgb_to_linear(rgba.red as f32),
            srgb_to_linear(rgba.green as f32),
            srgb_to_linear(rgba.blue as f32),
        ],
        rgba.alpha as f32,
    )
}

/// The semantic weight a platform font's numeric weight expresses.
///
/// Platform weight constants are float32-rounded — semibold reads as
/// `0.30000001192092896` — so closed-interval bucketing on the decimal points
/// misclassifies every named weight that lands an epsilon above its boundary.
/// Snap to the nearest canonical weight instead.
fn font_weight(weight: f64) -> FontWeight {
    const CANONICAL: &[(f64, FontWeight)] = &[
        (-0.800_000_011_920_929, FontWeight::UltraLight),
        (-0.600_000_023_841_858, FontWeight::Thin),
        (-0.400_000_005_960_464_5, FontWeight::Light),
        (0.0, FontWeight::Normal),
        (0.230_000_004_172_325_1, FontWeight::Medium),
        (0.300_000_011_920_929, FontWeight::SemiBold),
        (0.400_000_005_960_464_5, FontWeight::Bold),
        (0.560_000_002_384_185_8, FontWeight::UltraBold),
        (0.620_000_004_768_371_6, FontWeight::Black),
    ];
    CANONICAL
        .iter()
        .min_by(|(a, _), (b, _)| {
            (a - weight)
                .abs()
                .partial_cmp(&(b - weight).abs())
                .unwrap_or(core::cmp::Ordering::Equal)
        })
        .map_or(FontWeight::Normal, |(_, weight)| *weight)
}

#[cfg(test)]
// The resolved values are exact constants the conversion table produces.
#[allow(clippy::float_cmp)]
mod tests {
    use cocoa_ui::Rgba;
    use waterui_graphics::color::ColorScheme as WuiColorScheme;

    use super::{color_scheme, font_weight, into_working};
    use waterui_text::font::FontWeight;

    /// Every canonical platform weight snaps to its named weight, including
    /// the float32-rounded constants `AppKit`/`UIKit` publish.
    #[test]
    fn font_weight_snaps_the_canonical_platform_weights() {
        let table: [(f64, FontWeight); 9] = [
            (-0.800_000_011_920_929, FontWeight::UltraLight),
            (-0.600_000_023_841_858, FontWeight::Thin),
            (-0.400_000_005_960_464_5, FontWeight::Light),
            (0.0, FontWeight::Normal),
            (0.230_000_004_172_325_1, FontWeight::Medium),
            (0.300_000_011_920_929, FontWeight::SemiBold),
            (0.400_000_005_960_464_5, FontWeight::Bold),
            (0.560_000_002_384_185_8, FontWeight::UltraBold),
            (0.620_000_004_768_371_6, FontWeight::Black),
        ];
        for (weight, expected) in table {
            assert_eq!(font_weight(weight), expected, "weight {weight}");
        }
    }

    /// Between two canonical weights the nearer one wins; the midpoint is a
    /// coin toss and a float64 system font reports a plain value like 0.28.
    #[test]
    fn font_weight_picks_the_nearer_canonical_neighbour() {
        assert_eq!(font_weight(0.20), FontWeight::Medium);
        assert_eq!(font_weight(0.28), FontWeight::SemiBold);
        assert_eq!(font_weight(0.37), FontWeight::Bold);
        // In-betweens must still answer a weight, never panic.
        for weight in [-1.0, -0.5, -0.2, 0.1, 0.45, 0.6, 1.0] {
            let _ = font_weight(weight);
        }
    }

    /// Out-of-range values clamp to the table's extremes, not `Normal`.
    #[test]
    fn font_weight_clamps_outside_the_table() {
        assert_eq!(font_weight(-2.0), FontWeight::UltraLight);
        assert_eq!(font_weight(5.0), FontWeight::Black);
    }

    /// An environment without the Apple theme draws the signal's value.
    #[cfg(target_os = "macos")]
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "no Apple theme installed"))]
    fn token_color_without_a_theme_draws_the_current_value() {
        let color = nami::Computed::constant(into_working(Rgba::new(1.0, 0.0, 0.0, 1.0)));
        let _ = super::token_color(&waterui_backend_core::Environment::new(), &color);
    }

    #[test]
    fn color_scheme_maps_light_and_dark() {
        assert_eq!(
            color_scheme(cocoa_ui::ColorScheme::Light),
            WuiColorScheme::Light
        );
        assert_eq!(
            color_scheme(cocoa_ui::ColorScheme::Dark),
            WuiColorScheme::Dark
        );
    }

    /// The wire `WorkingColor` keeps the alpha straight; components are
    /// the platform's sRGB channels through the transfer function,
    /// narrowed to f32.
    #[test]
    fn into_working_carries_alpha_straight() {
        let working = into_working(Rgba::new(0.25, 0.5, 0.75, 0.4));
        assert_eq!(working.components[3], 0.4_f32);
        assert!(working.components[3] < 1.0);
        let opaque = into_working(Rgba::new(1.0, 0.0, 0.0, 1.0));
        assert_eq!(opaque.components[3], 1.0);
    }
}
