//! # Color Module
//!
//! This module provides types for working with colors in different color spaces.
//! It supports sRGB, Display P3, and OKLCH color spaces, with utilities for
//! conversion and manipulation of color values.
//!
//! The OKLCH color space is perceptually uniform and is therefore recommended
//! for most user interface work. By expressing colors in OKLCH you can adjust
//! lightness, chroma, and hue independently while maintaining predictable
//! contrast relationships across themes.
//!
//! The primary type is `Color`, which can represent colors in sRGB, Display P3,
//! or OKLCH color spaces, with conversion methods from various tuple formats.

mod oklch;
pub use oklch::Oklch;
mod slot;
pub use slot::{
    ColorDerivation, ColorSlot, SystemColorScheme, Tint, current_color_scheme,
    install_color_derivation, install_color_scheme, install_color_signal, installed_color_scheme,
    installed_color_signal, installed_system_color_scheme, resolve_tint, system_color_scheme,
};
pub mod token;
pub mod working;
pub use cherenkov_record::WorkingColor;
mod p3;
pub use p3::P3;
mod srgb;
use core::{
    fmt::{self, Debug, Display},
    ops::{Deref, DerefMut},
};
use pastey::paste;
pub use srgb::{BLACK, Srgb, WHITE};

use nami::{Computed, Signal, SignalExt, impl_constant, signal::IntoSignal};

pub use waterui_animation::Angle;
use waterui_core::{
    Environment, View, contract_violation,
    resolve::{self, AnyResolvable, Resolvable},
};
use waterui_signal::{IntoSignalF32, flatten_signal};

/// A color value that can be resolved in different color spaces.
///
/// This is the main color type that wraps a resolvable color value.
/// Colors can be created from sRGB, P3, OKLCH, or custom color spaces.
///
/// # Layout Behavior
///
/// Color is a **greedy view** that expands to fill all available space in both
/// directions. Use `.frame()` to constrain its size, or use it as a background.
///
/// # Examples
///
/// ```rust
/// use waterui_color::Color;
///
/// // A named colour in the working space.
/// let blue = Color::blue();
///
/// // Space-aware constructors.
/// let brand = Color::srgb_hex("#0057FF");
/// let accent = Color::oklch(0.7, 0.15, 250.0);
///
/// // Modifiers resolve in the working space.
/// let translucent = blue.with_opacity(0.5).lighten(0.1);
/// ```
//
// ═══════════════════════════════════════════════════════════════════════════
// INTERNAL: Layout Contract for Backend Implementers
// ═══════════════════════════════════════════════════════════════════════════
//

// With constraints: Returns the full proposal size
// Without constraints: Returns a small fallback (e.g., 10pt × 10pt)
//
// ═══════════════════════════════════════════════════════════════════════════
//
#[derive(Debug, Clone)]
pub struct Color(AnyResolvable<WorkingColor>);

impl Default for Color {
    fn default() -> Self {
        Self::srgb(0, 0, 0)
    }
}

/// A colour already in the working space: resolves to itself.
#[derive(Debug, Clone, Copy)]
pub struct Working(pub WorkingColor);

impl_constant!(Working);

impl Resolvable for Working {
    type Resolved = WorkingColor;

    fn resolve(&self, _env: &Environment) -> impl Signal<Output = Self::Resolved> {
        self.0
    }
}

impl<T: Resolvable<Resolved = WorkingColor> + 'static> From<T> for Color {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl Color {
    /// Wraps a reactive signal of colors as a [`Color`].
    ///
    /// Prefer passing signals directly to colour-taking modifiers; this constructor
    /// exists for modifiers and components that accept `impl IntoSignal<Color>`
    /// and store a [`Color`].
    #[must_use]
    pub fn from_signal(source: impl IntoSignal<Self>) -> Self {
        #[derive(Debug, Clone)]
        struct ReactiveColor(Computed<Color>);

        impl Resolvable for ReactiveColor {
            type Resolved = WorkingColor;

            fn resolve(&self, env: &Environment) -> impl Signal<Output = Self::Resolved> {
                let env = env.clone();
                flatten_signal(self.0.clone().map(move |color| color.resolve(&env)))
            }
        }

        fn snapshot_if_constant<Sig: Signal<Output = Color>>(signal: &Sig) -> Option<Color> {
            (core::any::TypeId::of::<Sig::Guard>() == core::any::TypeId::of::<()>())
                .then(|| signal.snapshot())
        }

        let signal = source.into_signal();
        // Guardless signals (`Constant`, `Color`, theme tokens via `impl_constant!`,
        // and `Map` over them) cannot notify: unwrap directly so inner resolvables keep
        // their `SignalIdentity` (e.g. AppKit label slots). Combinators whose `identity()`
        // is `None` (like `Zip` with a constant) still have non-`()` guards and stay reactive.
        if let Some(constant) = snapshot_if_constant(&signal) {
            return constant;
        }
        Self::new(ReactiveColor(signal.computed()))
    }
}

