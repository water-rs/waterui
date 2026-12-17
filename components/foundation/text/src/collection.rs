//! The one font collection an application draws text with.
//!
//! The font database behind it — every face the process can reach — is
//! expensive to build and to keep: a page with a dozen formulas used to run a
//! dozen independent font enumerations and hold a dozen collections alive,
//! because each component built its own.
//!
//! So the collection is a resource the *host* owns, exactly like the theme's
//! font slots: whoever drives the event loop installs one into the root
//! [`Environment`] at startup, and every component that draws text itself
//! reads it back out with [`FontCollection::from_env`]. A component that
//! finds none installed reports a contract violation naming the host's
//! responsibility — it does not quietly build a second collection, because
//! that is the defect this module exists to remove.
//!
//! What a component reads is semantic: family discovery
//! ([`FontCollection::has_family`], [`FontCollection::families`]), the faces
//! registered under a family name ([`FontCollection::faces`], each a
//! [`FontFace`] carrying shared [`FontBytes`] and its collection index), high-level
//! shaping against a [`ResolvedFont`] ([`FontCollection::shape`]), or
//! low-level shaping with explicit fallback stacks, OpenType features,
//! variations, per-range overrides, clusters, synthesis flags, and line metrics
//! ([`FontCollection::shape_request`]). Hosts that own a font stack implement
//! [`FontProvider`] and install a collection through
//! [`FontCollection::from_provider`]; no font-engine type appears in this API.
//!
//! # Ownership
//!
//! `WaterUI` is a main-thread UI framework and a host's font database is not
//! required to be `Sync`, so [`FontCollection`] is shared on the UI thread via
//! `Rc`. A face's [`FontBytes`] is `Send + Sync`, so a component may hand a
//! face's bytes to a worker thread that rasterizes or subsets it.

#[cfg(feature = "system-fonts")]
use alloc::borrow::{Cow, ToOwned};
#[cfg(feature = "system-fonts")]
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
#[cfg(feature = "system-fonts")]
use core::cell::RefCell;
use core::fmt::{self, Debug, Display, Formatter};
use core::ops::Range;

#[cfg(feature = "system-fonts")]
use parley::fontique::{Blob, Collection, FamilyId, Script, ScriptExt};
#[cfg(feature = "system-fonts")]
use parley::{Alignment, AlignmentOptions, FontContext, LayoutContext, StyleProperty};
use waterui_core::{Environment, Str, contract_violation};

use crate::font::{FontDesign, FontWeight, ResolvedFont};

/// The message a component reports when the host installed no collection.
///
/// It names the host rather than the component, because a missing collection is
/// never something the view could have done differently.
const NOT_INSTALLED: &str = "no font collection is installed in the environment: \
     the host must install exactly one at startup with `FontCollection::install`, \
     before it hands the environment to the application";

/// Semantic generic font family, following CSS Fonts Level 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GenericFontFamily {
    /// Sans-serif typeface.
    SansSerif,
    /// Serif typeface.
    Serif,
    /// Fixed-pitch monospace typeface.
    Monospace,
    /// Cursive or handwritten typeface.
    Cursive,
    /// Decorative or fantasy typeface.
    Fantasy,
    /// Platform default user-interface typeface.
    SystemUi,
    /// Emoji typeface.
    Emoji,
    /// Mathematical typeface.
    Math,
    /// Platform user-interface sans-serif typeface.
    UiSansSerif,
    /// Platform user-interface serif typeface.
    UiSerif,
    /// Platform user-interface monospace typeface.
    UiMonospace,
    /// Platform user-interface rounded typeface.
    UiRounded,
    /// Chinese `FangSong` typeface.
    FangSong,
}

impl GenericFontFamily {
    /// Parses a CSS generic font family keyword (case-insensitive, ignoring
    /// surrounding ASCII whitespace).
    ///
    /// ```
    /// use waterui_text::GenericFontFamily;
    ///
    /// assert_eq!(
    ///     GenericFontFamily::parse("monospace"),
    ///     Some(GenericFontFamily::Monospace)
    /// );
    /// assert_eq!(
    ///     GenericFontFamily::parse("  UI-Sans-Serif "),
    ///     Some(GenericFontFamily::UiSansSerif)
    /// );
    /// assert_eq!(GenericFontFamily::parse("JetBrains Mono"), None);
    /// ```
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        const MAX_LEN: usize = "ui-sans-serif".len();
        let bytes = name.trim().as_bytes();
        if bytes.len() > MAX_LEN {
            return None;
        }
        let mut lower = [0_u8; MAX_LEN];
        let lower = &mut lower[..bytes.len()];
        lower.copy_from_slice(bytes);
        lower.make_ascii_lowercase();
        match &*lower {
            b"sans-serif" => Some(Self::SansSerif),
            b"serif" => Some(Self::Serif),
            b"monospace" => Some(Self::Monospace),
            b"cursive" => Some(Self::Cursive),
            b"fantasy" => Some(Self::Fantasy),
            b"system-ui" => Some(Self::SystemUi),
            b"emoji" => Some(Self::Emoji),
            b"math" => Some(Self::Math),
            b"ui-sans-serif" => Some(Self::UiSansSerif),
            b"ui-serif" => Some(Self::UiSerif),
            b"ui-monospace" => Some(Self::UiMonospace),
            b"ui-rounded" => Some(Self::UiRounded),
            b"fangsong" => Some(Self::FangSong),
            _ => None,
        }
    }
}

/// One entry in a font-family fallback stack for [`ShapeRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FontFamilyName {
    /// A specific family name (for example `"JetBrains Mono"` or `"Roboto"`).
    Named(Str),
    /// A semantic generic family resolved by the host collection.
    Generic(GenericFontFamily),
}

impl FontFamilyName {
    /// Creates a named font-family entry.
    #[must_use]
    pub fn named(name: impl Into<Str>) -> Self {
        Self::Named(name.into())
    }

    /// Creates a generic font-family entry.
    #[must_use]
    pub const fn generic(generic: GenericFontFamily) -> Self {
        Self::Generic(generic)
    }
}

impl From<GenericFontFamily> for FontFamilyName {
    fn from(generic: GenericFontFamily) -> Self {
        Self::Generic(generic)
    }
}

impl From<Str> for FontFamilyName {
    fn from(name: Str) -> Self {
        Self::Named(name)
    }
}

impl From<&'static str> for FontFamilyName {
    fn from(name: &'static str) -> Self {
        Self::Named(Str::from_static(name))
    }
}

impl From<String> for FontFamilyName {
    fn from(name: String) -> Self {
        Self::Named(Str::from(name))
    }
}

/// A 4-byte OpenType tag (such as `wght`, `liga`, or `calt`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct FontTag([u8; 4]);

impl FontTag {
    /// Creates a tag from 4 raw bytes.
    #[must_use]
    pub const fn new(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }

    /// Parses a 4-character ASCII OpenType tag.
    ///
    /// Returns `None` if `tag` is not exactly 4 bytes or contains bytes outside
    /// printable ASCII and space (`0x20`).
    ///
    /// ```
    /// use waterui_text::FontTag;
    ///
    /// let tag = FontTag::parse("liga").expect("valid OpenType tag");
    /// assert_eq!(tag.bytes(), *b"liga");
    /// assert_eq!(FontTag::parse("too-long"), None);
    /// ```
    #[must_use]
    pub fn parse(tag: &str) -> Option<Self> {
        let bytes = tag.as_bytes();
        if bytes.len() != 4 {
            return None;
        }
        if !bytes
            .iter()
            .all(|byte| byte.is_ascii_graphic() || *byte == b' ')
        {
            return None;
        }
        Some(Self([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Returns the 4 bytes of this tag.
    #[must_use]
    pub const fn bytes(self) -> [u8; 4] {
        self.0
    }
}

impl From<[u8; 4]> for FontTag {
    fn from(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }
}

impl Display for FontTag {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match core::str::from_utf8(&self.0) {
            Ok(text) => formatter.write_str(text),
            Err(_) => write!(formatter, "{:?}", self.0),
        }
    }
}

impl Debug for FontTag {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match core::str::from_utf8(&self.0) {
            Ok(text) => write!(formatter, "FontTag({text:?})"),
            Err(_) => write!(formatter, "FontTag({:?})", self.0),
        }
    }
}

/// An OpenType font feature setting (`tag` + integer value).
///
/// A value of `0` disables the feature, `1` enables it, and higher values
/// select alternates for stylistic or character-variant features.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontFeature {
    /// The 4-byte OpenType feature tag (for example `liga` or `calt`).
    pub tag: FontTag,
    /// Feature value (`0` disables, `1` enables, or an alternate index).
    pub value: u16,
}

impl FontFeature {
    /// Creates an OpenType font feature setting.
    #[must_use]
    pub const fn new(tag: FontTag, value: u16) -> Self {
        Self { tag, value }
    }
}

/// An OpenType variable-font axis setting (`tag` + coordinate value).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontVariation {
    /// The 4-byte OpenType variation axis tag (for example `wght`, `wdth`, `opsz`).
    pub tag: FontTag,
    /// Axis coordinate in the font's design-space units.
    pub value: f32,
}

