use alloc::{
    rc::Rc,
    string::{String, ToString},
};
use core::any::TypeId;
use core::fmt;
use core::num::NonZeroUsize;
use core::ops::{Add, AddAssign};
use fmt::Display;

use nami::signal::IntoSignal;
use nami::{Binding, Computed, Signal, SignalExt, impl_constant};
use suiteki::Str;
use waterui_color::Color;
use waterui_core::configurable;
use waterui_core::layout::HorizontalAlignment;
use waterui_core::plugin::Plugin;
use waterui_core::{Environment, View, contract_violation};
use waterui_locale::{Locale, TranslationCatalog, locale_binding};
use waterui_signal::flatten_signal;

use crate::font::FontWeight;
use crate::{font::Font, styled::StyledStr};

type ConfigResolver = dyn Fn(&Environment) -> Computed<TextConfig>;

/// Environment plugin controlling whether static [`Text`] in a subtree is
/// selectable for copying.
///
/// Installed on a subtree via `ViewExt::text_selectable`. An explicit
/// [`Text::selectable`] call on a leaf overrides any enclosing scope, and a
/// nested `TextSelectable` replaces the outer scope for its descendants. When
/// neither a scope nor a leaf modifier is present, static text defaults to
/// non-selectable (`false`).
#[derive(Debug, Clone)]
pub struct TextSelectable(Computed<bool>);

impl TextSelectable {
    /// Creates a text-selectability scope from a reactive boolean signal.
    #[must_use]
    pub fn new(selectable: impl IntoSignal<bool>) -> Self {
        Self(selectable.into_computed())
    }

    /// The reactive selectability signal carried by this scope.
    #[must_use]
    pub const fn signal(&self) -> &Computed<bool> {
        &self.0
    }

    /// Resolves the effective selectability signal in `env`.
    ///
    /// An explicit `local` signal wins over any enclosing [`TextSelectable`]
    /// scope; when neither is set, resolves to `false`.
    #[must_use]
    pub fn resolve(env: &Environment, local: Option<&Computed<bool>>) -> Computed<bool> {
        if let Some(local) = local {
            return local.clone();
        }
        env.get::<Self>()
            .map_or_else(|| Computed::constant(false), |scope| scope.0.clone())
    }
}

impl Plugin for TextSelectable {}

/// Formats signal values for [`Text::format`].
pub trait Formatter<T>: Clone {
    /// Formats one signal value.
    fn format(&self, value: &T) -> Str;
}

/// Native text payload consumed by platform backends.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TextConfig {
    /// The rich text content to be displayed, each chunk's font relative to
    /// [`Self::font`].
    content: Computed<StyledStr>,
    /// The font of the text as a whole, which every chunk's font inherits
    /// what it does not set from.
    font: Computed<Font>,
    /// Paragraph alignment for multiline layout.
    paragraph_alignment: Computed<HorizontalAlignment>,
    /// Maximum number of laid-out lines, or `None` for no limit.
    ///
    /// Text that does not fit the limit is truncated at its last visible
    /// line — with a trailing ellipsis where the backend's native text
    /// machinery provides one. This is `SwiftUI`'s `lineLimit`: a control
    /// label capped at one line stays a label under compression instead of
    /// folding into a paragraph.
    line_limit: Computed<Option<NonZeroUsize>>,
    /// Whether the author explicitly set a line limit via [`Text::line_limit`],
    /// so [`Text::default_line_limit`] never overrides an explicit `None` or
    /// reactive limit signal.
    has_explicit_line_limit: bool,
    /// Whether the user can select and copy this text without editing it.
    selectable: Computed<bool>,
    /// Whether [`Self::selectable`] was already explicitly resolved (by
    /// [`Text::selectable`] or an inner [`Text::resolve`]), so an outer
    /// [`TextSelectable`] scope does not overwrite it.
    has_explicit_selectable: bool,
}

impl TextConfig {
    /// The rich text content to be displayed, with [`Self::font`] applied:
    /// every chunk's font is complete, so a backend resolves it as is.
    #[must_use]
    pub fn content(&self) -> Computed<StyledStr> {
        apply_font(&self.content, &self.font)
    }

    /// The font of the text as a whole: the font text with no chunks is set
    /// in, and the one each chunk of [`Self::content`] inherits from.
    #[must_use]
    pub const fn font(&self) -> &Computed<Font> {
        &self.font
    }

    /// Paragraph alignment for multiline layout.
    #[must_use]
    pub const fn paragraph_alignment(&self) -> &Computed<HorizontalAlignment> {
        &self.paragraph_alignment
    }

    /// Maximum number of laid-out lines, or `None` for no limit.
    ///
    /// Text that does not fit the limit is truncated at its last visible
    /// line — with a trailing ellipsis where the backend's native text
    /// machinery provides one. This is `SwiftUI`'s `lineLimit`: a control
    /// label capped at one line stays a label under compression instead of
    /// folding into a paragraph.
    #[must_use]
    pub const fn line_limit(&self) -> &Computed<Option<NonZeroUsize>> {
        &self.line_limit
    }

    /// Whether the user can select and copy this text without editing it.
    #[must_use]
    pub const fn selectable(&self) -> &Computed<bool> {
        &self.selectable
    }

    /// Takes the rich text content out of the value, as [`Self::content`]
    /// returns it.
    #[must_use]
    pub fn into_content(self) -> Computed<StyledStr> {
        self.content()
    }

    /// Takes the value apart into its content as [`Self::content`] returns
    /// it, its paragraph alignment, its line limit and its selectability.
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        Computed<StyledStr>,
        Computed<HorizontalAlignment>,
        Computed<Option<NonZeroUsize>>,
        Computed<bool>,
    ) {
        (
            self.content(),
            self.paragraph_alignment,
            self.line_limit,
            self.selectable,
        )
    }
}