/// Represents a color with an opacity/alpha value applied.
///
/// This wrapper type allows applying a specific opacity to any color type.
#[derive(Debug, Clone)]
pub struct WithOpacity<T> {
    color: T,
    opacity: f32,
}

impl<T> View for WithOpacity<T>
where
    T: Resolvable<Resolved = WorkingColor> + 'static,
{
    fn body(self, _env: &Environment) -> impl View {
        Color::new(self)
    }
}

impl<T> WithOpacity<T> {
    /// Creates a new color with the specified opacity applied.
    ///
    /// # Arguments
    /// * `color` - The base color
    /// * `opacity` - Static or reactive opacity (0.0 = transparent, 1.0 = opaque)
    #[must_use]
    pub const fn new(color: T, opacity: f32) -> Self {
        Self { color, opacity }
    }
}

// Constant `Signal` so a `WithOpacity<...>` color literal can flow through
// the reactive builder surface (e.g. `ParticleSystem::color(...)` taking
// `impl IntoSignal<Color>`). The static color is its own current value;
// `IntoSignal` then bridges `Color: From<WithOpacity<T>>` to satisfy the
// blanket `impl<C: Signal, Output: From<C::Output>> IntoSignal<Output> for C`.
impl<T: Clone + 'static> Signal for WithOpacity<T> {
    type Output = Self;
    type Guard = ();

    fn snapshot(&self) -> Self::Output {
        self.clone()
    }

    fn watch(&self, _watcher: impl Fn(nami::watcher::Context<Self::Output>) + 'static) {}
}

impl<T> Resolvable for WithOpacity<T>
where
    T: Resolvable<Resolved = WorkingColor> + 'static,
{
    type Resolved = WorkingColor;
    fn resolve(&self, env: &Environment) -> impl Signal<Output = Self::Resolved> {
        let opacity = self.opacity;
        self.color
            .resolve(env)
            .map(move |resolved| resolved.with_alpha(opacity))
    }
}

impl<T> Deref for WithOpacity<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.color
    }
}

impl<T> DerefMut for WithOpacity<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.color
    }
}

/// Errors that can occur when parsing hexadecimal color strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HexColorError {
    /// The provided string does not have the expected 6 hexadecimal digits.
    InvalidLength,
    /// A non-hexadecimal character was encountered at the provided index.
    InvalidDigit(usize),
}

impl Display for HexColorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength => f.write_str("expected exactly 6 hexadecimal digits"),
            Self::InvalidDigit(index) => {
                write!(f, "invalid hexadecimal digit at byte index {index}")
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, PartialOrd, Hash, Eq, Ord)]
#[non_exhaustive]
/// Represents the supported color spaces for color representation.
pub enum Colorspace {
    /// Standard RGB color space (sRGB) with values typically in the range 0-255.
    #[default]
    Srgb,
    /// Display P3 color space with extended color gamut, using floating-point values 0.0-1.0.
    P3,
    /// Perceptually uniform OKLCH color space (recommended for UI work).
    Oklch,
}

impl_constant!(Color);

#[derive(Debug, Clone)]
struct ReactiveOpacity {
    color: Color,
    opacity: Computed<f32>,
}

impl Resolvable for ReactiveOpacity {
    type Resolved = WorkingColor;

    fn resolve(&self, env: &Environment) -> impl Signal<Output = Self::Resolved> {
        self.color
            .resolve(env)
            .zip(&self.opacity)
            .map(|(color, opacity)| color.with_alpha(opacity))
    }
}

impl Color {
    /// Creates a new color from a custom resolvable color value.
    ///
    /// # Arguments
    /// * `custom` - A resolvable color implementation
    pub fn new(custom: impl Resolvable<Resolved = WorkingColor> + 'static) -> Self {
        Self(AnyResolvable::new(custom))
    }

    fn map_resolved(self, func: impl Fn(WorkingColor) -> WorkingColor + Clone + 'static) -> Self {
        Self::new(resolve::Map::new(self.0, func))
    }

    fn map_oklch(self, func: impl Fn(Oklch) -> Oklch + Clone + 'static) -> Self {
        self.map_resolved(move |resolved| {
            let base = working::to_oklch(resolved);
            let mut mapped = func(base);

            if !mapped.lightness.is_finite() {
                mapped.lightness = base.lightness;
            }
            mapped.lightness = clamp_unit(mapped.lightness);

            if !mapped.chroma.is_finite() {
                mapped.chroma = base.chroma;
            }
            mapped.chroma = clamp_non_negative(mapped.chroma);

            if !mapped.hue.is_finite() {
                mapped.hue = base.hue;
            }
            mapped.hue = normalize_hue(mapped.hue);

            working::from_oklch(mapped, resolved.components[3])
        })
    }