impl FontVariation {
    /// Creates an OpenType variable-font axis setting.
    #[must_use]
    pub const fn new(tag: FontTag, value: f32) -> Self {
        Self { tag, value }
    }
}

/// Font slant style for [`ShapeRequest`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum FontSlant {
    /// Upright ("roman") style.
    #[default]
    Normal,
    /// Designed italic style.
    Italic,
    /// Slanted oblique style with an optional slant angle in degrees.
    ///
    /// `None` uses the shaping engine's default oblique angle.
    Oblique(Option<f32>),
}

/// Faux styling flags reported when a matched face lacks a designed bold or
/// italic variant.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FontSynthesis {
    /// Whether the renderer should synthetically embolden glyphs (faux bold).
    pub embolden: bool,
    /// Faux oblique shear angle in degrees, when the matched face is upright
    /// for a slanted request.
    pub skew: Option<f32>,
}

impl FontSynthesis {
    /// No synthetic styling requested.
    pub const NONE: Self = Self {
        embolden: false,
        skew: None,
    };

    /// Returns whether any synthetic styling flag is active.
    #[must_use]
    pub const fn is_any(&self) -> bool {
        self.embolden || self.skew.is_some()
    }
}

/// Converts a semantic [`FontWeight`] into its numeric CSS weight value.
#[must_use]
const fn weight_value(weight: FontWeight) -> f32 {
    match weight {
        FontWeight::Thin => 100.0,
        FontWeight::UltraLight => 200.0,
        FontWeight::Light => 300.0,
        FontWeight::Normal => 400.0,
        FontWeight::Medium => 500.0,
        FontWeight::SemiBold => 600.0,
        FontWeight::Bold => 700.0,
        FontWeight::UltraBold => 800.0,
        FontWeight::Black => 900.0,
    }
}

/// Resolves the effective numeric weight of a [`ResolvedFont`], including its
/// `bold` trait.
#[must_use]
fn resolved_weight(font: &ResolvedFont) -> f32 {
    let base = weight_value(font.weight());
    if font.bold() {
        font.bold_weight()
            .map_or_else(|| (base + 300.0).min(1000.0), weight_value)
    } else {
        base
    }
}

/// A backend-agnostic low-level text shaping request.
///
/// Built ergonomically for terminals, code editors, math/diagram renderers,
/// and custom typesetters that need explicit fallback stacks, OpenType
/// features and variations, per-range family overrides, line metrics,
/// cluster boundaries, and synthesis flags without depending on a specific
/// font or shaping engine crate.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapeRequest<'a> {
    text: &'a str,
    size: f32,
    families: Vec<FontFamilyName>,
    weight: f32,
    slant: FontSlant,
    line_height: Option<f32>,
    letter_spacing: f32,
    max_width: Option<f32>,
    quantize: bool,
    features: Vec<FontFeature>,
    variations: Vec<FontVariation>,
    family_ranges: Vec<(Range<usize>, Vec<FontFamilyName>)>,
}

impl<'a> ShapeRequest<'a> {
    /// Creates a shaping request for `text` at `size` layout units per em.
    ///
    /// Defaults to weight `400.0`, [`FontSlant::Normal`], system sans-serif
    /// when no families are added, natural line height, zero letter spacing,
    /// no wrapping width, and quantized layout coordinates.
    #[must_use]
    pub const fn new(text: &'a str, size: f32) -> Self {
        Self {
            text,
            size,
            families: Vec::new(),
            weight: 400.0,
            slant: FontSlant::Normal,
            line_height: None,
            letter_spacing: 0.0,
            max_width: None,
            quantize: true,
            features: Vec::new(),
            variations: Vec::new(),
            family_ranges: Vec::new(),
        }
    }

    /// Creates a shaping request from a high-level [`ResolvedFont`] and
    /// optional line-wrapping width.
    #[must_use]
    pub fn from_resolved(text: &'a str, font: &ResolvedFont, max_width: Option<f32>) -> Self {
        let primary = font.family().map_or_else(
            || match font.design() {
                FontDesign::Monospaced => FontFamilyName::Generic(GenericFontFamily::Monospace),
                FontDesign::Default => FontFamilyName::Generic(GenericFontFamily::SansSerif),
            },
            |family| FontFamilyName::Named(family.clone()),
        );
        Self {
            text,
            size: font.size(),
            families: vec![primary],
            weight: resolved_weight(font),
            slant: FontSlant::Normal,
            line_height: font.line_height(),
            letter_spacing: font.letter_spacing(),
            max_width,
            quantize: true,
            features: Vec::new(),
            variations: Vec::new(),
            family_ranges: Vec::new(),
        }
    }

    /// Appends one family to the ordered fallback stack.
    #[must_use]
    pub fn family(mut self, family: impl Into<FontFamilyName>) -> Self {
        self.families.push(family.into());
        self
    }

    /// Sets the ordered font-family fallback stack.
    ///
    /// An empty stack defaults to [`GenericFontFamily::SansSerif`].
    #[must_use]
    pub fn families(mut self, families: impl IntoIterator<Item = FontFamilyName>) -> Self {
        self.families = families.into_iter().collect();
        self
    }

    /// Sets the numeric CSS font weight (default `400.0`).
    #[must_use]
    pub const fn weight(mut self, weight: f32) -> Self {
        self.weight = weight;
        self
    }

    /// Sets the weight from a semantic [`FontWeight`].
    #[must_use]
    pub const fn font_weight(mut self, weight: FontWeight) -> Self {
        self.weight = weight_value(weight);
        self
    }

    /// Sets the font slant style (default [`FontSlant::Normal`]).
    #[must_use]
    pub const fn slant(mut self, slant: FontSlant) -> Self {
        self.slant = slant;
        self
    }

    /// Sets an optional absolute line height in layout units.
    #[must_use]
    pub const fn line_height(mut self, line_height: Option<f32>) -> Self {
        self.line_height = line_height;
        self
    }

    /// Sets extra spacing between adjacent glyphs in layout units.
    #[must_use]
    pub const fn letter_spacing(mut self, letter_spacing: f32) -> Self {
        self.letter_spacing = letter_spacing;
        self
    }

    /// Sets an optional line-wrapping width in layout units.
    #[must_use]
    pub const fn max_width(mut self, max_width: Option<f32>) -> Self {
        self.max_width = max_width;
        self
    }

    /// Sets whether layout positions and metrics are quantized to whole pixels
    /// (default `true`).
    ///
    /// Pass `false` when unquantized subpixel advances or cell-metric probes
    /// are required.
    #[must_use]
    pub const fn quantize(mut self, quantize: bool) -> Self {
        self.quantize = quantize;
        self
    }

    /// Appends one OpenType feature setting.
    #[must_use]
    pub fn feature(mut self, feature: FontFeature) -> Self {
        self.features.push(feature);
        self
    }

    /// Sets the OpenType feature settings applied to the shaped text.
    #[must_use]
    pub fn features(mut self, features: impl IntoIterator<Item = FontFeature>) -> Self {
        self.features = features.into_iter().collect();
        self
    }

    /// Appends one OpenType variation axis setting.
    #[must_use]
    pub fn variation(mut self, variation: FontVariation) -> Self {
        self.variations.push(variation);
        self
    }

    /// Sets the OpenType variation axis settings applied to the shaped text.
    #[must_use]
    pub fn variations(mut self, variations: impl IntoIterator<Item = FontVariation>) -> Self {
        self.variations = variations.into_iter().collect();
        self
    }

