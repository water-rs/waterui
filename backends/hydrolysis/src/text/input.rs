//! The engine-neutral shaping input.
//!
//! A [`ResolvedTextLayoutInput`] is a fully-resolved, self-contained text
//! layout description: every reactive input (signal values, [`waterui_core::Str`]-backed
//! font families) has been read out and projected into owned data, so shaping
//! it is a pure function of it — which is what makes the content-keyed layout
//! cache correct. Resolving reads the [`Environment`] and reactive signals,
//! so it must run on the main thread; the resolved value is `Send` and can be
//! shaped on any thread.

use core::hash::{Hash, Hasher};
use core::ops::Range;
use std::sync::Arc;

use nami::Signal;
use rustc_hash::FxHasher;
use waterui_controls::theme;
use waterui_core::Environment;
use waterui_core::layout::HorizontalAlignment;
use waterui_graphics::color::Color;
use waterui_layout::layout_direction;
use waterui_text::font::FontWeight as TextFontWeight;
use waterui_text::styled::{Style as TextStyle, StyledStr};

use crate::renderer::working_color_to_rgba8;

/// A fully-resolved, self-contained text layout description.
///
/// Every reactive input (signal values, [`waterui_core::Str`]-backed font families) has been
/// read out and projected into owned data, so shaping this input is a pure
/// function of it — which is what makes the content-keyed cache correct.
pub struct ResolvedTextLayoutInput {
    pub(in crate::text) plain: String,
    pub(in crate::text) spans: Vec<(Range<usize>, ResolvedTextStyleSpec)>,
    pub(in crate::text) default_font: ResolvedFontSpec,
    pub(in crate::text) default_brush: [u8; 4],
    pub(in crate::text) locale: String,
    pub(in crate::text) alignment: HorizontalAlignment,
    pub(in crate::text) right_to_left: bool,
    /// This input's width-independent cache identity, built with the input.
    pub(in crate::text) identity: Arc<TextLayoutIdentity>,
}

impl ResolvedTextLayoutInput {
    /// `true` when the text is empty — an empty input shapes to the engine's
    /// empty layout without touching the cache.
    pub(in crate::text) const fn is_empty(&self) -> bool {
        self.plain.is_empty()
    }

    pub(in crate::text) fn cache_key(&self, max_width: Option<f32>) -> TextLayoutCacheKey {
        TextLayoutCacheKey {
            max_lines: None,
            identity: Arc::clone(&self.identity),
            max_width: max_width.map(f32::to_bits),
        }
    }

    /// The spans that paint a background, as `(range, colour)` pairs — the
    /// background contract a layout carries out of the input it was shaped
    /// from.
    #[cfg(hydrolysis_cherenkov)]
    pub(in crate::text) fn background_spans(&self) -> Box<[(Range<usize>, [u8; 4])]> {
        self.spans
            .iter()
            .filter_map(|(range, style)| style.background.map(|colour| (range.clone(), colour)))
            .collect()
    }

    /// The same shaping defaults respelled over different text — how the
    /// ellipsis probe and each truncated re-shape mint their inputs.
    #[cfg(hydrolysis_cherenkov)]
    pub(in crate::text) fn respell(
        &self,
        plain: String,
        spans: Vec<(Range<usize>, ResolvedTextStyleSpec)>,
    ) -> Self {
        let alignment_id = self.alignment.stable_id();
        let identity = Arc::new(TextLayoutIdentity::new(
            plain.clone(),
            spans
                .iter()
                .map(|(range, style)| span_cache_key(range, style))
                .collect(),
            text_layout_font_cache_key(&self.default_font),
            self.default_brush,
            self.locale.clone(),
            TextLayoutAlignmentCacheKey {
                low: alignment_id.low(),
                high: alignment_id.high(),
                right_to_left: self.right_to_left,
            },
        ));
        Self {
            plain,
            spans,
            default_font: self.default_font.clone(),
            default_brush: self.default_brush,
            locale: self.locale.clone(),
            alignment: self.alignment,
            right_to_left: self.right_to_left,
            identity,
        }
    }
}