    fn adjust_lightness(self, delta: f32) -> Self {
        self.map_oklch(move |mut color| {
            color.lightness = clamp_unit(color.lightness + delta);
            color
        })
    }

    fn adjust_chroma(self, scale: f32) -> Self {
        self.map_oklch(move |mut color| {
            let factor = scale.max(0.0);
            color.chroma = clamp_non_negative(color.chroma * factor);
            color
        })
    }

    /// Creates an sRGB color from 8-bit color components.
    ///
    /// # Arguments
    /// * `red` - Red component (0-255)
    /// * `green` - Green component (0-255)
    /// * `blue` - Blue component (0-255)
    #[must_use]
    pub fn srgb(red: u8, green: u8, blue: u8) -> Self {
        Self::new(Srgb::new(
            f32::from(red) / 255.0,
            f32::from(green) / 255.0,
            f32::from(blue) / 255.0,
        ))
    }

    /// Creates an sRGB color from floating-point color components.
    ///
    /// # Arguments
    /// * `red` - Red component (0.0 to 1.0)
    /// * `green` - Green component (0.0 to 1.0)
    /// * `blue` - Blue component (0.0 to 1.0)
    #[must_use]
    pub fn srgb_f32(red: f32, green: f32, blue: f32) -> Self {
        Self::new(Srgb::new(red, green, blue))
    }

    /// Creates a P3 color from floating-point color components.
    ///
    /// # Arguments
    /// * `red` - Red component (0.0 to 1.0)
    /// * `green` - Green component (0.0 to 1.0)
    /// * `blue` - Blue component (0.0 to 1.0)
    #[must_use]
    pub fn p3(red: f32, green: f32, blue: f32) -> Self {
        Self::new(P3::new(red, green, blue))
    }

    /// Creates an OKLCH color from perceptual lightness, chroma, and hue values.
    ///
    /// OKLCH is recommended for authoring UI colors due to its perceptual
    /// uniformity.
    #[must_use]
    pub fn oklch(lightness: f32, chroma: f32, hue: f32) -> Self {
        Self::new(Oklch::new(lightness, chroma, hue))
    }

    /// Creates an sRGB color from a hexadecimal color string.
    ///
    /// A string that does not contain exactly six hexadecimal digits is a
    /// contract violation: the color is opaque black. Use
    /// [`try_srgb_hex`](Self::try_srgb_hex) for text that is not a literal.
    #[must_use]
    pub fn srgb_hex(hex: &str) -> Self {
        Srgb::try_from_hex(hex).map_or_else(
            |error| {
                contract_violation!("invalid hex color {hex:?}: {error}; opaque black is used");
                Self::new(Srgb::new_u8(0, 0, 0))
            },
            Self::new,
        )
    }

    /// Tries to create an sRGB color from a hexadecimal color string.
    ///
    /// # Errors
    ///
    /// Returns [`HexColorError`] if the provided string is not a valid six-digit
    /// hexadecimal color.
    pub fn try_srgb_hex(hex: &str) -> Result<Self, HexColorError> {
        Srgb::try_from_hex(hex).map(Self::new)
    }

    /// Creates an sRGB color from a packed 0xRRGGBB value.
    #[must_use]
    pub fn srgb_u32(rgb: u32) -> Self {
        Self::new(Srgb::from_u32(rgb))
    }

    /// Returns a fully transparent color.
    #[must_use]
    pub fn transparent() -> Self {
        Self::srgb(0, 0, 0).with_opacity(0.0)
    }

    /// Creates a new color with the specified opacity applied.
    ///
    /// # Arguments
    /// * `opacity` - Opacity value (0.0 = transparent, 1.0 = opaque)
    #[must_use]
    pub fn with_opacity(self, opacity: impl IntoSignalF32) -> Self {
        Self::new(ReactiveOpacity {
            color: self,
            opacity: opacity.into_signal_f32().map(clamp_unit).computed(),
        })
    }

    /// Creates a new color with extended headroom for HDR content.
    ///
    /// # Arguments
    /// * `headroom` - Additional headroom value for extended range
    #[must_use]
    pub fn with_headroom(self, headroom: f32) -> Self {
        let clamped = clamp_non_negative(headroom);
        self.map_resolved(move |resolved| working::with_headroom(resolved, clamped))
    }

    /// Lightens the color by increasing its OKLCH lightness component.
    #[must_use]
    pub fn lighten(self, amount: f32) -> Self {
        self.adjust_lightness(clamp_unit(amount.max(0.0)))
    }

    /// Darkens the color by decreasing its OKLCH lightness component.
    #[must_use]
    pub fn darken(self, amount: f32) -> Self {
        self.adjust_lightness(-clamp_unit(amount.max(0.0)))
    }

    /// Adjusts the color saturation by scaling the OKLCH chroma component.
    #[must_use]
    pub fn saturate(self, amount: f32) -> Self {
        self.adjust_chroma(1.0 + amount)
    }