    /// Adds a per-byte-range font-family fallback override (for example a
    /// codepoint map assigning a specific family to a range of symbols).
    ///
    /// `range` must lie within `0..=self.text().len()` on UTF-8 character
    /// boundaries with `range.start <= range.end`; an invalid range reports a
    /// contract violation and is ignored. Empty ranges and empty family lists
    /// are no-ops.
    #[must_use]
    pub fn family_range(
        mut self,
        range: Range<usize>,
        families: impl IntoIterator<Item = FontFamilyName>,
    ) -> Self {
        if range.start > range.end
            || range.end > self.text.len()
            || !self.text.is_char_boundary(range.start)
            || !self.text.is_char_boundary(range.end)
        {
            contract_violation!(
                "ShapeRequest::family_range received invalid UTF-8 byte range {range:?} for text of length {}",
                self.text.len()
            );
            return self;
        }
        if range.is_empty() {
            return self;
        }
        let families: Vec<FontFamilyName> = families.into_iter().collect();
        if !families.is_empty() {
            self.family_ranges.push((range, families));
        }
        self
    }

    /// Replaces all per-byte-range font-family overrides, validating every
    /// range through [`Self::family_range`].
    #[must_use]
    pub fn family_ranges(
        mut self,
        ranges: impl IntoIterator<Item = (Range<usize>, Vec<FontFamilyName>)>,
    ) -> Self {
        self.family_ranges.clear();
        for (range, families) in ranges {
            self = self.family_range(range, families);
        }
        self
    }

    /// The input text to shape.
    #[must_use]
    pub const fn text(&self) -> &'a str {
        self.text
    }

    /// Requested font size in layout units per em.
    #[must_use]
    pub const fn size(&self) -> f32 {
        self.size
    }

    /// Ordered font-family fallback stack.
    #[must_use]
    pub fn get_families(&self) -> &[FontFamilyName] {
        &self.families
    }

    /// Requested numeric CSS font weight.
    #[must_use]
    pub const fn get_weight(&self) -> f32 {
        self.weight
    }

    /// Requested font slant style.
    #[must_use]
    pub const fn get_slant(&self) -> FontSlant {
        self.slant
    }

    /// Optional absolute line height in layout units.
    #[must_use]
    pub const fn get_line_height(&self) -> Option<f32> {
        self.line_height
    }

    /// Extra spacing between adjacent glyphs in layout units.
    #[must_use]
    pub const fn get_letter_spacing(&self) -> f32 {
        self.letter_spacing
    }

    /// Optional line-wrapping width in layout units.
    #[must_use]
    pub const fn get_max_width(&self) -> Option<f32> {
        self.max_width
    }

    /// Whether layout positions and metrics are quantized to whole pixels.
    #[must_use]
    pub const fn get_quantize(&self) -> bool {
        self.quantize
    }

    /// OpenType feature settings.
    #[must_use]
    pub fn get_features(&self) -> &[FontFeature] {
        &self.features
    }

    /// OpenType variation axis settings.
    #[must_use]
    pub fn get_variations(&self) -> &[FontVariation] {
        &self.variations
    }

    /// Validated per-byte-range font-family fallback overrides.
    #[must_use]
    pub fn get_family_ranges(&self) -> &[(Range<usize>, Vec<FontFamilyName>)] {
        &self.family_ranges
    }
}

/// Typographic and layout metrics for one shaped line.
///
/// `ascent`, `descent`, and `leading` are scaled layout distances; `baseline`
/// is the vertical coordinate of the line's baseline from the top of the
/// shaped text block. `underline_offset` and `strikethrough_offset` follow
/// OpenType / font y-up conventions relative to the baseline (typically
/// negative below the baseline and positive above it).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShapedLineMetrics {
    /// Distance from the baseline up to the top of the line's content box.
    pub ascent: f32,
    /// Distance from the baseline down to the bottom of the line's content box.
    pub descent: f32,
    /// Additional inter-line spacing (`line_height - (ascent + descent)`).
    pub leading: f32,
    /// Vertical coordinate of the baseline from the top of the shaped block.
    pub baseline: f32,
    /// Inline advance of the line's content.
    pub advance: f32,
    /// Offset of the underline decoration from the baseline in font y-up units.
    pub underline_offset: f32,
    /// Thickness of the underline decoration in layout units.
    pub underline_size: f32,
    /// Offset of the strikethrough decoration from the baseline in font y-up units.
    pub strikethrough_offset: f32,
    /// Thickness of the strikethrough decoration in layout units.
    pub strikethrough_size: f32,
}

/// One positioned glyph in layout coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedGlyph {
    /// Glyph index in the font.
    pub id: u32,
    /// Horizontal position of the glyph origin.
    pub x: f32,
    /// Vertical position of the glyph origin.
    pub y: f32,
}

/// One glyph within a [`ShapedCluster`], carrying cluster-local offsets and
/// advance for cell-anchored or custom-typeset placement.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShapedClusterGlyph {
    /// Glyph index in the run's font face.
    pub id: u32,
    /// Horizontal offset relative to the glyph's pen position.
    pub x: f32,
    /// Vertical offset relative to the line baseline.
    pub y: f32,
    /// Horizontal advance added to the pen after this glyph.
    pub advance: f32,
}

/// One visual grapheme cluster within a [`ShapedRun`].
#[derive(Clone, Debug, PartialEq)]
pub struct ShapedCluster {
    /// UTF-8 byte range in the input text that produced this cluster.
    pub text_range: Range<usize>,
    /// Total inline advance of this cluster.
    pub advance: f32,
    /// Index range into [`ShapedRun::cluster_glyphs`] holding this cluster's
    /// glyphs.
    pub glyph_range: Range<usize>,
}

/// One shaped glyph run sharing a font face, size, variation coordinates, and
/// synthesis flags.
#[derive(Clone, Debug)]
pub struct ShapedRun {
    font: FontFace,
    font_size: f32,
    coords: Arc<[i16]>,
    glyphs: Arc<[ShapedGlyph]>,
    synthesis: FontSynthesis,
    clusters: Vec<ShapedCluster>,
    cluster_glyphs: Vec<ShapedClusterGlyph>,
}

impl ShapedRun {
    /// Creates a shaped glyph run with layout-positioned glyphs.
    #[must_use]
    pub const fn new(
        font: FontFace,
        font_size: f32,
        coords: Arc<[i16]>,
        glyphs: Arc<[ShapedGlyph]>,
    ) -> Self {
        Self {
            font,
            font_size,
            coords,
            glyphs,
            synthesis: FontSynthesis::NONE,
            clusters: Vec::new(),
            cluster_glyphs: Vec::new(),
        }
    }

    /// Creates a shaped glyph run with synthesis flags and per-cluster glyph
    /// data in addition to layout-positioned glyphs.
    #[must_use]
    pub const fn with_details(
        font: FontFace,
        font_size: f32,
        coords: Arc<[i16]>,
        glyphs: Arc<[ShapedGlyph]>,
        synthesis: FontSynthesis,
        clusters: Vec<ShapedCluster>,
        cluster_glyphs: Vec<ShapedClusterGlyph>,
    ) -> Self {
        Self {
            font,
            font_size,
            coords,
            glyphs,
            synthesis,
            clusters,
            cluster_glyphs,
        }
    }

    /// The font face this run shaped with.
    #[must_use]
    pub const fn font(&self) -> &FontFace {
        &self.font
    }

    /// Font size in layout units per em.
    #[must_use]
    pub const fn font_size(&self) -> f32 {
        self.font_size
    }

    /// Normalized variation coordinates in `F2Dot14`.
    #[must_use]
    pub const fn coords(&self) -> &Arc<[i16]> {
        &self.coords
    }

    /// Positioned glyphs in layout coordinates.
    #[must_use]
    pub fn glyphs(&self) -> &[ShapedGlyph] {
        &self.glyphs
    }

    /// Faux-bold / faux-oblique synthesis flags for this run.
    #[must_use]
    pub const fn synthesis(&self) -> FontSynthesis {
        self.synthesis
    }

    /// Visual grapheme clusters belonging to this run.
    #[must_use]
    pub fn clusters(&self) -> &[ShapedCluster] {
        &self.clusters
    }

    /// Cluster-local glyphs indexed by each cluster's
    /// [`ShapedCluster::glyph_range`].
    #[must_use]
    pub fn cluster_glyphs(&self) -> &[ShapedClusterGlyph] {
        &self.cluster_glyphs
    }

    /// Returns the cluster-local glyphs belonging to `cluster`.
    #[must_use]
    pub fn glyphs_for_cluster(&self, cluster: &ShapedCluster) -> &[ShapedClusterGlyph] {
        &self.cluster_glyphs[cluster.glyph_range.clone()]
    }
}

/// A shaped text block produced by [`FontCollection::shape`] or
/// [`FontCollection::shape_request`].
#[derive(Clone, Debug, Default)]
pub struct ShapedText {
    width: f32,
    height: f32,
    runs: Vec<ShapedRun>,
    lines: Vec<ShapedLineMetrics>,
}