/// `Send` projection of a resolved font (the `!Send` [`waterui_core::Str`] family is copied
/// into an owned [`String`]).
#[derive(Clone)]
pub(in crate::text) struct ResolvedFontSpec {
    pub(in crate::text) size: f32,
    /// The weight the run is shaped at, on the CSS 1–1000 scale, with the
    /// platform bold trait already resolved ([`shaped_weight`]).
    pub(in crate::text) weight: u16,
    pub(in crate::text) line_height: Option<f32>,
    pub(in crate::text) letter_spacing: f32,
    pub(in crate::text) family: Option<String>,
}

/// `Send` projection of a resolved text run style.
#[derive(Clone)]
pub(in crate::text) struct ResolvedTextStyleSpec {
    pub(in crate::text) font: ResolvedFontSpec,
    pub(in crate::text) foreground: Option<[u8; 4]>,
    pub(in crate::text) background: Option<[u8; 4]>,
    pub(in crate::text) italic: bool,
    pub(in crate::text) underline: bool,
    pub(in crate::text) strikethrough: bool,
}

/// Reads the reactive signals a text layout depends on, separating
/// layout-affecting inputs from paint-only inputs so callers can subscribe with
/// the matching invalidation granularity.
pub trait TextSignalReader {
    /// Reads a layout-affecting signal (run font, default font, locale, or
    /// layout direction).
    fn read_layout<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static;

    /// Reads a paint-only signal (run foreground colour, run background colour,
    /// or default foreground brush).
    fn read_paint<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static;
}

/// Non-subscribing reader for one-shot callers outside a reactive renderer pass
/// (canvas text registration and standalone unit tests).
struct SnapshotTextSignals;

impl TextSignalReader for SnapshotTextSignals {
    fn read_layout<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        signal.snapshot()
    }

    fn read_paint<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        signal.snapshot()
    }
}

/// Resolve a [`StyledStr`] into a `Send` [`ResolvedTextLayoutInput`].
///
/// Reads the environment and reactive signals without subscribing to them, so
/// it must run on the main thread. Renderer layout and flush paths go through
/// [`resolve_text_layout_input_with`] to observe the resolved signals.
pub fn resolve_text_layout_input(
    styled: &StyledStr,
    alignment: HorizontalAlignment,
    env: &Environment,
) -> ResolvedTextLayoutInput {
    resolve_text_layout_input_with(&mut SnapshotTextSignals, styled, alignment, env)
}

/// Resolve a [`StyledStr`] into a `Send` [`ResolvedTextLayoutInput`], reading
/// every reactive font, colour, locale and layout-direction signal through
/// `reader`.
pub fn resolve_text_layout_input_with<R: TextSignalReader>(
    reader: &mut R,
    styled: &StyledStr,
    alignment: HorizontalAlignment,
    env: &Environment,
) -> ResolvedTextLayoutInput {
    let mut plain = String::new();
    let mut spans = Vec::with_capacity(styled.chunks().len());
    for (chunk, style) in styled.chunks() {
        let start = plain.len();
        plain.push_str(chunk.as_str());
        let end = plain.len();
        spans.push((start..end, resolve_text_style_with(reader, style, env)));
    }

    let default_font =
        font_spec(&reader.read_layout(&waterui_text::font::Font::default().resolve(env)));
    let default_brush = default_text_brush_with(reader, env);
    let locale = text_layout_locale_with(reader, env);
    let right_to_left = reader
        .read_layout(&layout_direction(env))
        .is_right_to_left();
    let alignment_id = alignment.stable_id();
    let identity = Arc::new(TextLayoutIdentity::new(
        plain.clone(),
        spans
            .iter()
            .map(|(range, style)| span_cache_key(range, style))
            .collect(),
        text_layout_font_cache_key(&default_font),
        default_brush,
        locale.clone(),
        TextLayoutAlignmentCacheKey {
            low: alignment_id.low(),
            high: alignment_id.high(),
            right_to_left,
        },
    ));
    ResolvedTextLayoutInput {
        plain,
        spans,
        default_font,
        default_brush,
        locale,
        alignment,
        right_to_left,
        identity,
    }
}