    /// Decreases the color saturation by scaling the OKLCH chroma component down.
    #[must_use]
    pub fn desaturate(self, amount: f32) -> Self {
        self.adjust_chroma(1.0 - clamp_unit(amount.max(0.0)))
    }

    /// Rotates the color's hue by `angle`.
    #[must_use]
    pub fn hue_rotate(self, angle: Angle) -> Self {
        let degrees = angle.to_degrees();
        self.map_oklch(move |mut color| {
            color.hue = normalize_hue(color.hue + degrees);
            color
        })
    }

    /// Mixes this color with another color using linear interpolation.
    #[must_use]
    pub fn mix(self, other: impl Into<Self>, factor: f32) -> Self {
        let other = other.into();
        Self::new(Mix {
            first: self.0,
            second: other.0,
            factor: clamp_unit(factor),
        })
    }

    /// Resolves this color to a concrete color value in the given environment.
    ///
    /// # Arguments
    /// * `env` - The environment to resolve the color in
    #[must_use]
    pub fn resolve(&self, env: &Environment) -> Computed<WorkingColor> {
        self.0.resolve(env)
    }
}

#[derive(Debug, Clone)]
struct Mix {
    first: AnyResolvable<WorkingColor>,
    second: AnyResolvable<WorkingColor>,
    factor: f32,
}

impl Resolvable for Mix {
    type Resolved = WorkingColor;

    fn resolve(&self, env: &Environment) -> impl Signal<Output = Self::Resolved> {
        let factor = self.factor;
        let first = self.first.resolve(env);
        let second = self.second.resolve(env);
        first
            .zip(&second)
            .map(move |(a, b)| working::lerp(a, b, factor))
    }
}

/// The light or dark appearance the application is drawn in.
///
/// A backend installs the system appearance, or a theme installs a fixed or
/// reactive preference, next to the colour tokens above. Components that
/// choose between two palettes of their own — a syntax-highlighting theme,
/// a map style — resolve [`CurrentColorScheme`] so the choice follows a
/// switch instead of being made once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed: the application draws in light or dark appearance"
)]
pub enum ColorScheme {
    /// Light appearance (light backgrounds, dark text).
    #[default]
    Light,
    /// Dark appearance (dark backgrounds, light text).
    Dark,
}

impl_constant!(ColorScheme);

/// Environment key that resolves to the installed [`ColorScheme`].
#[derive(Debug, Clone, Copy)]
pub struct CurrentColorScheme;

impl Resolvable for CurrentColorScheme {
    type Resolved = ColorScheme;

    fn resolve(&self, env: &Environment) -> impl Signal<Output = Self::Resolved> {
        slot::current_color_scheme(env)
    }
}

/// Implements `View` for a color type, allowing it to be used directly as a background.
macro_rules! impl_color_view {
    ($($ty:ty),* $(,)?) => {
        $(
            impl View for $ty {
                fn body(self, _env: &Environment) -> impl View {
                    Color::new(self)
                }
            }
        )*
    };
}

impl_color_view!(Srgb, P3, Oklch);

macro_rules! color_const {
    ($name:ident,$doc:expr) => {
        paste! {
            #[derive(Debug, Clone, Copy)]
            #[doc=$doc]
            pub struct $name;

            impl $name {
                /// Creates this color with the specified opacity applied.
                #[must_use]
                pub const fn with_opacity(self, opacity: f32) -> WithOpacity<Self> {
                    WithOpacity::new(self, opacity)
                }
            }

            impl Resolvable for $name {
                type Resolved = WorkingColor;
                fn resolve(&self, env: &Environment) -> impl Signal<Output = Self::Resolved> {
                    let default_color = Srgb::[<$name:snake:upper>] ;
                    env.query::<Self, WorkingColor>()
                        .copied()
                        .unwrap_or_else(|| default_color.resolve())
                }
            }

            impl_constant!($name);

            impl Color{
                #[doc=$doc]
                pub fn [<$name:snake>]()->Self{
                    Self::new($name)
                }
            }

            impl waterui_core::View for $name {
                fn body(self, _env: &waterui_core::Environment) -> impl waterui_core::View {
                    Color::new(self)
                }
            }
        }
    };
}

color_const!(Red, "Red color.");
color_const!(Pink, "Pink color.");
color_const!(Purple, "Purple color.");
color_const!(DeepPurple, "Deep purple color.");
color_const!(Indigo, "Indigo color.");
color_const!(Blue, "Blue color.");
color_const!(LightBlue, "Light blue color.");
color_const!(Cyan, "Cyan color.");
color_const!(Teal, "Teal color.");
color_const!(Green, "Green color.");
color_const!(LightGreen, "Light green color.");
color_const!(Lime, "Lime color.");
color_const!(Yellow, "Yellow color.");
color_const!(Amber, "Amber color.");
color_const!(Orange, "Orange color.");
color_const!(DeepOrange, "Deep orange color.");
color_const!(Brown, "Brown color.");