/// Flattens a config signal into one config whose fields follow it.
fn flatten_config(config: &Computed<TextConfig>) -> TextConfig {
    let snapshot = config.snapshot();
    TextConfig {
        content: flatten_signal(config.map(|config| config.content)),
        font: flatten_signal(config.map(|config| config.font)),
        paragraph_alignment: flatten_signal(config.map(|config| config.paragraph_alignment)),
        line_limit: flatten_signal(config.map(|config| config.line_limit)),
        has_explicit_line_limit: snapshot.has_explicit_line_limit,
        selectable: flatten_signal(config.map(|config| config.selectable)),
        has_explicit_selectable: snapshot.has_explicit_selectable,
    }
}

/// `content` with every chunk's font inheriting from `font`.
fn apply_font(content: &Computed<StyledStr>, font: &Computed<Font>) -> Computed<StyledStr> {
    content
        .zip(font)
        .map(|(content, font)| content.inherit_font(&font))
        .computed()
}

impl TextConfig {
    /// Creates a raw text config from styled content, set in the font it
    /// inherits ([`Font::default`]).
    #[must_use]
    pub fn new(content: impl IntoSignal<StyledStr>) -> Self {
        Self {
            content: content.into_signal().map(StyledStr::from).computed(),
            font: Computed::constant(Font::default()),
            paragraph_alignment: Computed::constant(HorizontalAlignment::Leading),
            line_limit: Computed::constant(None),
            has_explicit_line_limit: false,
            selectable: Computed::constant(false),
            has_explicit_selectable: false,
        }
    }
}

configurable!(
    /// Raw styled text view.
    RawText,
    TextConfig
);

#[derive(Clone)]
enum TextKind {
    Raw(TextConfig),
    Signal { resolver: Rc<ConfigResolver> },
}

/// Semantic text view with integrated localization support.
#[must_use]
#[derive(Clone)]
pub struct Text {
    kind: TextKind,
    selectable: Option<Computed<bool>>,
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Text").finish_non_exhaustive()
    }
}

impl core::cmp::PartialEq for Text {
    fn eq(&self, _other: &Self) -> bool {
        false
    }
}

impl core::cmp::PartialOrd for Text {
    fn partial_cmp(&self, _other: &Self) -> Option<core::cmp::Ordering> {
        None
    }
}

impl_constant!(Text);

/// Conversion trait for semantic text construction.
///
/// String literals (`&'static str`) enter the localization pipeline, owned
/// strings (`String`, `Str`, `StyledStr`) stay verbatim, and any reactive
/// signal (`Binding`, `Computed`, `map`, `zip`, `select`, `s!(..)`, ...)
/// whose output converts into [`Text`] updates reactively without `.computed()`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used as WaterUI text",
    label = "expected a text value",
    note = "`IntoText` is implemented by `&'static str`, `String`, `Str`, `StyledStr`, `Text`, and any `Signal` (`Binding`, `Computed`, `map`, `zip`, `select`, `s!(..)`) whose output converts into `Text` — pass an owned `String`/`Str` or a reactive signal rather than `&String` or `Option<_>`."
)]
pub trait IntoText {
    /// Convert a value into semantic text.
    fn into_text(self) -> Text;
}

impl<S> IntoText for S
where
    S: IntoSignal<Text>,
{
    fn into_text(self) -> Text {
        let signal = self.into_signal();
        // Constant sources (`&'static str`, `String`, `Str`, `StyledStr`, `Text`,
        // `Constant<_>`) have `Guard = ()`: unwrap `snapshot()` directly so owned
        // strings stay on `TextKind::Raw` and `&'static str` stays a single
        // `Text::localized` layer without an extra signal wrapper.
        if TypeId::of::<<S::Signal as Signal>::Guard>() == TypeId::of::<()>() {
            signal.snapshot()
        } else {
            Text::from_signal(signal)
        }
    }
}

impl From<TextConfig> for Text {
    fn from(config: TextConfig) -> Self {
        Self::from_raw(config)
    }
}

impl From<&'static str> for Text {
    fn from(value: &'static str) -> Self {
        Self::localized(value)
    }
}

impl From<String> for Text {
    fn from(value: String) -> Self {
        Self::verbatim(value)
    }
}

impl From<Str> for Text {
    fn from(value: Str) -> Self {
        Self::verbatim(value)
    }
}

impl From<StyledStr> for Text {
    fn from(value: StyledStr) -> Self {
        Self::computed(value)
    }
}

impl<T> From<Computed<T>> for Text
where
    T: Into<Self> + Clone + 'static,
{
    fn from(value: Computed<T>) -> Self {
        Self::from_signal(value.map(T::into))
    }
}

impl<T> From<Binding<T>> for Text
where
    T: Into<Self> + Clone + 'static,
{
    fn from(value: Binding<T>) -> Self {
        Self::from_signal(value.map(T::into))
    }
}

impl<T> Add<T> for Text
where
    T: IntoText,
{
    type Output = Self;

    fn add(self, rhs: T) -> Self::Output {
        let rhs = rhs.into_text();
        Self::from_config_signal(move |env| {
            self.resolve_signal(env)
                .zip(&rhs.resolve_signal(env))
                // Each side keeps its own font: it is applied to that side's
                // chunks, and the sum inherits the font it is set in.
                .map(|(lhs, rhs)| TextConfig {
                    content: lhs
                        .content()
                        .zip(&rhs.content())
                        .map(|(a, b)| a + b)
                        .computed(),
                    font: Computed::constant(Font::default()),
                    paragraph_alignment: lhs.paragraph_alignment,
                    line_limit: lhs.line_limit,
                    has_explicit_line_limit: lhs.has_explicit_line_limit,
                    selectable: lhs.selectable,
                    has_explicit_selectable: lhs.has_explicit_selectable,
                })
                .computed()
        })
    }
}

impl<T> AddAssign<T> for Text
where
    T: IntoText,
{
    fn add_assign(&mut self, rhs: T) {
        *self = self.clone() + rhs;
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::verbatim("")
    }
}