pub(in crate::text) fn span_cache_key(
    range: &Range<usize>,
    style: &ResolvedTextStyleSpec,
) -> TextLayoutSpanCacheKey {
    TextLayoutSpanCacheKey {
        start: range.start,
        end: range.end,
        font: text_layout_font_cache_key(&style.font),
        foreground: style.foreground,
        background: style.background,
        italic: style.italic,
        underline: style.underline,
        strikethrough: style.strikethrough,
    }
}

pub(in crate::text) fn font_spec(font: &waterui_text::font::ResolvedFont) -> ResolvedFontSpec {
    ResolvedFontSpec {
        size: font.size(),
        weight: shaped_weight(font),
        line_height: font.line_height(),
        letter_spacing: font.letter_spacing(),
        family: font.family().map(ToString::to_string),
    }
}

fn resolve_text_style_with<R: TextSignalReader>(
    reader: &mut R,
    style: &TextStyle,
    env: &Environment,
) -> ResolvedTextStyleSpec {
    ResolvedTextStyleSpec {
        font: font_spec(&reader.read_layout(&style.get_font().resolve(env))),
        foreground: style
            .get_foreground()
            .map(|color| working_color_to_rgba8(reader.read_paint(&color.resolve(env)))),
        background: style
            .get_background()
            .map(|color| working_color_to_rgba8(reader.read_paint(&color.resolve(env)))),
        italic: style.get_italic(),
        underline: style.get_underline(),
        strikethrough: style.get_strikethrough(),
    }
}

fn default_text_brush_with<R: TextSignalReader>(reader: &mut R, env: &Environment) -> [u8; 4] {
    let color = theme::installed_color_signal::<theme::color::Foreground>(env).map_or_else(
        || Color::srgb(0, 0, 0).resolve(env).snapshot(),
        |signal| reader.read_paint(&signal),
    );
    working_color_to_rgba8(color)
}

/// The BCP 47 tag the environment's locale resolves to — the language shaping
/// runs under.
fn text_layout_locale_with<R: TextSignalReader>(reader: &mut R, env: &Environment) -> String {
    reader
        .read_layout(&waterui_locale::locale_binding(env))
        .canonical_tag()
}

#[cfg(test)]
pub(in crate::text) fn text_layout_locale(env: &Environment) -> String {
    text_layout_locale_with(&mut SnapshotTextSignals, env)
}

fn text_layout_font_cache_key(font: &ResolvedFontSpec) -> TextLayoutFontCacheKey {
    TextLayoutFontCacheKey {
        size: font.size.to_bits(),
        weight: font.weight,
        line_height: font.line_height.map(f32::to_bits),
        letter_spacing: font.letter_spacing.to_bits(),
        family: font.family.clone(),
    }
}

const fn font_weight(weight: TextFontWeight) -> u16 {
    match weight {
        TextFontWeight::Thin => 100,
        TextFontWeight::UltraLight => 200,
        TextFontWeight::Light => 300,
        TextFontWeight::Normal => 400,
        TextFontWeight::Medium => 500,
        TextFontWeight::SemiBold => 600,
        TextFontWeight::Bold => 700,
        TextFontWeight::UltraBold => 800,
        TextFontWeight::Black => 900,
    }
}

/// The CSS weight a resolved font is shaped at: its weight, or under the
/// platform bold trait the weight its theme declares for the face, else
/// the platform's own bold of its weight ([`platform_bold`]).
fn shaped_weight(font: &waterui_text::font::ResolvedFont) -> u16 {
    let weight = font_weight(font.weight());
    if !font.bold() {
        return weight;
    }
    font.bold_weight()
        .map_or_else(|| platform_bold(weight), font_weight)
}

/// Android's bold of a `weight`: the bold typeface style adds 300 to the
/// base weight, clamped to 1000 (`computeRelativeStyle` in hwui's
/// `Typeface.cpp`), which is what `Typeface.create(base, BOLD)` and a bold
/// `StyleSpan` produce.
#[cfg(target_os = "android")]
const fn platform_bold(weight: u16) -> u16 {
    android_bold(weight)
}

/// The bold of the desktop text stacks Hydrolysis runs beside —
/// `DWRITE_FONT_WEIGHT_BOLD`, `FC_WEIGHT_BOLD` and `PANGO_WEIGHT_BOLD` are
/// all the absolute weight 700, whatever the base weight.
#[cfg(not(target_os = "android"))]
const fn platform_bold(_weight: u16) -> u16 {
    DESKTOP_BOLD
}