color_const!(Grey, "Grey color.");
color_const!(BlueGrey, "Blue grey color.");

// Colors remain semantic native views so their resolved signal can update the
// platform fill precisely without rebuilding the view subtree.
waterui_core::raw_view!(Color, waterui_core::layout::StretchAxis::Both);

/// Hex parsing helpers shared by color constructors.
pub mod parse;

/// Converts an sRGB channel to linear light, the transfer mirrored through
/// zero so extended values stay extended (CSS Color 4's `lin_sRGB`).
#[must_use]
pub fn srgb_to_linear(c: f32) -> f32 {
    filtrate_core::space::srgb_decode(c)
}

/// Converts a linear-light channel to sRGB, the inverse of
/// [`srgb_to_linear`].
#[must_use]
pub fn linear_to_srgb(c: f32) -> f32 {
    filtrate_core::space::srgb_encode(c)
}

/// Linear Display P3 to linear sRGB, with the engine's matrix.
pub(crate) fn p3_to_linear_srgb(p3: [f32; 3]) -> [f32; 3] {
    filtrate_core::space::transform(&filtrate_core::space::P3_TO_SRGB, p3)
}

/// Linear sRGB to linear Display P3, the inverse of [`p3_to_linear_srgb`].
pub(crate) fn linear_srgb_to_p3(srgb: [f32; 3]) -> [f32; 3] {
    filtrate_core::space::transform(&filtrate_core::space::SRGB_TO_P3, srgb)
}

const fn clamp_unit(value: f32) -> f32 {
    value.clamp(0.0, 1.0)
}

const fn clamp_non_negative(value: f32) -> f32 {
    value.max(0.0)
}

fn normalize_hue(mut hue: f32) -> f32 {
    hue %= 360.0;
    if hue < 0.0 {
        hue += 360.0;
    }
    hue
}