/// Validated target of a [`Text::line_limit`] conversion.
///
/// `LineLimit` is what [`IntoNonZeroUsizeSignal`] asks every accepted source
/// to convert into: `TryFrom` accepts `usize` and `i32` counts, `From`
/// accepts `Option<NonZeroUsize>` and `NonZeroUsize` unchanged. A zero or
/// negative count fails the conversion and panics when the limit is read;
/// [`Text::unlimited_lines`] removes the limit instead of passing `None`.
#[derive(Clone, Copy, Debug)]
struct LineLimit(Option<NonZeroUsize>);

impl TryFrom<usize> for LineLimit {
    type Error = core::num::TryFromIntError;
    fn try_from(n: usize) -> Result<Self, Self::Error> {
        Ok(Self(Some(n.try_into()?)))
    }
}

impl TryFrom<i32> for LineLimit {
    type Error = core::num::TryFromIntError;
    fn try_from(n: i32) -> Result<Self, Self::Error> {
        Self::try_from(usize::try_from(n)?)
    }
}

impl From<Option<NonZeroUsize>> for LineLimit {
    fn from(n: Option<NonZeroUsize>) -> Self {
        Self(n)
    }
}

impl From<NonZeroUsize> for LineLimit {
    fn from(n: NonZeroUsize) -> Self {
        Self(Some(n))
    }
}

/// Conversion trait for `Text::line_limit` and `TextField::line_limit`
/// arguments.
///
/// Implemented for every [`Signal`] whose output converts into the validated
/// `LineLimit` target:
/// constant `usize` and integer counts like `.line_limit(1)`,
/// `Option<NonZeroUsize>` values, `NonZeroUsize`, and reactive sources such as
/// `binding.map(...)` producing any of those. A zero or negative count panics
/// when the limit is read.
pub trait IntoNonZeroUsizeSignal {
    /// Converts the value into the line-limit signal text stores.
    fn into_non_zero_usize_signal(self) -> Computed<Option<NonZeroUsize>>;
}

impl<S: Signal> IntoNonZeroUsizeSignal for S
where
    S::Output: TryInto<LineLimit>,
{
    fn into_non_zero_usize_signal(self) -> Computed<Option<NonZeroUsize>> {
        self.map(|value| {
            value
                .try_into()
                .ok()
                .expect("line_limit requires a positive count; use unlimited_lines() to remove the limit")
                .0
        })
        .computed()
    }
}

impl Text {
    const fn from_raw(config: TextConfig) -> Self {
        Self {
            kind: TextKind::Raw(config),
            selectable: None,
        }
    }

    /// Creates semantic text using the default conversion rules.
    pub fn new(content: impl IntoText) -> Self {
        content.into_text()
    }

    /// Creates raw text from a computed styled string.
    pub fn computed(content: impl IntoSignal<StyledStr>) -> Self {
        Self::from_raw(TextConfig::new(content))
    }

    /// Creates verbatim text that never consults the translation catalog.
    pub fn verbatim(content: impl Into<Str>) -> Self {
        Self::computed(StyledStr::plain(content.into()))
    }

    /// Creates localized text that resolves through the runtime translation catalog.
    pub fn localized(key: &'static str) -> Self {
        Self::localized_with(move |env, locale| {
            let translated = env
                .get::<TranslationCatalog>()
                .and_then(|catalog| catalog.lookup_text(locale, key))
                .unwrap_or_else(|| Str::from_static(key));
            TextConfig::new(StyledStr::plain(translated))
        })
    }

    /// Creates localized text that falls back to a built-in string rather than
    /// to the lookup key.
    ///
    /// Framework chrome such as a back affordance must stay readable in an
    /// application that ships no catalog at all, so the fallback is a real word
    /// instead of a dotted key.
    pub fn localized_or(key: &'static str, fallback: &'static str) -> Self {
        Self::localized_with(move |env, locale| {
            let translated = env
                .get::<TranslationCatalog>()
                .and_then(|catalog| catalog.lookup_text(locale, key))
                .unwrap_or_else(|| Str::from_static(fallback));
            TextConfig::new(StyledStr::plain(translated))
        })
    }

    /// Creates text from a locale-aware config resolver.
    pub fn localized_with(
        resolver: impl Fn(&Environment, &Locale) -> TextConfig + 'static,
    ) -> Self {
        let resolver = Rc::new(resolver);
        Self::from_config_signal(move |env| {
            let env = env.clone();
            let resolver = resolver.clone();
            locale_binding(&env)
                .map(move |locale| resolver(&env, &locale))
                .computed()
        })
    }

    fn from_config_signal(
        resolver: impl Fn(&Environment) -> Computed<TextConfig> + 'static,
    ) -> Self {
        Self {
            kind: TextKind::Signal {
                resolver: Rc::new(resolver),
            },
            selectable: None,
        }
    }

    fn from_signal<S>(source: S) -> Self
    where
        S: Signal<Output = Self>,
    {
        Self::from_config_signal(move |env| {
            let env = env.clone();
            source
                .clone()
                .zip(&locale_binding(&env))
                .map(move |(value, _locale)| {
                    let mut config = value.resolve(&env);
                    // Each inner value already resolved against `env`, so an
                    // outer scope must not clobber it; only an explicit
                    // `Text::selectable` on the outer `Text` overrides it.
                    config.has_explicit_selectable = true;
                    config
                })
                .computed()
        })
    }

    fn apply_selectable(
        mut config: TextConfig,
        selectable: Option<&Computed<bool>>,
        env: &Environment,
    ) -> TextConfig {
        if let Some(selectable) = selectable {
            config.selectable = selectable.clone();
            config.has_explicit_selectable = true;
        } else if !config.has_explicit_selectable {
            config.selectable = TextSelectable::resolve(env, None);
        }
        config
    }

    fn resolve_signal(&self, env: &Environment) -> Computed<TextConfig> {
        let base = match &self.kind {
            TextKind::Raw(config) => Computed::constant(config.clone()),
            TextKind::Signal { resolver } => resolver(env),
        };
        let selectable = self.selectable.clone();
        let env = env.clone();
        base.map(move |config| Self::apply_selectable(config, selectable.as_ref(), &env))
            .computed()
    }