/// See [`platform_bold`] on Android.
#[cfg(any(test, target_os = "android"))]
const fn android_bold(weight: u16) -> u16 {
    if weight + 300 > 1000 {
        1000
    } else {
        weight + 300
    }
}

/// See [`platform_bold`] off Android.
#[cfg(any(test, not(target_os = "android")))]
const DESKTOP_BOLD: u16 = 700;

/// Everything that identifies a shaped layout except the width it is fitted to.
///
/// Built once per [`ResolvedTextLayoutInput`] and shared by every width probe of
/// that text: a container measuring one leaf against several proposals then
/// allocates this once instead of once per probe. All fields are owned and
/// `Send`, so the cache can be shared across threads.
#[derive(Debug, Eq)]
pub(in crate::text) struct TextLayoutIdentity {
    text: String,
    spans: Vec<TextLayoutSpanCacheKey>,
    default_font: TextLayoutFontCacheKey,
    default_brush: [u8; 4],
    locale: String,
    alignment: TextLayoutAlignmentCacheKey,
    /// Hash of every field above, computed once at construction. [`Hash`] writes
    /// only this, so a cache probe never re-walks the text and its spans;
    /// equality still compares the fields, so a collision cannot return the
    /// wrong layout.
    hash: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(in crate::text) struct TextLayoutAlignmentCacheKey {
    pub(in crate::text) low: u64,
    pub(in crate::text) high: u64,
    pub(in crate::text) right_to_left: bool,
}

impl TextLayoutIdentity {
    pub(in crate::text) fn new(
        text: String,
        spans: Vec<TextLayoutSpanCacheKey>,
        default_font: TextLayoutFontCacheKey,
        default_brush: [u8; 4],
        locale: String,
        alignment: TextLayoutAlignmentCacheKey,
    ) -> Self {
        let mut hasher = FxHasher::default();
        text.hash(&mut hasher);
        spans.hash(&mut hasher);
        default_font.hash(&mut hasher);
        default_brush.hash(&mut hasher);
        locale.hash(&mut hasher);
        alignment.hash(&mut hasher);
        Self {
            text,
            spans,
            default_font,
            default_brush,
            locale,
            alignment,
            hash: hasher.finish(),
        }
    }
}

impl PartialEq for TextLayoutIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
            && self.text == other.text
            && self.spans == other.spans
            && self.default_font == other.default_font
            && self.default_brush == other.default_brush
            && self.locale == other.locale
            && self.alignment == other.alignment
    }
}

impl Hash for TextLayoutIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