impl ShapedText {
    /// Creates a shaped text block with no per-line metrics.
    #[must_use]
    pub const fn new(width: f32, height: f32, runs: Vec<ShapedRun>) -> Self {
        Self {
            width,
            height,
            runs,
            lines: Vec::new(),
        }
    }

    /// Creates a shaped text block carrying per-line typographic metrics.
    #[must_use]
    pub const fn with_lines(
        width: f32,
        height: f32,
        runs: Vec<ShapedRun>,
        lines: Vec<ShapedLineMetrics>,
    ) -> Self {
        Self {
            width,
            height,
            runs,
            lines,
        }
    }

    /// An empty shaped text block with zero extent, no runs, and no lines.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            width: 0.0,
            height: 0.0,
            runs: Vec::new(),
            lines: Vec::new(),
        }
    }

    /// Laid-out width in logical points.
    #[must_use]
    pub const fn width(&self) -> f32 {
        self.width
    }

    /// Laid-out height in logical points.
    #[must_use]
    pub const fn height(&self) -> f32 {
        self.height
    }

    /// The shaped glyph runs in line order.
    #[must_use]
    pub fn runs(&self) -> &[ShapedRun] {
        &self.runs
    }

    /// Consumes this shaped text block and returns its glyph runs.
    #[must_use]
    pub fn into_runs(self) -> Vec<ShapedRun> {
        self.runs
    }

    /// Typographic metrics for each laid-out line, in line order.
    #[must_use]
    pub fn line_metrics(&self) -> &[ShapedLineMetrics] {
        &self.lines
    }
}

/// A backend-supplied font database backing a [`FontCollection`].
///
/// Hosts that own a font stack implement this trait and install the resulting
/// collection via [`FontCollection::from_provider`]. Self-drawing components
/// discover families, query faces, and shape text semantically through
/// [`FontCollection`] without coupling to the host's shaping or font-discovery
/// engine.
pub trait FontProvider: 'static {
    /// Returns whether `family` is registered in this provider's collection
    /// without eagerly loading any face bytes.
    fn has_family(&self, family: &str) -> bool;

    /// Returns the family names registered in this provider's collection.
    fn families(&self) -> Vec<Str>;

    /// The faces registered under `family`, in the provider's order.
    fn faces(&self, family: &str) -> Vec<FontFace>;

    /// Shapes `request` into positioned glyph runs, visual clusters, synthesis
    /// flags, and per-line typographic metrics.
    fn shape_request(&self, request: &ShapeRequest<'_>) -> ShapedText;

    /// A stable identity for the collection behind this provider.
    ///
    /// Two handles onto the same collection report the same value; handles onto
    /// two different collections never do.
    fn identity(&self) -> usize;
}

/// Internal downcasting wrapper so [`FontProvider`] implementers do not need to
/// write `as_any` boilerplate.
trait AnyFontProvider: FontProvider {
    fn as_any(&self) -> &dyn Any;
}

impl<P: FontProvider> AnyFontProvider for P {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A provider with no faces at all — used by [`FontCollection::empty`] and
/// when a host violated its contract and left no collection in the environment.
struct EmptyFontProvider {
    /// Non-ZST payload so each `EmptyFontProvider` allocation has a distinct
    /// identity address.
    _distinct: u8,
}

impl EmptyFontProvider {
    const fn new() -> Self {
        Self { _distinct: 0 }
    }
}

impl FontProvider for EmptyFontProvider {
    fn has_family(&self, _family: &str) -> bool {
        false
    }

    fn families(&self) -> Vec<Str> {
        Vec::new()
    }

    fn faces(&self, _family: &str) -> Vec<FontFace> {
        Vec::new()
    }

    fn shape_request(&self, _request: &ShapeRequest<'_>) -> ShapedText {
        ShapedText::empty()
    }

    fn identity(&self) -> usize {
        core::ptr::from_ref(self) as usize
    }
}

/// The application's shared font collection.
///
/// Cloning it shares the one collection rather than copying it, so a component
/// may keep a handle for as long as it draws.
#[derive(Clone)]
pub struct FontCollection(Rc<dyn AnyFontProvider>);

impl Debug for FontCollection {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FontCollection")
            .field("identity", &self.identity())
            .finish()
    }
}

/// One face of a family, as the collection registered it.
///
/// Cloning shares the face's bytes with the collection rather than copying
/// them, so a component may keep or hand on a face for as long as it draws.
#[derive(Clone, Debug)]
pub struct FontFace {
    bytes: FontBytes,
    index: u32,
}

impl FontFace {
    /// Creates a font face from shared bytes and its collection index.
    #[must_use]
    pub const fn new(bytes: FontBytes, index: u32) -> Self {
        Self { bytes, index }
    }

    /// The face's bytes.
    #[must_use]
    pub fn bytes(&self) -> FontBytes {
        self.bytes.clone()
    }

    /// The face's index inside its font file — `0` unless the file packs
    /// several faces, as a `.ttc` does.
    #[must_use]
    pub const fn index(&self) -> u32 {
        self.index
    }
}

/// The bytes of one face, shared with the collection rather than copied.
///
/// The data is reference-counted, so cloning is another handle to the same
/// bytes, and the handle is `Send + Sync`: a component may move it to a
/// worker that rasterizes or subsets the face.
#[derive(Clone)]
pub struct FontBytes(Arc<dyn AsRef<[u8]> + Send + Sync>);

impl FontBytes {
    /// Wraps any thread-safe byte owner without copying its bytes.
    #[must_use]
    pub fn new(bytes: impl AsRef<[u8]> + Send + Sync + 'static) -> Self {
        Self(Arc::new(bytes))
    }

    /// Wraps an already reference-counted byte owner.
    #[must_use]
    pub fn from_shared(bytes: Arc<dyn AsRef<[u8]> + Send + Sync>) -> Self {
        Self(bytes)
    }

    /// A stable identity for the shared byte allocation behind this handle.
    ///
    /// Two clones sharing the same backing allocation report the same value,
    /// allowing renderers to key font registrations on `(bytes.id(), index)`.
    #[must_use]
    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.0).cast::<()>() as usize
    }
}

impl From<Arc<[u8]>> for FontBytes {
    fn from(bytes: Arc<[u8]>) -> Self {
        Self::new(bytes)
    }
}

impl From<Vec<u8>> for FontBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

impl From<&'static [u8]> for FontBytes {
    fn from(bytes: &'static [u8]) -> Self {
        Self::new(bytes)
    }
}

impl Debug for FontBytes {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        // A face's bytes are a font file: printing them would flood the log,
        // so the length is the readable part.
        formatter
            .debug_struct("FontBytes")
            .field("length", &self.as_ref().len())
            .finish()
    }
}

impl AsRef<[u8]> for FontBytes {
    fn as_ref(&self) -> &[u8] {
        (*self.0).as_ref()
    }
}

/// The faces, in order, that can answer a Common-script symbol on this
/// platform.
///
/// Symbols, arrows and dingbats like `U+2713 CHECK MARK` report the `Zyyy`
/// ("Common") script: they have no script of their own, so one resolves
/// through the fallback list of whatever script its run took. No platform's
/// script-keyed fallback reaches a face that maps them — on macOS the Latin
/// fallback resolves to Helvetica, which has no such glyph — so they drew
/// `.notdef` (water-rs/waterui#1370). Entries are family names; a name that
/// is not installed is skipped, and the platform's last-resort face stays
/// last.
#[cfg(all(target_vendor = "apple", feature = "system-fonts"))]
const SYMBOL_FALLBACK_FAMILIES: &[&str] = &[
    "Apple Symbols",
    "Zapf Dingbats",
    "Arial Unicode MS",
    ".LastResort",
];
/// See [`SYMBOL_FALLBACK_FAMILIES`].
#[cfg(all(target_os = "windows", feature = "system-fonts"))]
const SYMBOL_FALLBACK_FAMILIES: &[&str] = &["Segoe UI Symbol"];
/// See [`SYMBOL_FALLBACK_FAMILIES`].
#[cfg(all(
    not(any(target_vendor = "apple", target_os = "windows")),
    feature = "system-fonts"
))]
const SYMBOL_FALLBACK_FAMILIES: &[&str] = &["DejaVu Sans", "Noto Sans Symbols 2"];