    /// Resolves semantic text into a raw config while preserving reactive
    /// content, alignment, line limit and selectability updates.
    #[must_use]
    pub fn resolve(&self, env: &Environment) -> TextConfig {
        let config = match &self.kind {
            TextKind::Raw(config) => config.clone(),
            TextKind::Signal { resolver } => flatten_config(&resolver(env)),
        };
        Self::apply_selectable(config, self.selectable.as_ref(), env)
    }

    /// Converts text into an FFI-ready raw config without an environment.
    ///
    /// Localized text must be resolved from a concrete environment in the
    /// component `body(env)` path; converting it here is a contract
    /// violation, and it is resolved in an empty environment instead.
    #[must_use]
    pub fn into_config_without_env(self) -> TextConfig {
        match self.kind {
            TextKind::Raw(mut config) => {
                if let Some(selectable) = self.selectable {
                    config.selectable = selectable;
                    config.has_explicit_selectable = true;
                }
                config
            }
            TextKind::Signal { .. } => {
                contract_violation!(
                    "Environment-dependent Text cannot cross FFI directly; resolve it in the component body with Text::resolve(env) before converting to native config; it is resolved in an empty environment"
                );
                self.resolve(&Environment::new())
            }
        }
    }

    /// Creates text from any displayable signal.
    #[allow(clippy::needless_pass_by_value)]
    pub fn display<T: Display>(source: impl Signal<Output = T> + 'static) -> Self {
        Self::computed(source.map(|value| value.to_string()))
    }