/// Cache key for a shaped layout: what to shape, and how wide.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(in crate::text) struct TextLayoutCacheKey {
    pub(in crate::text) identity: Arc<TextLayoutIdentity>,
    pub(in crate::text) max_width: Option<u32>,
    /// The line limit the layout was shaped to; `None` for an unbounded
    /// layout. A platform-ellipsized layout is not interchangeable with
    /// the unbounded one, so the limit is part of the key.
    pub(in crate::text) max_lines: Option<core::num::NonZeroUsize>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(in crate::text) struct TextLayoutSpanCacheKey {
    pub(in crate::text) start: usize,
    pub(in crate::text) end: usize,
    pub(in crate::text) font: TextLayoutFontCacheKey,
    pub(in crate::text) foreground: Option<[u8; 4]>,
    pub(in crate::text) background: Option<[u8; 4]>,
    pub(in crate::text) italic: bool,
    pub(in crate::text) underline: bool,
    pub(in crate::text) strikethrough: bool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(in crate::text) struct TextLayoutFontCacheKey {
    pub(in crate::text) size: u32,
    pub(in crate::text) weight: u16,
    pub(in crate::text) line_height: Option<u32>,
    pub(in crate::text) letter_spacing: u32,
    pub(in crate::text) family: Option<String>,
}

impl core::fmt::Debug for ResolvedTextLayoutInput {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ResolvedTextLayoutInput")
            .field("text", &self.plain)
            .field("spans", &self.spans.len())
            .field("locale", &self.locale)
            .field("right_to_left", &self.right_to_left)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DESKTOP_BOLD, TextSignalReader, android_bold, resolve_text_layout_input,
        resolve_text_layout_input_with, shaped_weight, text_layout_locale,
    };
    use nami::{Binding, Computed, Signal};
    use waterui_controls::theme;
    use waterui_core::Environment;
    use waterui_core::layout::{HorizontalAlignment, LayoutDirection};
    use waterui_graphics::color::Color;
    use waterui_locale::locales;
    use waterui_text::Text;
    use waterui_text::font::{Body, Font, FontFamily, FontWeight, ResolvedFont};
    use waterui_text::styled::{Style as TextStyle, StyledStr};

    fn resolve(slot: ResolvedFont, font: &Font) -> ResolvedFont {
        let env = Environment::new()
            .store::<Body, nami::Computed<ResolvedFont>>(nami::Computed::constant(slot));
        font.resolve(&env).snapshot()
    }

    /// Android's bold typeface style is relative: 300 over the base weight,
    /// clamped to 1000.
    #[test]
    fn android_bold_adds_300_to_the_base_weight() {
        assert_eq!(android_bold(400), 700);
        assert_eq!(android_bold(500), 800);
        assert_eq!(android_bold(700), 1000);
        assert_eq!(android_bold(900), 1000);
    }

    #[test]
    fn explicit_weight_700_is_exact_and_bold_follows_the_slot_declaration() {
        let slot = ResolvedFont::new(16.0, FontWeight::Medium);
        assert_eq!(
            shaped_weight(&resolve(
                slot.clone(),
                &Font::new(Body).weight(FontWeight::Bold)
            )),
            700
        );
        assert_eq!(shaped_weight(&resolve(slot.clone(), &Font::new(Body))), 500);

        let declared = slot.with_bold_weight(FontWeight::SemiBold);
        assert_eq!(
            shaped_weight(&resolve(declared, &Font::new(Body).bold(true))),
            600
        );
    }

    /// Without a declaration the bold is the host platform's own.
    #[test]
    fn undeclared_bold_is_the_platform_bold() {
        let shaped = shaped_weight(&resolve(
            ResolvedFont::new(16.0, FontWeight::Medium),
            &Font::new(Body).bold(true),
        ));
        if cfg!(target_os = "android") {
            assert_eq!(shaped, android_bold(500));
        } else {
            assert_eq!(shaped, DESKTOP_BOLD);
        }
    }

    #[test]
    fn text_layout_locale_uses_environment_locale() {
        let mut env = Environment::new();
        env.insert(locales::ZH_TW);

        assert_eq!(text_layout_locale(&env), "zh-TW");
    }

    #[test]
    fn text_strikethrough_signal_flows_into_layout_input() {
        let env = Environment::new().store::<Body, Computed<ResolvedFont>>(Computed::constant(
            ResolvedFont::new(16.0, FontWeight::Normal),
        ));
        let done = Binding::bool(false);
        let content = Text::verbatim("done")
            .strikethrough(done.clone())
            .resolve(&env)
            .content();

        let initial =
            resolve_text_layout_input(&content.snapshot(), HorizontalAlignment::Leading, &env);
        assert!(!initial.spans[0].1.strikethrough);

        done.set(true);
        let struck =
            resolve_text_layout_input(&content.snapshot(), HorizontalAlignment::Leading, &env);
        assert!(struck.spans[0].1.strikethrough);
    }

    #[derive(Default)]
    struct CountingSignalReader {
        layout_reads: usize,
        paint_reads: usize,
        layout_dirty: std::rc::Rc<core::cell::Cell<bool>>,
        paint_dirty: std::rc::Rc<core::cell::Cell<bool>>,
        guards: Vec<waterui_core::Retain>,
    }

    impl TextSignalReader for CountingSignalReader {
        fn read_layout<S>(&mut self, signal: &S) -> S::Output
        where
            S: Signal + Clone + 'static,
        {
            self.layout_reads += 1;
            let dirty = std::rc::Rc::clone(&self.layout_dirty);
            self.guards
                .push(waterui_core::Retain::new(signal.watch(move |_| {
                    dirty.set(true);
                })));
            signal.snapshot()
        }

        fn read_paint<S>(&mut self, signal: &S) -> S::Output
        where
            S: Signal + Clone + 'static,
        {
            self.paint_reads += 1;
            let dirty = std::rc::Rc::clone(&self.paint_dirty);
            self.guards
                .push(waterui_core::Retain::new(signal.watch(move |_| {
                    dirty.set(true);
                })));
            signal.snapshot()
        }
    }

    #[test]
    fn resolve_text_layout_input_with_observes_layout_and_paint_signals_separately() {
        let body_slot = Binding::container(ResolvedFont::new(16.0, FontWeight::Normal));
        let fg_slot = Binding::container(
            Color::srgb(10, 20, 30)
                .resolve(&Environment::new())
                .snapshot(),
        );
        let locale = Binding::container(locales::EN_US);
        let direction = Binding::container(LayoutDirection::LeftToRight);

        let mut env = Environment::new();
        theme::install_font_signal::<Body>(&mut env, body_slot.clone().into());
        theme::install_color_signal::<theme::color::Foreground>(&mut env, fg_slot.clone().into());
        env.insert(locale.clone());
        env.insert(direction.clone());

        let run_size = Binding::f32(18.0);
        let run_weight = Binding::container(FontWeight::Normal);
        let run_bold = Binding::bool(false);
        let run_line_height = Binding::f32(24.0);
        let run_letter_spacing = Binding::f32(0.0);
        let run_family = Binding::container(FontFamily::from("sans-serif"));
        let run_foreground = Binding::container(Color::srgb(200, 10, 10));
        let run_background = Binding::container(Color::srgb(10, 200, 10));

        let mut styled = StyledStr::empty();
        styled.push("plain ", TextStyle::new());
        styled.push(
            "styled",
            TextStyle::new()
                .font(
                    Font::default()
                        .font_size(run_size.clone())
                        .weight(run_weight.clone())
                        .bold(run_bold.clone())
                        .line_height(run_line_height.clone())
                        .letter_spacing(run_letter_spacing.clone())
                        .family(run_family.clone()),
                )
                .foreground(Color::from_signal(run_foreground.clone()))
                .background(Color::from_signal(run_background.clone())),
        );

        let mut reader = CountingSignalReader::default();
        let _input = resolve_text_layout_input_with(
            &mut reader,
            &styled,
            HorizontalAlignment::Leading,
            &env,
        );
        // 2 run fonts + default font + locale + layout_direction = 5 layout reads.
        assert_eq!(reader.layout_reads, 5);
        // 1 run foreground + 1 run background + default Foreground slot = 3 paint reads.
        assert_eq!(reader.paint_reads, 3);

        // Paint-only signals must trip paint_dirty without tripping layout_dirty.
        run_foreground.set(Color::srgb(0, 0, 255));
        assert!(reader.paint_dirty.replace(false));
        assert!(!reader.layout_dirty.get());

        run_background.set(Color::srgb(255, 255, 0));
        assert!(reader.paint_dirty.replace(false));
        assert!(!reader.layout_dirty.get());

        fg_slot.set(Color::srgb(90, 90, 90).resolve(&env).snapshot());
        assert!(reader.paint_dirty.replace(false));
        assert!(!reader.layout_dirty.get());

        // Layout-affecting signals must trip layout_dirty without tripping paint_dirty.
        for trigger in [
            Box::new(move || run_size.set(28.0)) as Box<dyn FnOnce()>,
            Box::new(move || run_weight.set(FontWeight::Bold)),
            Box::new(move || run_bold.set(true)),
            Box::new(move || run_line_height.set(36.0)),
            Box::new(move || run_letter_spacing.set(3.0)),
            Box::new(move || run_family.set(FontFamily::from("monospace"))),
            Box::new(move || body_slot.set(ResolvedFont::new(22.0, FontWeight::Medium))),
            Box::new(move || locale.set(locales::ZH_TW)),
            Box::new(move || direction.set(LayoutDirection::RightToLeft)),
        ] {
            trigger();
            assert!(reader.layout_dirty.replace(false));
            assert!(!reader.paint_dirty.get());
        }
    }
}