/// Appends the platform's symbol faces to the tail of every script-keyed
/// fallback list.
///
/// fontique keys a fallback query to the script of the run that needed it,
/// and `Script::sample` has no `Zyyy` entry, so a Common-script symbol only
/// ever reaches whatever its run's script resolves — a script-keyed list —
/// then the Han list fontique appends to every query for common
/// punctuation. Giving every script's list the same tail covers the symbol
/// no matter which script the run reports, and the `Zyyy` key itself for a
/// consumer that queries it directly.
///
/// Each script's own platform fallback is resolved first, exactly as an
/// unconfigured collection resolves it lazily, so the symbol faces sit
/// behind the script's real coverage and ahead of the last-resort face
/// rather than replacing either.
#[cfg(feature = "system-fonts")]
fn configure_fallbacks(collection: &mut Collection) {
    let families: Vec<FamilyId> = SYMBOL_FALLBACK_FAMILIES
        .iter()
        .filter_map(|name| collection.family_id(name))
        .collect();
    if families.is_empty() {
        return;
    }
    for &(script, _) in Script::all_samples() {
        // Reading the key once lets the platform install its own fallback
        // for the script before the symbols are appended behind it: writing
        // an entry first would make fontique skip that lookup entirely.
        let _ = collection.fallback_families(script);
        collection.append_fallbacks(script, families.iter().copied());
    }
    collection.append_fallbacks(Script::from_bytes(*b"Zyyy"), families.iter().copied());
}

#[cfg(feature = "system-fonts")]
const fn parley_generic_family(generic: GenericFontFamily) -> parley::style::GenericFamily {
    match generic {
        GenericFontFamily::SansSerif => parley::style::GenericFamily::SansSerif,
        GenericFontFamily::Serif => parley::style::GenericFamily::Serif,
        GenericFontFamily::Monospace => parley::style::GenericFamily::Monospace,
        GenericFontFamily::Cursive => parley::style::GenericFamily::Cursive,
        GenericFontFamily::Fantasy => parley::style::GenericFamily::Fantasy,
        GenericFontFamily::SystemUi => parley::style::GenericFamily::SystemUi,
        GenericFontFamily::Emoji => parley::style::GenericFamily::Emoji,
        GenericFontFamily::Math => parley::style::GenericFamily::Math,
        GenericFontFamily::UiSansSerif => parley::style::GenericFamily::UiSansSerif,
        GenericFontFamily::UiSerif => parley::style::GenericFamily::UiSerif,
        GenericFontFamily::UiMonospace => parley::style::GenericFamily::UiMonospace,
        GenericFontFamily::UiRounded => parley::style::GenericFamily::UiRounded,
        GenericFontFamily::FangSong => parley::style::GenericFamily::FangSong,
    }
}

#[cfg(feature = "system-fonts")]
fn parley_family_list(families: &[FontFamilyName]) -> parley::FontFamily<'_> {
    if families.is_empty() {
        return parley::FontFamily::from(parley::style::GenericFamily::SansSerif);
    }
    let list: Vec<parley::FontFamilyName<'_>> = families
        .iter()
        .map(|entry| match entry {
            FontFamilyName::Named(name) => parley::FontFamilyName::Named(Cow::Borrowed(name)),
            FontFamilyName::Generic(generic) => {
                parley::FontFamilyName::Generic(parley_generic_family(*generic))
            }
        })
        .collect();
    parley::FontFamily::List(Cow::Owned(list))
}

#[cfg(feature = "system-fonts")]
fn cache_blob(blobs: &mut BTreeMap<u64, FontBytes>, blob: &Blob<u8>) -> FontBytes {
    blobs
        .entry(blob.id())
        .or_insert_with(|| FontBytes::new(blob.clone()))
        .clone()
}

/// Mutable state owned by [`ParleySystemProvider`].
#[cfg(feature = "system-fonts")]
struct ParleySystemState {
    fonts: FontContext,
    layouts: LayoutContext<()>,
    blobs: BTreeMap<u64, FontBytes>,
}

/// Private `parley`/`fontique`-backed system font provider for native hosts
/// without their own font stack.
#[cfg(feature = "system-fonts")]
struct ParleySystemProvider(RefCell<ParleySystemState>);

#[cfg(feature = "system-fonts")]
impl ParleySystemProvider {
    fn system() -> Self {
        let mut fonts = FontContext::new();
        configure_fallbacks(&mut fonts.collection);
        Self(RefCell::new(ParleySystemState {
            fonts,
            layouts: LayoutContext::new(),
            blobs: BTreeMap::new(),
        }))
    }
}

#[cfg(feature = "system-fonts")]
fn build_parley_layout(
    fonts: &mut FontContext,
    layouts: &mut LayoutContext<()>,
    request: &ShapeRequest<'_>,
) -> parley::Layout<()> {
    let text = request.text();
    let mut builder = layouts.ranged_builder(fonts, text, 1.0, request.get_quantize());
    builder.push_default(StyleProperty::FontSize(request.size()));
    builder.push_default(StyleProperty::FontWeight(parley::FontWeight::new(
        request.get_weight(),
    )));
    builder.push_default(StyleProperty::FontStyle(match request.get_slant() {
        FontSlant::Normal => parley::FontStyle::Normal,
        FontSlant::Italic => parley::FontStyle::Italic,
        FontSlant::Oblique(angle) => parley::FontStyle::Oblique(angle),
    }));
    builder.push_default(StyleProperty::FontFamily(parley_family_list(
        request.get_families(),
    )));
    builder.push_default(StyleProperty::LetterSpacing(request.get_letter_spacing()));
    if let Some(line_height) = request.get_line_height() {
        builder.push_default(StyleProperty::LineHeight(parley::LineHeight::Absolute(
            line_height,
        )));
    }
    if !request.get_features().is_empty() {
        let features: Vec<parley::style::FontFeature> = request
            .get_features()
            .iter()
            .map(|feature| {
                parley::style::FontFeature::new(
                    parley::setting::Tag::from_bytes(feature.tag.bytes()),
                    feature.value,
                )
            })
            .collect();
        builder.push_default(StyleProperty::FontFeatures(
            parley::style::FontFeatures::List(Cow::Owned(features)),
        ));
    }
    if !request.get_variations().is_empty() {
        let variations: Vec<parley::style::FontVariation> = request
            .get_variations()
            .iter()
            .map(|variation| {
                parley::style::FontVariation::new(
                    parley::setting::Tag::from_bytes(variation.tag.bytes()),
                    variation.value,
                )
            })
            .collect();
        builder.push_default(StyleProperty::FontVariations(
            parley::style::FontVariations::List(Cow::Owned(variations)),
        ));
    }
    for (range, families) in request.get_family_ranges() {
        builder.push(
            StyleProperty::FontFamily(parley_family_list(families)),
            range.clone(),
        );
    }

    let mut layout = builder.build(text);
    layout.set_alignment(Alignment::Start, AlignmentOptions::default());
    layout.break_all_lines(request.get_max_width());
    layout
}

#[cfg(feature = "system-fonts")]
fn extract_line_metrics(line: &parley::Line<'_, ()>) -> ShapedLineMetrics {
    let line_metrics = line.metrics();
    let ascent = line_metrics.baseline - line_metrics.content_block_min_coord;
    let descent = line_metrics.content_block_max_coord - line_metrics.baseline;
    let leading = line_metrics.line_height - (ascent + descent);
    let (underline_offset, underline_size, strikethrough_offset, strikethrough_size) =
        line.runs().next().map_or((0.0, 0.0, 0.0, 0.0), |run| {
            let fm = run.font_metrics();
            (
                fm.underline_offset,
                fm.underline_size,
                fm.strikethrough_offset,
                fm.strikethrough_size,
            )
        });
    ShapedLineMetrics {
        ascent,
        descent,
        leading,
        baseline: line_metrics.baseline,
        advance: line_metrics.advance,
        underline_offset,
        underline_size,
        strikethrough_offset,
        strikethrough_size,
    }
}