    /// Creates locale-formatted text.
    pub fn format<T: 'static>(
        value: impl IntoSignal<T>,
        formatter: impl Formatter<T> + 'static,
    ) -> Self {
        Self::computed(
            value
                .into_signal()
                .map(move |value| formatter.format(&value)),
        )
    }

    /// Returns the computed content for raw text.
    ///
    /// The resolved content of localized text depends on the environment;
    /// asking for it here is a contract violation, and it is resolved in an
    /// empty environment instead.
    #[must_use]
    pub fn content(&self) -> Computed<StyledStr> {
        match &self.kind {
            TextKind::Raw(config) => config.content(),
            TextKind::Signal { .. } => {
                contract_violation!(
                    "Text::content() is only available for raw text; environment-dependent text must be resolved with Text::resolve(env); it is resolved in an empty environment"
                );
                self.resolve(&Environment::new()).content
            }
        }
    }

    /// Returns the paragraph alignment for raw text.
    ///
    /// The resolved configuration of localized text depends on the
    /// environment; asking for it here is a contract violation, and it is
    /// resolved in an empty environment instead.
    #[must_use]
    pub fn paragraph_alignment(&self) -> Computed<HorizontalAlignment> {
        match &self.kind {
            TextKind::Raw(config) => config.paragraph_alignment.clone(),
            TextKind::Signal { .. } => {
                contract_violation!(
                    "Text::paragraph_alignment() is only available for raw text; environment-dependent text must be resolved with Text::resolve(env); it is resolved in an empty environment"
                );
                self.resolve(&Environment::new()).paragraph_alignment
            }
        }
    }

    fn map_config(self, f: impl Fn(TextConfig) -> TextConfig + Clone + 'static) -> Self {
        let selectable = self.selectable;
        let kind = match self.kind {
            TextKind::Raw(config) => TextKind::Raw(f(config)),
            TextKind::Signal { resolver } => TextKind::Signal {
                resolver: Rc::new(move |env| resolver(env).map(f.clone()).computed()),
            },
        };
        Self { kind, selectable }
    }

    /// Rewrites the text's font, which every chunk inherits from.
    ///
    /// The value signal is zipped into the font signal rather than handed to
    /// the font as a modifier signal, so a change of the value re-emits
    /// [`TextConfig::content`] and the backend lays the text out again.
    fn map_font<T: Clone + 'static>(self, value: Computed<T>, apply: fn(Font, T) -> Font) -> Self {
        self.map_config(move |mut config| {
            config.font = config
                .font
                .zip(&value)
                .map(move |(font, value)| apply(font, value))
                .computed();
            config
        })
    }

    /// Applies a font over this text's font.
    ///
    /// The font merges instead of replacing: a slot such as [`Self::body`]
    /// replaces the slot and keeps the bold, size and weight already set, on
    /// the text and on each of its runs, so `.bold(true).body()` and
    /// `.body().bold(true)` are the same text. See
    /// [`Font::inherit`](crate::font::Font::inherit).
    pub fn font(self, font: impl IntoSignal<Font>) -> Self {
        self.map_font(font.into_signal().computed(), |base, font| {
            font.inherit(&base)
        })
    }

    /// Sets the font size, keeping the font's slot; see
    /// [`Font::font_size`](crate::font::Font::font_size).
    pub fn font_size(self, size: impl IntoSignal<f64>) -> Self {
        #[allow(clippy::cast_possible_truncation)]
        let size = size.into_signal().map(|s| s as f32).computed();
        self.map_font(size, Font::font_size)
    }

    /// Sets the font weight, keeping the font's slot; see
    /// [`Font::weight`](crate::font::Font::weight).
    pub fn weight(self, weight: impl IntoSignal<FontWeight>) -> Self {
        self.map_font(weight.into_signal().computed(), |font, weight| {
            font.weight(weight)
        })
    }

    /// Applies a strikethrough to the text.
    pub fn strikethrough(self, strikethrough: impl IntoSignal<bool>) -> Self {
        let strikethrough = strikethrough.into_signal();
        self.map_config(move |mut config| {
            config.content = config
                .content
                .zip(&strikethrough)
                .map(|(content, strikethrough)| content.strikethrough(strikethrough))
                .computed();
            config
        })
    }

    /// Applies an underline to the text.
    pub fn underline(self, underline: impl IntoSignal<bool>) -> Self {
        let underline = underline.into_signal();
        self.map_config(move |mut config| {
            config.content = config
                .content
                .zip(&underline)
                .map(|(content, underline)| content.underline(underline))
                .computed();
            config
        })
    }

    /// Sets the text color.
    ///
    /// Accepts any [`IntoSignal<Color>`] source: a static `Color` literal,
    /// `Computed<Color>`, `Binding<Color>`, or any other `Signal<Output =
    /// Color>`. The styled-content pipeline subscribes to the signal so a
    /// changing binding re-emits the colored content automatically.
    pub fn color(self, color: impl IntoSignal<Color>) -> Self {
        let color = color.into_signal();
        self.map_config(move |mut config| {
            config.content = config
                .content
                .zip(&color)
                .map(|(content, color)| content.foreground(color))
                .computed();
            config
        })
    }

    /// Sets the background color for the text.
    pub fn background_color(self, color: impl IntoSignal<Color>) -> Self {
        let color = color.into_signal();
        self.map_config(move |mut config| {
            config.content = config
                .content
                .zip(&color)
                .map(|(content, color)| content.background_color(color))
                .computed();
            config
        })
    }

    /// Sets the paragraph alignment for multiline text layout.
    pub fn text_align(self, alignment: impl IntoSignal<HorizontalAlignment>) -> Self {
        let alignment = alignment.into_signal().computed();
        self.map_config(move |mut config| {
            config.paragraph_alignment = alignment.clone();
            config
        })
    }

    /// Caps the text at `limit` laid-out lines — `SwiftUI`'s `lineLimit`.
    ///
    /// Pass a plain count like `.line_limit(1)`, `NonZeroUsize::new(n)` or a
    /// `NonZeroUsize` for a fixed cap, or a reactive signal producing
    /// `Option<NonZeroUsize>` to toggle truncation in place without
    /// rebuilding the view; [`Self::unlimited_lines`] removes the limit. A
    /// zero or negative count panics when the limit is read. Text past the
    /// limit is truncated at the last visible line, with a trailing ellipsis
    /// where the backend's native text machinery provides one.
    pub fn line_limit(self, limit: impl IntoNonZeroUsizeSignal) -> Self {
        let limit = limit.into_non_zero_usize_signal();
        self.map_config(move |mut config| {
            config.line_limit = limit.clone();
            config.has_explicit_line_limit = true;
            config
        })
    }

    /// Removes the line cap so the text wraps without truncation.
    ///
    /// The removal is explicit, like any [`Self::line_limit`]: a later
    /// [`Self::default_line_limit`] cannot restore a cap.
    pub fn unlimited_lines(self) -> Self {
        self.line_limit(None::<NonZeroUsize>)
    }

    /// Caps the text at `limit` lines only when the author set no explicit
    /// limit of their own.
    ///
    /// This is how a control applies its platform baseline — a button label
    /// stays one truncated line — without overruling a deliberate
    /// [`Self::line_limit`] from the application.
    pub fn default_line_limit(self, limit: NonZeroUsize) -> Self {
        self.map_config(move |mut config| {
            if !config.has_explicit_line_limit {
                config.line_limit = Computed::constant(Some(limit));
            }
            config
        })
    }

    /// Asks for the platform's bold face of the font when `bold` is `true`,
    /// which each backend resolves from its platform's definition;
    /// [`Self::weight`] with [`FontWeight::Bold`] is an exact weight of 700
    /// instead. Text with no font or text style takes the platform's plain
    /// bold (Bold on macOS), while a text style takes its own bold (`.body()`
    /// is Semibold on macOS). See [`Font::bold`](crate::font::Font::bold).
    pub fn bold(self, bold: impl IntoSignal<bool>) -> Self {
        self.map_font(bold.into_signal().computed(), Font::bold)
    }

    /// Asks for the platform's fixed-pitch face when `monospaced` is `true`,
    /// keeping the font's slot, size and weight.
    pub fn monospaced(self, monospaced: impl IntoSignal<bool>) -> Self {
        self.map_font(monospaced.into_signal().computed(), Font::monospaced)
    }

    /// Sets the italic style.
    pub fn italic(self, is_italic: impl IntoSignal<bool>) -> Self {
        let is_italic = is_italic.into_signal();
        self.map_config(move |mut config| {
            config.content = config
                .content
                .zip(&is_italic)
                .map(|(content, is_italic)| content.italic(is_italic))
                .computed();
            config
        })
    }

    /// Controls whether the user can select and copy this text without editing it.
    ///
    /// An explicit leaf call overrides any enclosing [`TextSelectable`] scope.
    /// Defaults to `false` when neither a scope nor a leaf override is present.
    pub fn selectable(mut self, selectable: impl IntoSignal<bool>) -> Self {
        self.selectable = Some(selectable.into_signal().computed());
        self
    }
}

macro_rules! impl_text_font {
    ($(($name:ident, $value:expr)),+) => {
        $(
            impl Text {
                #[doc = concat!("Applies the `", stringify!($name), "` text style preset, keeping the bold, size and weight already set; see [`Self::font`].")]
                pub fn $name(self) -> Self {
                    self.font($value)
                }
            }
        )+
    };
}

impl_text_font!(
    (body, crate::font::Body),
    (title, crate::font::Title),
    (headline, crate::font::Headline),
    (subheadline, crate::font::Subheadline),
    (caption, crate::font::Caption),
    (footnote, crate::font::Footnote)
);

/// Creates semantic text using the default conversion rules for the provided content.
pub fn text(text: impl IntoText) -> Text {
    Text::new(text)
}