#[allow(
    clippy::excessive_precision,
    clippy::many_single_char_names,
    clippy::suboptimal_flops
)]
pub(crate) fn oklch_to_linear_srgb(lightness: f32, chroma: f32, hue_degrees: f32) -> [f32; 3] {
    let hue_radians = hue_degrees.to_radians();
    let (sin_hue, cos_hue) = hue_radians.sin_cos();
    let a = chroma * cos_hue;
    let b = chroma * sin_hue;

    let l_ = lightness + 0.396_337_777_4_f32.mul_add(a, 0.215_803_757_3 * b);
    let m_ = lightness - 0.105_561_345_8_f32.mul_add(a, 0.063_854_172_8 * b);
    let s_ = lightness - 0.089_484_177_5_f32.mul_add(a, 1.291_485_548 * b);

    let l = l_.powi(3);
    let m = m_.powi(3);
    let s = s_.powi(3);

    [
        4.076_741_662_1_f32.mul_add(l, (-3.307_711_591_3_f32).mul_add(m, 0.230_969_929_2 * s)),
        (-1.268_438_004_6_f32).mul_add(l, 2.609_757_401_1_f32.mul_add(m, -0.341_319_396_5 * s)),
        (-0.004_196_086_3_f32).mul_add(l, (-0.703_418_614_7_f32).mul_add(m, 1.707_614_701 * s)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::{Accent, Surface};

    const EPSILON: f32 = 1e-5;
    const EPSILON_WIDE: f32 = 1e-3;

    fn approx_eq(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    #[test]
    fn srgb_linear_roundtrip() {
        let samples = [-0.25_f32, 0.0, 0.001, 0.02, 0.25, 0.5, 1.0, 1.25];

        for value in samples {
            let linear = srgb_to_linear(value);
            let recon = linear_to_srgb(linear);
            assert!(
                approx_eq(value, recon, EPSILON),
                "value {value} recon {recon}"
            );
        }
    }

    #[test]
    fn srgb_to_p3_and_back() {
        let samples = [
            Srgb::new(0.0, 0.0, 0.0),
            Srgb::new(0.25, 0.5, 0.75),
            Srgb::new(0.9, 0.2, 0.1),
            Srgb::new(0.6, 0.8, 0.1),
        ];

        for color in samples {
            let roundtrip = color.to_p3().to_srgb();
            assert!(approx_eq(color.red, roundtrip.red, EPSILON_WIDE));
            assert!(approx_eq(color.green, roundtrip.green, EPSILON_WIDE));
            assert!(approx_eq(color.blue, roundtrip.blue, EPSILON_WIDE));
        }
    }

    #[test]
    fn p3_to_srgb_and_back() {
        let samples = [
            P3::new(0.0, 0.0, 0.0),
            P3::new(0.3, 0.5, 0.7),
            P3::new(1.0, 0.0, 0.0),
            P3::new(0.2, 0.9, 0.3),
        ];

        for color in samples {
            let roundtrip = color.to_srgb().to_p3();
            assert!(approx_eq(color.red, roundtrip.red, EPSILON_WIDE));
            assert!(approx_eq(color.green, roundtrip.green, EPSILON_WIDE));
            assert!(approx_eq(color.blue, roundtrip.blue, EPSILON_WIDE));
        }
    }

    #[test]
    fn srgb_resolve_matches_linear_components() {
        let color = Srgb::from_hex("#4CAF50");
        let resolved = color.resolve();
        let [red, green, blue] = working::to_linear_srgb(resolved);

        assert!(approx_eq(red, srgb_to_linear(color.red), EPSILON_WIDE));
        assert!(approx_eq(green, srgb_to_linear(color.green), EPSILON_WIDE));
        assert!(approx_eq(blue, srgb_to_linear(color.blue), EPSILON_WIDE));
        assert!(approx_eq(resolved.components[3], 1.0, EPSILON));
    }

    #[test]
    fn color_with_opacity_and_headroom_resolves() {
        let env = Environment::new();
        let base = Color::srgb(32, 64, 128)
            .with_opacity(0.4)
            .with_headroom(0.6);

        let resolved = base.resolve(&env).snapshot();
        let plain = Color::srgb(32, 64, 128).resolve(&env).snapshot();

        assert!(approx_eq(resolved.components[3], 0.4, EPSILON));
        assert!(approx_eq(
            resolved.components[0],
            plain.components[0] * 1.6,
            EPSILON
        ));
    }

    #[test]
    fn p3_resolution_matches_conversion() {
        let env = Environment::new();
        let color = Color::p3(0.3, 0.6, 0.9);
        let resolved = color.resolve(&env).snapshot();
        let srgb = P3::new(0.3, 0.6, 0.9).to_srgb().resolve();

        assert!(approx_eq(
            resolved.components[0],
            srgb.components[0],
            EPSILON_WIDE
        ));
        assert!(approx_eq(
            resolved.components[1],
            srgb.components[1],
            EPSILON_WIDE
        ));
        assert!(approx_eq(
            resolved.components[2],
            srgb.components[2],
            EPSILON_WIDE
        ));
    }

    #[test]
    fn oklch_resolves_consistently() {
        let env = Environment::new();
        let samples = [
            Oklch::new(0.5, 0.1, 45.0),
            Oklch::new(0.75, 0.2, 200.0),
            Oklch::new(0.65, 0.05, 320.0),
        ];

        for sample in samples {
            let resolved_oklch = Color::from(sample).resolve(&env).snapshot();
            let resolved_srgb = sample.to_srgb().resolve();

            assert!(approx_eq(
                resolved_oklch.components[0],
                resolved_srgb.components[0],
                EPSILON_WIDE
            ));
            assert!(approx_eq(
                resolved_oklch.components[1],
                resolved_srgb.components[1],
                EPSILON_WIDE
            ));
            assert!(approx_eq(
                resolved_oklch.components[2],
                resolved_srgb.components[2],
                EPSILON_WIDE
            ));
        }
    }

    #[test]
    fn hex_parsing_accepts_prefixes() {
        let direct = Srgb::from_hex("#1A2B3C");
        let prefixed = Srgb::from_hex("0x1A2B3C");
        let bare = Srgb::from_hex("1A2B3C");

        assert!(approx_eq(direct.red, prefixed.red, EPSILON));
        assert!(approx_eq(direct.green, prefixed.green, EPSILON));
        assert!(approx_eq(direct.blue, prefixed.blue, EPSILON));

        assert!(approx_eq(direct.red, bare.red, EPSILON));
        assert!(approx_eq(direct.green, bare.green, EPSILON));
        assert!(approx_eq(direct.blue, bare.blue, EPSILON));
    }

    #[test]
    fn try_hex_reports_errors() {
        assert!(matches!(
            Srgb::try_from_hex("#GGGGGG"),
            Err(HexColorError::InvalidDigit(1))
        ));

        assert!(matches!(
            Srgb::try_from_hex("#123"),
            Err(HexColorError::InvalidLength)
        ));
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "invalid hex color"))]
    fn an_invalid_hex_literal_is_opaque_black() {
        let color = Color::srgb_hex("#123")
            .resolve(&Environment::new())
            .snapshot();
        assert_eq!(color, Srgb::new_u8(0, 0, 0).resolve());
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(
            expected = "is not installed in the environment, so it resolves opaque black"
        )
    )]
    fn a_color_token_the_host_did_not_install_is_opaque_black() {
        let color = Color::accent().resolve(&Environment::new()).snapshot();
        assert_eq!(color, WorkingColor::BLACK);
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "ColorScheme is not installed in the environment")
    )]
    fn a_missing_color_scheme_is_light() {
        let scheme = CurrentColorScheme.resolve(&Environment::new()).snapshot();
        assert_eq!(scheme, ColorScheme::Light);
    }

    #[test]
    fn transparent_color_has_zero_opacity() {
        let env = Environment::new();
        let transparent = Color::transparent().resolve(&env).snapshot();
        assert!(approx_eq(transparent.components[3], 0.0, EPSILON));
    }

    fn oklch_of(color: &Color, env: &Environment) -> Oklch {
        working::to_oklch(color.resolve(env).snapshot())
    }

    #[test]
    fn lighten_and_darken_adjust_lightness() {
        let env = Environment::new();
        let base = Color::oklch(0.4, 0.12, 90.0);
        let base_lch = oklch_of(&base, &env);
        let lighter = oklch_of(&base.clone().lighten(0.2), &env);
        let darker = oklch_of(&base.darken(0.2), &env);

        assert!(lighter.lightness > base_lch.lightness);
        assert!(darker.lightness < base_lch.lightness);
    }

    #[test]
    fn saturate_and_desaturate_adjust_chroma() {
        let env = Environment::new();
        let base = Color::oklch(0.5, 0.2, 45.0);
        let base_chroma = oklch_of(&base, &env).chroma;
        let saturated = oklch_of(&base.clone().saturate(0.5), &env);
        let desaturated = oklch_of(&base.desaturate(0.5), &env);

        assert!(saturated.chroma > base_chroma);
        assert!(desaturated.chroma < base_chroma);
    }

    #[test]
    fn hue_rotation_wraps_within_range() {
        let env = Environment::new();
        let rotated = oklch_of(
            &Color::oklch(0.6, 0.18, 350.0).hue_rotate(Angle::degrees(40.0)),
            &env,
        );

        assert!(approx_eq(rotated.hue, 30.0, EPSILON_WIDE));
    }

    #[test]
    fn color_mixing_linearly_interpolates() {
        let env = Environment::new();
        let black = Color::srgb(0, 0, 0);
        let white = Color::srgb(255, 255, 255);
        let mid = black.mix(white, 0.5).resolve(&env).snapshot();

        for channel in &mid.components[..3] {
            assert!(approx_eq(*channel, 0.5, EPSILON));
        }
    }

    #[test]
    fn color_mixing_interpolates_hdr_output_light() {
        let first = WorkingColor::BLACK;
        let second = working::with_headroom(WorkingColor::new([1.0, 0.0, 0.0, 1.0]), 1.0);

        let midpoint = working::lerp(first, second, 0.5);

        assert!(approx_eq(midpoint.components[0], 1.0, EPSILON));
    }

    #[test]
    fn color_token_constructors_resolve_installed_slots_and_follow_tint() {
        let light_surface = WorkingColor::new([0.95, 0.95, 0.95, 1.0]);
        let dark_surface = WorkingColor::new([0.1, 0.1, 0.1, 1.0]);
        let accent = WorkingColor::new([0.0, 0.4, 1.0, 1.0]);
        let custom_tint = WorkingColor::new([1.0, 0.2, 0.0, 1.0]);

        let mut env = Environment::new();
        install_color_scheme(&mut env, Computed::constant(ColorScheme::Light));
        install_color_derivation::<Surface>(
            &mut env,
            ColorDerivation::per_scheme(light_surface, dark_surface),
        );
        install_color_signal::<Accent>(&mut env, Computed::constant(accent));

        assert_eq!(
            Color::surface().resolve(&env).snapshot().components,
            light_surface.components
        );
        assert_eq!(
            Color::accent().resolve(&env).snapshot().components,
            accent.components
        );
        assert_eq!(
            installed_color_signal::<Accent>(&env)
                .expect("accent installed")
                .snapshot()
                .components,
            accent.components
        );
        assert_eq!(
            Color::tint().resolve(&env).snapshot().components,
            accent.components
        );

        let mut dark_env = env.clone();
        install_color_scheme(&mut dark_env, Computed::constant(ColorScheme::Dark));
        assert_eq!(
            Color::surface().resolve(&dark_env).snapshot().components,
            dark_surface.components
        );

        let tinted_env = env.extending(Tint::new(Color::new(Working(custom_tint))));
        assert_eq!(
            Color::tint().resolve(&tinted_env).snapshot().components,
            custom_tint.components
        );
    }

    #[test]
    fn from_signal_preserves_token_identity_and_unidentified_zip_reactivity() {
        use crate::token::MutedForeground;
        use nami::{SignalExt, binding, constant};

        let mut env = Environment::new();
        let slot: nami::Binding<WorkingColor> = binding(WorkingColor::new([0.2, 0.3, 0.4, 1.0]));
        install_color_signal::<MutedForeground>(&mut env, slot.into_computed());

        let token_color = Color::from_signal(MutedForeground);
        assert_eq!(
            token_color.resolve(&env).identity(),
            installed_color_signal::<MutedForeground>(&env).and_then(|signal| signal.identity()),
            "constant token passed through Color::from_signal must retain slot identity"
        );

        let selected = binding(true);
        let mapped_zip = selected
            .zip(&constant(1_u8))
            .map(|(is_first, _)| {
                if is_first {
                    Color::srgb_f32(0.0, 0.0, 1.0)
                } else {
                    Color::srgb_f32(0.0, 1.0, 0.0)
                }
            })
            .computed();
        assert!(mapped_zip.identity().is_none());

        let reactive_color = Color::from_signal(mapped_zip);
        let resolved = reactive_color.resolve(&env);
        assert!(resolved.snapshot().components[2] > 0.5);

        selected.set(false);
        assert!(
            resolved.snapshot().components[1] > 0.5,
            "signal with identity() == None but non-() Guard must stay reactive"
        );
    }

    #[test]
    fn color_with_headroom_preserves_extended_range_above_one() {
        let env = Environment::new();

        let hdr_white = Color::srgb(255, 255, 255)
            .with_headroom(1.5)
            .resolve(&env)
            .snapshot();
        assert!(approx_eq(hdr_white.components[0], 2.5, EPSILON));
        assert!(approx_eq(hdr_white.components[1], 2.5, EPSILON));
        assert!(approx_eq(hdr_white.components[2], 2.5, EPSILON));
        assert!(approx_eq(hdr_white.components[3], 1.0, EPSILON));

        let hdr_p3 = Color::p3(1.0, 0.0, 0.0)
            .with_headroom(2.0)
            .resolve(&env)
            .snapshot();
        assert!(approx_eq(hdr_p3.components[0], 3.0, EPSILON));
        assert!(approx_eq(hdr_p3.components[1], 0.0, EPSILON));
        assert!(approx_eq(hdr_p3.components[2], 0.0, EPSILON));
        assert!(approx_eq(hdr_p3.components[3], 1.0, EPSILON));

        let extended_srgb = Color::srgb_f32(1.2, 0.5, 0.0)
            .with_headroom(0.5)
            .resolve(&env)
            .snapshot();
        assert!(extended_srgb.components[0] > 1.5);
    }

    #[test]
    fn color_with_headroom_sanitizes_zero_negative_and_non_finite_inputs() {
        let env = Environment::new();
        let base = Color::srgb(255, 128, 64);
        let baseline = base.resolve(&env).snapshot();

        for headroom in [
            0.0,
            -0.0,
            -0.5,
            -100.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            let resolved = base
                .clone()
                .with_headroom(headroom)
                .resolve(&env)
                .snapshot();
            for (actual, expected) in resolved.components.iter().zip(baseline.components) {
                assert!(
                    actual.is_finite(),
                    "channel must be finite for {headroom:?}"
                );
                assert!(
                    approx_eq(*actual, expected, EPSILON),
                    "headroom {headroom:?} altered component: {actual} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn color_with_headroom_respects_sdr_and_opacity_clamping_boundaries() {
        let env = Environment::new();

        // Zero headroom keeps SDR white at 1.0.
        let sdr_white = Color::srgb(255, 255, 255)
            .with_headroom(0.0)
            .resolve(&env)
            .snapshot();
        assert!(approx_eq(sdr_white.components[0], 1.0, EPSILON));
        assert!(approx_eq(sdr_white.components[1], 1.0, EPSILON));
        assert!(approx_eq(sdr_white.components[2], 1.0, EPSILON));

        // Pure black stays 0.0 regardless of headroom.
        let black = Color::srgb(0, 0, 0)
            .with_headroom(3.0)
            .resolve(&env)
            .snapshot();
        assert!(approx_eq(black.components[0], 0.0, EPSILON));
        assert!(approx_eq(black.components[1], 0.0, EPSILON));
        assert!(approx_eq(black.components[2], 0.0, EPSILON));

        // Opacity remains clamped to [0, 1] when combined with headroom in either order.
        let over_opaque = Color::srgb(255, 255, 255)
            .with_opacity(1.5)
            .with_headroom(1.0)
            .resolve(&env)
            .snapshot();
        assert!(approx_eq(over_opaque.components[0], 2.0, EPSILON));
        assert!(approx_eq(over_opaque.components[3], 1.0, EPSILON));

        let under_opaque = Color::srgb(255, 255, 255)
            .with_opacity(-0.5)
            .with_headroom(1.0)
            .resolve(&env)
            .snapshot();
        assert!(approx_eq(under_opaque.components[0], 2.0, EPSILON));
        assert!(approx_eq(under_opaque.components[3], 0.0, EPSILON));

        let reversed_order = Color::srgb(255, 255, 255)
            .with_headroom(1.0)
            .with_opacity(0.5)
            .resolve(&env)
            .snapshot();
        assert!(approx_eq(reversed_order.components[0], 2.0, EPSILON));
        assert!(approx_eq(reversed_order.components[3], 0.5, EPSILON));
    }
}