#[cfg(feature = "system-fonts")]
fn extract_shaped_run(
    run: &parley::Run<'_, ()>,
    baseline: f32,
    pen_x: &mut f32,
    blobs: &mut BTreeMap<u64, FontBytes>,
) -> Option<ShapedRun> {
    let mut clusters = Vec::new();
    let mut cluster_glyphs = Vec::new();
    let mut positioned_glyphs = Vec::new();
    let mut run_x = *pen_x;
    for cluster in run.visual_clusters() {
        let glyph_start = cluster_glyphs.len();
        for glyph in cluster.glyphs() {
            cluster_glyphs.push(ShapedClusterGlyph {
                id: glyph.id,
                x: glyph.x,
                y: glyph.y,
                advance: glyph.advance,
            });
            positioned_glyphs.push(ShapedGlyph {
                id: glyph.id,
                x: run_x + glyph.x,
                y: baseline + glyph.y,
            });
            run_x += glyph.advance;
        }
        let glyph_end = cluster_glyphs.len();
        clusters.push(ShapedCluster {
            text_range: cluster.text_range(),
            advance: cluster.advance(),
            glyph_range: glyph_start..glyph_end,
        });
    }
    *pen_x = run_x;
    if positioned_glyphs.is_empty() {
        return None;
    }
    let font_data = run.font();
    let face = FontFace::new(cache_blob(blobs, &font_data.data), font_data.index);
    let coords = run
        .normalized_coords()
        .iter()
        .map(|coord| coord.to_bits())
        .collect();
    let raw_synthesis = run.synthesis();
    let synthesis = FontSynthesis {
        embolden: raw_synthesis.embolden(),
        skew: raw_synthesis.skew(),
    };
    Some(ShapedRun::with_details(
        face,
        run.font_size(),
        coords,
        positioned_glyphs.into(),
        synthesis,
        clusters,
        cluster_glyphs,
    ))
}

#[cfg(feature = "system-fonts")]
impl FontProvider for ParleySystemProvider {
    fn has_family(&self, family: &str) -> bool {
        self.0
            .borrow_mut()
            .fonts
            .collection
            .family_id(family)
            .is_some()
    }

    fn families(&self) -> Vec<Str> {
        self.0
            .borrow_mut()
            .fonts
            .collection
            .family_names()
            .map(|name| Str::from(name.to_owned()))
            .collect()
    }

    fn faces(&self, family: &str) -> Vec<FontFace> {
        let mut state = self.0.borrow_mut();
        let ParleySystemState { fonts, blobs, .. } = &mut *state;
        let Some(info) = fonts.collection.family_by_name(family) else {
            return Vec::new();
        };
        info.fonts()
            .iter()
            .enumerate()
            .filter_map(|(position, font)| {
                let bytes = fonts.source_cache.get(font.source());
                if bytes.is_none() {
                    tracing::warn!(
                        family,
                        position,
                        "omitting a font face whose source could not be loaded"
                    );
                }
                bytes.map(|blob| FontFace::new(cache_blob(blobs, &blob), font.index()))
            })
            .collect()
    }

    fn shape_request(&self, request: &ShapeRequest<'_>) -> ShapedText {
        let mut state = self.0.borrow_mut();
        let ParleySystemState {
            fonts,
            layouts,
            blobs,
        } = &mut *state;
        let layout = build_parley_layout(fonts, layouts, request);
        let mut runs = Vec::new();
        let mut lines = Vec::new();
        for line in layout.lines() {
            lines.push(extract_line_metrics(&line));
            let line_metrics = line.metrics();
            let mut pen_x = line_metrics.inline_min_coord + line_metrics.offset;
            for run in line.runs() {
                if let Some(shaped) =
                    extract_shaped_run(&run, line_metrics.baseline, &mut pen_x, blobs)
                {
                    runs.push(shaped);
                }
            }
        }
        ShapedText::with_lines(layout.width(), layout.height(), runs, lines)
    }

    fn identity(&self) -> usize {
        core::ptr::from_ref(self) as usize
    }
}

impl FontCollection {
    /// Creates a collection backed by a host-supplied [`FontProvider`].
    #[must_use]
    pub fn from_provider<P: FontProvider>(provider: P) -> Self {
        Self(Rc::new(provider))
    }

    /// Creates a collection with no faces at all — useful in tests or isolated
    /// environments that must not discover host system fonts.
    #[must_use]
    pub fn empty() -> Self {
        Self::from_provider(EmptyFontProvider::new())
    }

    /// Returns the concrete [`FontProvider`] backing this collection when it
    /// has type `P`.
    ///
    /// A host that installed its own provider uses this to recover its private
    /// font state from an [`Environment`] without exposing backend types in
    /// `waterui-text`.
    #[must_use]
    pub fn provider<P: FontProvider>(&self) -> Option<&P> {
        self.0.as_any().downcast_ref::<P>()
    }

    /// The system's fonts, discovered now.
    ///
    /// This is the collection a host with no font stack of its own installs —
    /// the native Apple, Android and GTK backends draw text with the platform's
    /// own text engine and own no font collection of their own, so the one a
    /// self-drawn component reads is discovered here, once per application.
    #[cfg(feature = "system-fonts")]
    #[must_use]
    pub fn system() -> Self {
        Self::from_provider(ParleySystemProvider::system())
    }

    /// Installs this collection as the one the application draws with.
    ///
    /// Called by the host on the root environment, before the application's own
    /// views are built. Installing twice replaces the first, which is a host
    /// bug rather than a supported way to swap collections mid-flight.
    pub fn install(self, env: &mut Environment) {
        env.insert(self);
    }

    /// The collection installed in `env`.
    ///
    /// The host installing none is a contract violation: the collection is
    /// one without faces, so every family answers no faces. There is
    /// deliberately no fallback to the system's fonts: building one here
    /// would be the per-component enumeration this type exists to replace,
    /// and it would shape against the system's faces while the rest of the
    /// window shapes against the host's registered ones.
    #[must_use]
    pub fn from_env(env: &Environment) -> Self {
        env.get::<Self>().cloned().unwrap_or_else(|| {
            contract_violation!("{NOT_INSTALLED}; a collection without faces is used");
            Self::empty()
        })
    }

    /// Returns whether `family` is registered in this collection, including
    /// bundled or declared application faces, without eagerly loading face
    /// bytes.
    #[must_use]
    pub fn has_family(&self, family: &str) -> bool {
        self.0.has_family(family)
    }

    /// Returns the family names registered in this collection.
    #[must_use]
    pub fn families(&self) -> Vec<Str> {
        self.0.families()
    }

    /// The faces registered under `family`, in the collection's order.
    ///
    /// Each [`FontFace`] shares its bytes with the collection and carries the
    /// face's index in its font file — the semantic read a self-drawing
    /// component takes, with no engine type in it. A family the collection
    /// does not know answers an empty `Vec`; a face whose source cannot be
    /// loaded is omitted and reported.
    #[must_use]
    pub fn faces(&self, family: &str) -> Vec<FontFace> {
        self.0.faces(family)
    }

    /// Shapes `text` against `font`, wrapping lines at `max_width` when set.
    ///
    /// Self-drawing components (such as vector maps or charts) use this to
    /// shape text against the host's installed font stack without coupling to
    /// any shaper crate.
    #[must_use]
    pub fn shape(&self, text: &str, font: &ResolvedFont, max_width: Option<f32>) -> ShapedText {
        self.shape_request(&ShapeRequest::from_resolved(text, font, max_width))
    }

    /// Shapes `request` against this collection, returning positioned glyph
    /// runs, per-cluster glyph geometry, synthesis flags, and per-line metrics.
    #[must_use]
    pub fn shape_request(&self, request: &ShapeRequest<'_>) -> ShapedText {
        self.0.shape_request(request)
    }