impl View for Text {
    fn body(self, env: &Environment) -> impl View {
        let config = match self.kind {
            TextKind::Raw(config) => config,
            TextKind::Signal { resolver } => flatten_config(&resolver(env)),
        };
        RawText(Self::apply_selectable(
            config,
            self.selectable.as_ref(),
            env,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::FontDesign;
    use waterui_locale::{TranslationCatalog, locales};

    #[test]
    fn text_align_updates_paragraph_alignment_signal() {
        let text =
            Text::computed(StyledStr::plain("hello")).text_align(HorizontalAlignment::Trailing);
        assert_eq!(
            text.paragraph_alignment().snapshot(),
            HorizontalAlignment::Trailing
        );
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "Text::content() is only available for raw text")
    )]
    fn the_content_of_localized_text_resolves_in_an_empty_environment() {
        let text: Text = Computed::constant("greeting").into();
        assert_eq!(text.content().snapshot().to_plain(), "greeting");
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "Text::paragraph_alignment() is only available for raw text")
    )]
    fn the_alignment_of_localized_text_resolves_in_an_empty_environment() {
        let text: Text = Computed::constant("greeting").into();
        assert_eq!(
            text.paragraph_alignment().snapshot(),
            HorizontalAlignment::Leading
        );
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "cannot cross FFI directly"))]
    fn localized_text_converted_without_an_environment_resolves_in_an_empty_one() {
        let text: Text = Computed::constant("greeting").into();
        assert_eq!(
            text.into_config_without_env()
                .content()
                .snapshot()
                .to_plain(),
            "greeting"
        );
    }

    #[test]
    fn computed_static_str_resolves_through_i18n_catalog() {
        let env = test_env();
        let text: Text = Computed::constant("greeting").into();

        assert_eq!(resolved_plain(&text, &env), "Hello");
    }

    #[test]
    fn resolved_text_switches_with_outer_signal() {
        let env = test_env();
        let key = Binding::container("greeting");
        let text: Text = key.clone().into();
        let content = text.resolve(&env).content;

        assert_eq!(content.snapshot().to_plain(), "Hello");
        key.set("farewell");
        assert_eq!(content.snapshot().to_plain(), "Goodbye");
    }

    #[test]
    fn add_supports_computed_into_text_rhs() {
        let env = test_env();
        let text = Text::verbatim("Hi ") + Computed::constant("greeting");

        assert_eq!(resolved_plain(&text, &env), "Hi Hello");
    }

    #[test]
    fn add_assign_supports_localized_rhs() {
        let env = test_env();
        let mut text = Text::verbatim("Hi ");
        text += "greeting";

        assert_eq!(resolved_plain(&text, &env), "Hi Hello");
    }

    fn first_resolved_font(text: &Text, env: &Environment) -> crate::font::ResolvedFont {
        let content = text.resolve(env).content().snapshot();
        let (_, style) = content.chunks().first().expect("one chunk").clone();
        style.get_font().resolve(env).snapshot()
    }

    fn type_scale_env() -> Environment {
        use crate::font::{Body, Caption, ResolvedFont, Title};
        use waterui_core::env::Store;
        let mut env = test_env();
        env.insert(Store::<Body, _>::new(Computed::constant(
            ResolvedFont::new(16.0, FontWeight::Normal),
        )));
        env.insert(Store::<Title, _>::new(Computed::constant(
            ResolvedFont::new(22.0, FontWeight::Normal),
        )));
        env.insert(Store::<Caption, _>::new(Computed::constant(
            ResolvedFont::new(12.0, FontWeight::Normal),
        )));
        env
    }

    #[test]
    fn preset_after_bold_keeps_bold() {
        let env = type_scale_env();
        let font = first_resolved_font(&Text::verbatim("x").bold(true).body(), &env);
        assert!(font.bold(), "text(..).bold(true).body() must stay bold");
        assert!((font.size() - 16.0).abs() < f32::EPSILON);
    }

    #[test]
    fn preset_after_size_keeps_size() {
        let env = type_scale_env();
        let font = first_resolved_font(&Text::verbatim("x").font_size(40.0).title(), &env);
        assert!(
            (font.size() - 40.0).abs() < f32::EPSILON,
            "text(..).font_size(40).title() must keep size 40, got {}",
            font.size()
        );
    }

    #[test]
    fn preset_after_markdown_strong_keeps_bold() {
        let env = type_scale_env();
        let text = Text::new(StyledStr::from_markdown("**hi**")).caption();
        let font = first_resolved_font(&text, &env);
        assert!(font.bold(), "strong lost by .caption()");
        assert!((font.size() - 12.0).abs() < f32::EPSILON);
    }

    /// A preset and a modifier set the same font in either order.
    #[test]
    fn preset_and_modifiers_commute() {
        let env = type_scale_env();
        let pairs = [
            (
                Text::verbatim("x").bold(true).body(),
                Text::verbatim("x").body().bold(true),
            ),
            (
                Text::verbatim("x").weight(FontWeight::Light).title(),
                Text::verbatim("x").title().weight(FontWeight::Light),
            ),
        ];
        for (lhs, rhs) in pairs {
            let (lhs, rhs) = (
                first_resolved_font(&lhs, &env),
                first_resolved_font(&rhs, &env),
            );
            assert_eq!(lhs.bold(), rhs.bold());
            assert_eq!(lhs.weight(), rhs.weight());
            assert!((lhs.size() - rhs.size()).abs() < f32::EPSILON);
            assert_eq!(lhs.unstyled(), rhs.unstyled());
        }
    }

    /// A size signal re-emits the content, so a backend that watches only the
    /// content lays the text out at the new size.
    #[test]
    fn size_signal_re_emits_content() {
        let env = type_scale_env();
        let size = Binding::container(20.0_f64);
        let content = Text::verbatim("x")
            .font_size(size.clone())
            .body()
            .resolve(&env)
            .content();
        let emitted = Rc::new(core::cell::Cell::new(0_u32));
        let _guard = content.watch({
            let emitted = emitted.clone();
            move |_| emitted.set(emitted.get() + 1)
        });

        size.set(40.0);
        assert_eq!(emitted.get(), 1);
        let (_, style) = content.snapshot().chunks()[0].clone();
        let font = style.get_font().resolve(&env).snapshot();
        assert!((font.size() - 40.0).abs() < f32::EPSILON);
    }

    /// Each operand of a sum keeps its own font, and a font set on the sum
    /// reaches the operands that set none.
    #[test]
    fn concatenation_keeps_each_operand_font() {
        let env = type_scale_env();
        let text = (Text::verbatim("a").bold(true) + Text::verbatim("b").title()).caption();
        let content = text.resolve(&env).content().snapshot();
        let fonts: alloc::vec::Vec<_> = content
            .chunks()
            .iter()
            .map(|(_, style)| style.get_font().resolve(&env).snapshot())
            .collect();
        assert!(fonts[0].bold());
        assert!((fonts[0].size() - 12.0).abs() < f32::EPSILON);
        assert!(!fonts[1].bold());
        assert!((fonts[1].size() - 22.0).abs() < f32::EPSILON);
    }

    #[test]
    fn boolean_trait_modifiers_accept_literals_and_reactive_signals() {
        let env = type_scale_env();
        let bold = Binding::bool(false);
        let monospaced = Binding::bool(false);
        let italic = Binding::bool(false);
        let underline = Binding::bool(false);
        let strikethrough = Binding::bool(false);

        let content = Text::verbatim("todo")
            .bold(bold.clone())
            .monospaced(monospaced.clone())
            .italic(italic.clone())
            .underline(underline.clone())
            .strikethrough(strikethrough.clone())
            .resolve(&env)
            .content();

        let style = content.snapshot().chunks()[0].1.clone();
        let font = style.get_font().resolve(&env).snapshot();
        assert!(!font.bold());
        assert_eq!(font.design(), FontDesign::Default);
        assert!(!style.get_italic());
        assert!(!style.get_underline());
        assert!(!style.get_strikethrough());

        bold.set(true);
        monospaced.set(true);
        italic.set(true);
        underline.set(true);
        strikethrough.set(true);

        let style = content.snapshot().chunks()[0].1.clone();
        let font = style.get_font().resolve(&env).snapshot();
        assert!(font.bold());
        assert_eq!(font.design(), FontDesign::Monospaced);
        assert!(style.get_italic());
        assert!(style.get_underline());
        assert!(style.get_strikethrough());

        // Literals compile identically for all five modifiers.
        let literal = Text::verbatim("done")
            .bold(true)
            .monospaced(true)
            .italic(true)
            .underline(true)
            .strikethrough(true)
            .resolve(&env)
            .content()
            .snapshot();
        let style = &literal.chunks()[0].1;
        assert!(style.get_font().resolve(&env).snapshot().bold());
        assert_eq!(
            style.get_font().resolve(&env).snapshot().design(),
            FontDesign::Monospaced
        );
        assert!(style.get_italic());
        assert!(style.get_underline());
        assert!(style.get_strikethrough());
    }

    #[test]
    fn line_limit_accepts_reactive_signal() {
        let env = test_env();
        let expanded = Binding::bool(false);
        let text = Text::verbatim("body").line_limit(expanded.select(None, NonZeroUsize::new(3)));
        let config = text.resolve(&env);

        assert_eq!(config.line_limit().snapshot(), NonZeroUsize::new(3));
        expanded.set(true);
        assert_eq!(config.line_limit().snapshot(), None);
        expanded.set(false);
        assert_eq!(config.line_limit().snapshot(), NonZeroUsize::new(3));
    }

    #[test]
    fn unlimited_lines_is_not_overridden_by_default() {
        let env = test_env();
        let explicit = Text::verbatim("body")
            .line_limit(1)
            .unlimited_lines()
            .default_line_limit(NonZeroUsize::MIN);
        assert_eq!(explicit.resolve(&env).line_limit().snapshot(), None);

        let defaulted = Text::verbatim("body").default_line_limit(NonZeroUsize::MIN);
        assert_eq!(
            defaulted.resolve(&env).line_limit().snapshot(),
            Some(NonZeroUsize::MIN)
        );
    }

    /// Plain counts, a typed `usize` and `NonZeroUsize` all resolve to the
    /// same config a signal produces.
    #[test]
    fn line_limit_accepts_plain_counts_and_nonzero() {
        let env = test_env();
        let resolved = |text: Text| text.resolve(&env).line_limit().snapshot();

        assert_eq!(
            resolved(Text::verbatim("a").line_limit(1)),
            NonZeroUsize::new(1)
        );
        assert_eq!(
            resolved(Text::verbatim("a").line_limit(3)),
            NonZeroUsize::new(3)
        );

        let typed: usize = 2;
        assert_eq!(
            resolved(Text::verbatim("a").line_limit(typed)),
            NonZeroUsize::new(2)
        );

        let nonzero = NonZeroUsize::new(4).expect("4 is non-zero");
        assert_eq!(
            resolved(Text::verbatim("a").line_limit(nonzero)),
            Some(nonzero)
        );
    }

    /// Combinator chains — `map`, `distinct`, `cached` — convert by value.
    #[test]
    fn line_limit_accepts_chained_integer_signal() {
        let env = test_env();
        let source = Binding::container(1usize);
        let text = Text::verbatim("a").line_limit(source.map(|v| v + 1).distinct().cached());
        let config = text.resolve(&env);

        assert_eq!(config.line_limit().snapshot(), NonZeroUsize::new(2));
        source.set(3);
        assert_eq!(config.line_limit().snapshot(), NonZeroUsize::new(4));
    }

    /// A generic `Signal<Output = Option<NonZeroUsize>>` source works through
    /// the trait bound directly.
    #[test]
    fn line_limit_accepts_generic_option_signal() {
        fn title(source: impl Signal<Output = Option<NonZeroUsize>>) -> Text {
            Text::verbatim("a").line_limit(source)
        }

        let env = test_env();
        let limit = Binding::container(NonZeroUsize::new(2));
        let config = title(limit.clone()).resolve(&env);
        assert_eq!(config.line_limit().snapshot(), NonZeroUsize::new(2));
        limit.set(None);
        assert_eq!(config.line_limit().snapshot(), None);
    }

    /// `line_limit(0)` is invalid: the conversion panics when the limit is
    /// read.
    #[test]
    #[should_panic(expected = "line_limit requires a positive count")]
    fn line_limit_zero_panics() {
        let env = test_env();
        let _ = Text::verbatim("a")
            .line_limit(0)
            .resolve(&env)
            .line_limit()
            .snapshot();
    }

    #[test]
    fn selectable_defaults_to_false_and_inherits_scope_with_leaf_override() {
        let env = test_env();
        assert!(
            !Text::verbatim("id-001")
                .resolve(&env)
                .selectable()
                .snapshot()
        );
        assert!(
            !Text::localized("greeting")
                .resolve(&env)
                .selectable()
                .snapshot()
        );

        // Subtree scope makes both verbatim and localized text selectable.
        let mut scoped_env = env.clone();
        TextSelectable::new(true).install(&mut scoped_env);
        assert!(
            Text::verbatim("id-001")
                .resolve(&scoped_env)
                .selectable()
                .snapshot()
        );
        assert!(
            Text::localized("greeting")
                .resolve(&scoped_env)
                .selectable()
                .snapshot()
        );

        // Explicit leaf `.selectable(false)` overrides an enclosing `true` scope.
        assert!(
            !Text::verbatim("id-001")
                .selectable(false)
                .resolve(&scoped_env)
                .selectable()
                .snapshot()
        );
        assert!(
            !Text::localized("greeting")
                .selectable(false)
                .resolve(&scoped_env)
                .selectable()
                .snapshot()
        );

        // Explicit leaf `.selectable(true)` works without any scope.
        assert!(
            Text::verbatim("id-001")
                .selectable(true)
                .resolve(&env)
                .selectable()
                .snapshot()
        );

        // Reactive scope signal updates resolved config in place.
        let scope_flag = Binding::bool(false);
        let mut reactive_env = env;
        TextSelectable::new(scope_flag.clone()).install(&mut reactive_env);
        let inherited = Text::verbatim("err").resolve(&reactive_env);
        let overridden = Text::verbatim("err")
            .selectable(false)
            .resolve(&reactive_env);
        assert!(!inherited.selectable().snapshot());
        assert!(!overridden.selectable().snapshot());
        scope_flag.set(true);
        assert!(inherited.selectable().snapshot());
        assert!(!overridden.selectable().snapshot());

        // Reactive leaf signal overrides scope dynamically.
        let leaf_flag = Binding::bool(false);
        let leaf_config = Text::verbatim("err")
            .selectable(leaf_flag.clone())
            .resolve(&scoped_env);
        assert!(!leaf_config.selectable().snapshot());
        leaf_flag.set(true);
        assert!(leaf_config.selectable().snapshot());
    }

    #[test]
    fn signal_text_preserves_inner_leaf_selectable_override_inside_scope() {
        let mut scoped_env = test_env();
        TextSelectable::new(true).install(&mut scoped_env);

        let inner = Binding::container(Text::verbatim("locked").selectable(false));
        let config = Text::new(inner.clone()).resolve(&scoped_env);
        assert!(!config.selectable().snapshot());

        inner.set(Text::verbatim("inherited"));
        assert!(config.selectable().snapshot());
    }

    #[test]
    fn constant_sources_preserve_raw_and_localized_representations() {
        let env = test_env();

        // Owned strings and styled strings must stay on `TextKind::Raw`
        // (direct `.content()` succeeds without contract violation).
        assert_eq!(
            Text::new(String::from("greeting"))
                .content()
                .snapshot()
                .to_plain(),
            "greeting"
        );
        assert_eq!(
            Text::new(Str::from("greeting"))
                .content()
                .snapshot()
                .to_plain(),
            "greeting"
        );
        assert_eq!(
            Text::new(StyledStr::plain("greeting"))
                .content()
                .snapshot()
                .to_plain(),
            "greeting"
        );

        // Static string literals still resolve through `TranslationCatalog`.
        assert_eq!(resolved_plain(&Text::new("greeting"), &env), "Hello");
    }

    #[test]
    fn arbitrary_derived_signals_satisfy_into_text_without_computed() {
        let env = test_env();

        // `map` signal producing `String`
        let count = Binding::i32(1);
        let mapped = text(count.map(|n| alloc::format!("Items: {n}")));
        let mapped_content = mapped.resolve(&env).content;
        assert_eq!(mapped_content.snapshot().to_plain(), "Items: 1");
        count.set(4);
        assert_eq!(mapped_content.snapshot().to_plain(), "Items: 4");

        // `zip().map()` signal producing `Text`
        let first = Binding::container(Str::from("Ada"));
        let second = Binding::container(Str::from("Lovelace"));
        let zipped = text(
            first
                .zip(&second)
                .map(|(a, b)| Text::verbatim(alloc::format!("{a} {b}")).bold(true)),
        );
        let zipped_content = zipped.resolve(&env).content;
        assert_eq!(zipped_content.snapshot().to_plain(), "Ada Lovelace");
        first.set(Str::from("Grace"));
        assert_eq!(zipped_content.snapshot().to_plain(), "Grace Lovelace");

        // `select` over `&'static str` keys resolves through `TranslationCatalog`
        let flag = Binding::bool(true);
        let selected = text(flag.select("greeting", "farewell"));
        let selected_content = selected.resolve(&env).content;
        assert_eq!(selected_content.snapshot().to_plain(), "Hello");
        flag.set(false);
        assert_eq!(selected_content.snapshot().to_plain(), "Goodbye");

        // `nami::s!` macro signal works directly
        let formatted = text(nami::s!("Count={count}"));
        let formatted_content = formatted.resolve(&env).content;
        assert_eq!(formatted_content.snapshot().to_plain(), "Count=4");
        count.set(9);
        assert_eq!(formatted_content.snapshot().to_plain(), "Count=9");
    }

    fn test_env() -> Environment {
        let mut env = Environment::new();
        env.insert(locales::EN);
        env.insert(
            TranslationCatalog::new()
                .add_toml(locales::EN, "greeting = \"Hello\"\nfarewell = \"Goodbye\"")
                .expect("test catalog must parse"),
        );
        env
    }

    fn resolved_plain(text: &Text, env: &Environment) -> String {
        text.resolve(env).content.snapshot().to_plain().to_string()
    }
}