    /// A stable identity for the collection behind this handle.
    ///
    /// Two handles onto the same collection report the same value; handles onto
    /// two different collections never do.
    #[must_use]
    pub fn identity(&self) -> usize {
        self.0.identity()
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use waterui_core::{Environment, Str};

    use super::{
        FontBytes, FontCollection, FontFace, FontFamilyName, FontFeature, FontProvider, FontSlant,
        FontSynthesis, FontTag, FontVariation, GenericFontFamily, NOT_INSTALLED, ShapeRequest,
        ShapedText,
    };
    use crate::font::{FontWeight, ResolvedFont};

    struct StaticProvider {
        family: &'static str,
        bytes: &'static [u8],
        index: u32,
    }

    impl FontProvider for StaticProvider {
        fn has_family(&self, family: &str) -> bool {
            family == self.family
        }

        fn families(&self) -> Vec<Str> {
            vec![Str::from_static(self.family)]
        }

        fn faces(&self, family: &str) -> Vec<FontFace> {
            if family == self.family {
                vec![FontFace::new(FontBytes::from(self.bytes), self.index)]
            } else {
                Vec::new()
            }
        }

        fn shape_request(&self, _request: &ShapeRequest<'_>) -> ShapedText {
            ShapedText::empty()
        }

        fn identity(&self) -> usize {
            core::ptr::from_ref(self) as usize
        }
    }

    /// An empty collection: these tests are about sharing, not about faces, and
    /// enumerating the runner's fonts would make them slow and host-dependent.
    fn empty() -> FontCollection {
        FontCollection::empty()
    }

    /// A host that installed no collection leaves the component a collection
    /// without faces, after reporting it.
    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "no font collection is installed")
    )]
    fn a_missing_collection_has_no_faces() {
        let collection = FontCollection::from_env(&Environment::new());
        assert!(collection.faces("Helvetica").is_empty());
    }

    /// Two components reading the environment get the same collection, not two
    /// copies of one. This is the whole point of the type: the defect it
    /// replaces was every component holding a collection of its own.
    #[test]
    fn two_components_share_one_collection() {
        let mut env = Environment::new();
        empty().install(&mut env);

        let first = FontCollection::from_env(&env);
        let second = FontCollection::from_env(&env);

        assert_eq!(
            first.identity(),
            second.identity(),
            "every component must read back the one collection the host installed"
        );
    }

    /// A child scope sees the collection its parent installed.
    #[test]
    fn an_extended_environment_keeps_the_collection() {
        let mut env = Environment::new();
        let installed = empty();
        let identity = installed.identity();
        installed.install(&mut env);

        let child = env.extending(7_u32);

        assert_eq!(FontCollection::from_env(&child).identity(), identity);
    }

    /// Two collections are two collections. Without this, the sharing test
    /// above would pass against a type that handed out a fresh one every time.
    #[test]
    fn separate_collections_are_told_apart() {
        assert_ne!(empty().identity(), empty().identity());
    }

    /// Nothing installed is a host bug, and it is reported as one rather than
    /// papered over with a collection built on the spot.
    #[test]
    #[should_panic(expected = "no font collection is installed in the environment")]
    fn reading_an_uninstalled_collection_names_the_host() {
        let _ = FontCollection::from_env(&Environment::new());
    }

    /// A host-supplied provider serves family discovery, semantic faces, and
    /// downcasts cleanly without exposing backend types in `waterui-text`.
    #[test]
    fn a_custom_provider_serves_faces_and_downcasts() {
        let collection = FontCollection::from_provider(StaticProvider {
            family: "Test Sans",
            bytes: b"fake-sfnt-bytes",
            index: 2,
        });
        assert!(collection.has_family("Test Sans"));
        assert!(!collection.has_family("Other"));
        assert_eq!(collection.families(), vec![Str::from_static("Test Sans")]);

        let faces = collection.faces("Test Sans");
        assert_eq!(faces.len(), 1);
        assert_eq!(faces[0].bytes().as_ref(), b"fake-sfnt-bytes");
        assert_eq!(faces[0].index(), 2);
        assert!(collection.faces("Other").is_empty());

        let provider = collection
            .provider::<StaticProvider>()
            .expect("concrete provider downcasts");
        assert_eq!(provider.family, "Test Sans");
    }

    /// Cloned `FontBytes` share a stable identity while distinct allocations
    /// are told apart.
    #[test]
    fn font_bytes_identity_tracks_shared_allocation() {
        let first = FontBytes::from(vec![1_u8, 2, 3, 4]);
        let cloned = first.clone();
        let distinct = FontBytes::from(vec![1_u8, 2, 3, 4]);
        assert_eq!(first.id(), cloned.id());
        assert_ne!(first.id(), distinct.id());
    }

    /// An empty collection reports no families and shapes nothing.
    #[test]
    fn empty_collection_discovers_and_shapes_nothing() {
        let collection = empty();
        assert!(!collection.has_family("Helvetica"));
        assert_eq!(collection.families(), [] as [suiteki::Str; 0]);

        let shaped = collection.shape("Hello", &ResolvedFont::new(14.0, FontWeight::Normal), None);
        assert!(shaped.runs().is_empty());
        assert_eq!(shaped.line_metrics(), []);
        assert_eq!(shaped.width(), 0.0);
        assert_eq!(shaped.height(), 0.0);

        let shaped_req = collection.shape_request(
            &ShapeRequest::new("Hello", 14.0)
                .family(GenericFontFamily::Monospace)
                .weight(700.0)
                .slant(FontSlant::Italic),
        );
        assert!(shaped_req.runs().is_empty());
        assert_eq!(shaped_req.line_metrics(), []);
    }

    /// `FontTag` parses valid 4-byte ASCII tags and rejects malformed ones.
    #[test]
    fn font_tag_parsing_and_formatting() {
        let tag = FontTag::parse("calt").expect("valid tag");
        assert_eq!(tag.bytes(), *b"calt");
        assert_eq!(format!("{tag}"), "calt");
        assert_eq!(FontTag::new(*b"wght"), FontTag::parse("wght").unwrap());
        assert_eq!(FontTag::parse("ss 1").unwrap().bytes(), *b"ss 1");
        assert_eq!(FontTag::parse("abc"), None);
        assert_eq!(FontTag::parse("abcde"), None);
        assert_eq!(FontTag::parse("ab\nc"), None);
        assert_eq!(FontTag::parse("ab\u{00E9}"), None);
    }

    /// `GenericFontFamily::parse` covers every CSS generic family keyword.
    #[test]
    fn generic_font_family_parses_css_keywords() {
        let cases = [
            ("sans-serif", GenericFontFamily::SansSerif),
            ("SERIF", GenericFontFamily::Serif),
            ("  monospace ", GenericFontFamily::Monospace),
            ("cursive", GenericFontFamily::Cursive),
            ("fantasy", GenericFontFamily::Fantasy),
            ("system-ui", GenericFontFamily::SystemUi),
            ("emoji", GenericFontFamily::Emoji),
            ("math", GenericFontFamily::Math),
            ("ui-sans-serif", GenericFontFamily::UiSansSerif),
            ("ui-serif", GenericFontFamily::UiSerif),
            ("ui-monospace", GenericFontFamily::UiMonospace),
            ("ui-rounded", GenericFontFamily::UiRounded),
            ("fangsong", GenericFontFamily::FangSong),
        ];
        for (input, expected) in cases {
            assert_eq!(GenericFontFamily::parse(input), Some(expected), "{input}");
        }
        assert_eq!(GenericFontFamily::parse("Roboto"), None);
        assert_eq!(GenericFontFamily::parse("very-long-unknown-family"), None);
    }

    /// `ShapeRequest` builder records every field cleanly and validates ranges.
    #[test]
    fn shape_request_builder_records_configuration() {
        let liga = FontFeature::new(FontTag::new(*b"liga"), 0);
        let wght = FontVariation::new(FontTag::new(*b"wght"), 650.0);
        let req = ShapeRequest::new("hello world", 15.0)
            .family("JetBrains Mono")
            .family(FontFamilyName::from(String::from("Fira Code")))
            .family(GenericFontFamily::Monospace)
            .font_weight(FontWeight::Bold)
            .slant(FontSlant::Oblique(Some(12.0)))
            .line_height(Some(20.0))
            .letter_spacing(0.5)
            .max_width(Some(120.0))
            .quantize(false)
            .feature(liga)
            .variation(wght)
            .family_range(0..5, [FontFamilyName::generic(GenericFontFamily::Serif)])
            .family_range(5..5, [FontFamilyName::generic(GenericFontFamily::Emoji)]);

        assert_eq!(req.text(), "hello world");
        assert!((req.size() - 15.0).abs() < f32::EPSILON);
        assert_eq!(req.get_families().len(), 3);
        assert!((req.get_weight() - 700.0).abs() < f32::EPSILON);
        assert_eq!(req.get_slant(), FontSlant::Oblique(Some(12.0)));
        assert_eq!(req.get_line_height(), Some(20.0));
        assert!((req.get_letter_spacing() - 0.5).abs() < f32::EPSILON);
        assert_eq!(req.get_max_width(), Some(120.0));
        assert!(!req.get_quantize());
        assert_eq!(req.get_features(), &[liga]);
        assert_eq!(req.get_variations(), &[wght]);
        assert_eq!(req.get_family_ranges().len(), 1);
        assert_eq!(req.get_family_ranges()[0].0, 0..5);
        assert!(!FontSynthesis::NONE.is_any());
        assert!(
            FontSynthesis {
                embolden: true,
                skew: None,
            }
            .is_any()
        );
    }

    /// Non-char-boundary `family_range` is a contract violation.
    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "ShapeRequest::family_range received invalid UTF-8 byte range")
    )]
    fn shape_request_rejects_non_char_boundary_range() {
        let req = ShapeRequest::new("你好世界", 14.0)
            .family_range(1..3, [FontFamilyName::generic(GenericFontFamily::Serif)]);
        assert_eq!(req.get_family_ranges(), []);
    }

    /// The faces a family answers carry its bytes and its index — the whole
    /// of the semantic read a self-drawing component takes.
    #[cfg(feature = "system-fonts")]
    #[test]
    fn a_family_answers_its_registered_faces() {
        let collection = FontCollection::system();
        let families = collection.families();
        assert!(
            !families.is_empty(),
            "the system collection enumerates its installed families"
        );
        let family = &families[0];
        assert!(collection.has_family(family));
        assert!(!collection.has_family("WaterUI test: no such family"));

        let faces = collection.faces(family);
        let repeated = collection.faces(family);

        assert!(
            !faces.is_empty(),
            "an installed family must answer at least one face"
        );
        for (face, again) in faces.iter().zip(repeated.iter()) {
            assert!(
                !face.bytes().as_ref().is_empty(),
                "a registered face carries its font's bytes"
            );
            assert_eq!(
                face.bytes().id(),
                again.bytes().id(),
                "repeated queries share cached FontBytes with a stable id"
            );
        }
    }

    /// System collection shapes plain text into positioned glyph runs with
    /// stable font byte identities and non-zero line metrics across calls.
    #[cfg(feature = "system-fonts")]
    #[test]
    fn system_collection_shapes_text_with_stable_font_ids() {
        let collection = FontCollection::system();
        let font = ResolvedFont::new(16.0, FontWeight::Normal);
        let first = collection.shape("Hello world", &font, None);
        let second = collection.shape("Hello again", &font, None);

        assert!(!first.runs().is_empty());
        assert!(first.width() > 0.0);
        assert!(first.height() > 0.0);
        assert_eq!(first.line_metrics().len(), 1);
        let metrics = first.line_metrics()[0];
        assert!(metrics.ascent > 0.0);
        assert!(metrics.baseline > 0.0);
        assert!(metrics.advance > 0.0);
        assert!(metrics.underline_size > 0.0);
        assert!(metrics.strikethrough_size > 0.0);
        assert_ne!(first.runs()[0].glyphs(), []);
        assert_eq!(
            first.runs()[0].font().bytes().id(),
            second.runs()[0].font().bytes().id(),
            "repeated shaping reuses the same cached FontBytes handle"
        );
    }

    /// Low-level `shape_request` exposes cluster-to-text mapping, cluster-local
    /// glyph geometry, wrapping line metrics, OpenType settings, slant, weight,
    /// and per-range family overrides across ASCII, CJK (Chinese, Japanese,
    /// Korean), and emoji.
    #[cfg(feature = "system-fonts")]
    #[test]
    fn shape_request_covers_clusters_metrics_styles_and_multibyte_text() {
        let collection = FontCollection::system();
        let sample = "Hello 中文 日本語 한국어 😀";
        let cjk_start = sample.find("中文").expect("Chinese substring");
        let cjk_end = cjk_start + "中文".len();

        let request = ShapeRequest::new(sample, 16.0)
            .family(GenericFontFamily::Monospace)
            .family(GenericFontFamily::SansSerif)
            .family(GenericFontFamily::Emoji)
            .weight(700.0)
            .slant(FontSlant::Italic)
            .quantize(false)
            .feature(FontFeature::new(FontTag::new(*b"liga"), 1))
            .variation(FontVariation::new(FontTag::new(*b"wght"), 700.0))
            .family_range(
                cjk_start..cjk_end,
                [FontFamilyName::generic(GenericFontFamily::Serif)],
            );

        let shaped = collection.shape_request(&request);
        assert!(!shaped.runs().is_empty());
        assert_eq!(shaped.line_metrics().len(), 1);
        let line = shaped.line_metrics()[0];
        assert!(line.ascent > 0.0);
        assert!(line.baseline > 0.0);
        assert!(line.advance > 0.0);

        let mut covered_bytes = 0usize;
        for run in shaped.runs() {
            assert_ne!(run.clusters(), []);
            assert_eq!(run.glyphs().len(), run.cluster_glyphs().len());
            for cluster in run.clusters() {
                assert!(cluster.text_range.start <= cluster.text_range.end);
                assert!(cluster.text_range.end <= sample.len());
                assert!(sample.is_char_boundary(cluster.text_range.start));
                assert!(sample.is_char_boundary(cluster.text_range.end));
                assert!(cluster.glyph_range.end <= run.cluster_glyphs().len());
                let glyphs = run.glyphs_for_cluster(cluster);
                assert_eq!(glyphs.len(), cluster.glyph_range.len());
                covered_bytes += cluster.text_range.len();
            }
        }
        assert_eq!(
            covered_bytes,
            sample.len(),
            "clusters across all runs cover every byte of the input text"
        );

        // Wrapping at a narrow width produces multiple line-metrics entries
        // with strictly increasing baselines.
        let wrapped = collection.shape_request(
            &ShapeRequest::new("one two three four five six seven eight", 16.0)
                .family(GenericFontFamily::SansSerif)
                .max_width(Some(60.0)),
        );
        assert!(wrapped.line_metrics().len() > 1);
        for pair in wrapped.line_metrics().windows(2) {
            assert!(pair[1].baseline > pair[0].baseline);
        }
    }

    /// A family the collection does not know is not an error: it answers an
    /// empty `Vec`.
    #[test]
    fn an_unknown_family_answers_no_faces() {
        assert!(empty().faces("WaterUI test: no such family").is_empty());
    }

    /// `FontBytes` crosses threads: a component hands a face's bytes to a
    /// worker that rasterizes or subsets it. The assertion is at compile
    /// time — the test fails to build, not to run, if the bound ever breaks.
    #[test]
    fn font_bytes_moves_between_threads() {
        fn assert_send_and_sync<T: Send + Sync>() {}
        assert_send_and_sync::<FontBytes>();
    }

    /// The message a component panics with has to say whose job the collection
    /// is, since the view that noticed could never have supplied it.
    #[test]
    fn the_panic_names_the_hosts_responsibility() {
        assert!(NOT_INSTALLED.contains("the host must install"));
    }

    /// A host with no font stack of its own gets one from the installer.
    #[test]
    fn the_installer_gives_a_bare_host_a_collection() {
        let mut env = Environment::new();
        crate::install_system_font_collection(&mut env);

        let installed = FontCollection::from_env(&env).identity();
        assert_eq!(FontCollection::from_env(&env).identity(), installed);
    }

    /// A host that owns its own font stack installs that one, and the installer
    /// leaves it alone rather than enumerating the system's fonts over the top.
    #[test]
    fn the_installer_yields_to_a_collection_the_host_already_owns() {
        let mut env = Environment::new();
        let owned = empty();
        let identity = owned.identity();
        owned.install(&mut env);

        crate::install_system_font_collection(&mut env);

        assert_eq!(FontCollection::from_env(&env).identity(), identity);
    }

    /// `U+2713 CHECK MARK` reports the `Zyyy` ("Common") script, so it reaches
    /// fonts only through the fallback tail of whatever script its run took —
    /// `Latn` for a bare `text("✓")`, which is the key this query uses. The
    /// collection must answer it with a face that maps the codepoint, and not
    /// the last-resort placeholder face, or it draws as tofu
    /// (water-rs/waterui#1370).
    #[cfg(feature = "system-fonts")]
    #[test]
    fn a_common_script_symbol_resolves_to_a_face_that_maps_it() {
        use parley::fontique::{QueryStatus, Script};

        let collection = FontCollection::system();
        let provider = collection
            .provider::<super::ParleySystemProvider>()
            .expect("system collection is backed by ParleySystemProvider");
        let mut state = provider.0.borrow_mut();
        let fonts = &mut state.fonts;
        let mut covered = None;
        {
            let mut query = fonts.collection.query(&mut fonts.source_cache);
            query.set_fallbacks(Script::from_bytes(*b"Latn"));
            query.matches_with(|font| {
                if font
                    .charmap()
                    .is_some_and(|charmap| charmap.map('\u{2713}').is_some_and(|glyph| glyph != 0))
                {
                    covered = Some(font.family.0);
                    QueryStatus::Stop
                } else {
                    QueryStatus::Continue
                }
            });
        }
        let covered = covered.expect("no face in the collection maps U+2713 CHECK MARK");
        let name = fonts.collection.family_name(covered).unwrap_or_default();
        assert_ne!(
            name, ".LastResort",
            "U+2713 resolved to the last-resort placeholder face: no real face answered it"
        );
    }
}
