//! Resource font registration and locale-aware fallback installation.
//!
//! `WaterUI` ships a known set of resource fonts (Roboto plus script-specific
//! Noto Sans families). Classification and fallback installation are shared by the
//! native loader (which scans `resources/fonts` directories) and the web
//! loader in [`super::web_fonts`] (which registers fonts fetched from a
//! manifest).
//!
//! The result is built **once per application**, installed into the root
//! environment as the shared `FontCollection`, and every window's text engine
//! is constructed from it. Building it per window meant scanning
//! the resource directories and enumerating the system's fonts again for each
//! one, and a self-drawn component reading the environment would have had no
//! single collection to read.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use parley::fontique::{Blob, Collection, FamilyId, Script, ScriptExt};
#[cfg(any(not(target_arch = "wasm32"), feature = "web"))]
use parley::fontique::{FallbackKey, FontInfo, GenericFamily};
use parley::{Alignment, AlignmentOptions, LayoutContext, StyleProperty};
use waterui_core::Str;
use waterui_text::{
    FontBytes, FontCollection, FontFace, FontFamilyName, FontProvider, FontSlant, FontSynthesis,
    GenericFontFamily, ShapeRequest, ShapedCluster, ShapedClusterGlyph, ShapedGlyph,
    ShapedLineMetrics, ShapedRun, ShapedText,
};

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
#[cfg(target_vendor = "apple")]
const SYMBOL_FALLBACK_FAMILIES: &[&str] = &[
    "Apple Symbols",
    "Zapf Dingbats",
    "Arial Unicode MS",
    ".LastResort",
];
/// See [`SYMBOL_FALLBACK_FAMILIES`].
#[cfg(target_os = "windows")]
const SYMBOL_FALLBACK_FAMILIES: &[&str] = &["Segoe UI Symbol"];
/// See [`SYMBOL_FALLBACK_FAMILIES`].
#[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
const SYMBOL_FALLBACK_FAMILIES: &[&str] = &["DejaVu Sans", "Noto Sans Symbols 2"];

/// Appends the platform's symbol faces to the tail of every script-keyed
/// fallback list.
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

const fn parley_generic_family(generic: GenericFontFamily) -> parley::style::GenericFamily {
    match generic {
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
        GenericFontFamily::SansSerif | _ => parley::style::GenericFamily::SansSerif,
    }
}

fn parley_family_name(entry: &FontFamilyName) -> parley::FontFamilyName<'_> {
    match entry {
        FontFamilyName::Named(name) => parley::FontFamilyName::Named(Cow::Borrowed(name)),
        FontFamilyName::Generic(generic) => {
            parley::FontFamilyName::Generic(parley_generic_family(*generic))
        }
        _ => parley::FontFamilyName::Generic(parley::style::GenericFamily::SansSerif),
    }
}

fn parley_family_list(families: &[FontFamilyName]) -> parley::FontFamily<'_> {
    if families.is_empty() {
        return parley::FontFamily::from(parley::style::GenericFamily::SansSerif);
    }
    let list: Vec<parley::FontFamilyName<'_>> = families.iter().map(parley_family_name).collect();
    parley::FontFamily::List(Cow::Owned(list))
}

fn emoji_parley_family_list(families: &[FontFamilyName]) -> parley::FontFamily<'_> {
    if families.is_empty() {
        return super::prepend_emoji_family([parley::FontFamilyName::Generic(
            parley::style::GenericFamily::SansSerif,
        )]);
    }
    super::prepend_emoji_family(families.iter().map(parley_family_name))
}

fn cache_blob(blobs: &mut BTreeMap<u64, FontBytes>, blob: &Blob<u8>) -> FontBytes {
    blobs
        .entry(blob.id())
        .or_insert_with(|| FontBytes::new(blob.clone()))
        .clone()
}

struct ParleyProviderState {
    fonts: parley::FontContext,
    layouts: LayoutContext<()>,
    blobs: BTreeMap<u64, FontBytes>,
}

/// Hydrolysis's private [`FontProvider`] over a shared `parley::FontContext`.
#[derive(Clone)]
pub(super) struct ParleyFontProvider {
    state: Rc<RefCell<ParleyProviderState>>,
}

impl ParleyFontProvider {
    /// Shares `fonts` behind a [`ParleyFontProvider`], appending the
    /// platform's symbol fallback tail before sharing.
    pub(super) fn new(mut fonts: parley::FontContext) -> Self {
        configure_fallbacks(&mut fonts.collection);
        Self {
            state: Rc::new(RefCell::new(ParleyProviderState {
                fonts,
                layouts: LayoutContext::new(),
                blobs: BTreeMap::new(),
            })),
        }
    }

    /// Clones the underlying `parley::FontContext` for shaping.
    pub(super) fn clone_context(&self) -> parley::FontContext {
        self.state.borrow().fonts.clone()
    }

    /// Runs `f` with mutable access to the underlying `parley::FontContext`.
    #[cfg(any(test, all(target_arch = "wasm32", feature = "web")))]
    pub(super) fn with_context<R>(&self, f: impl FnOnce(&mut parley::FontContext) -> R) -> R {
        f(&mut self.state.borrow_mut().fonts)
    }
}

fn build_parley_layout(
    fonts: &mut parley::FontContext,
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
        FontSlant::Italic => parley::FontStyle::Italic,
        FontSlant::Oblique(angle) => parley::FontStyle::Oblique(angle),
        FontSlant::Normal | _ => parley::FontStyle::Normal,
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
    super::push_emoji_cluster_families(&mut builder, text, |start| {
        let families = request
            .get_family_ranges()
            .iter()
            .rev()
            .find(|(span, _)| span.contains(&start))
            .map_or_else(
                || request.get_families(),
                |(_, families)| families.as_slice(),
            );
        emoji_parley_family_list(families)
    });

    let mut layout = builder.build(text);
    layout.set_alignment(Alignment::Start, AlignmentOptions::default());
    layout.break_all_lines(request.get_max_width());
    layout
}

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

impl FontProvider for ParleyFontProvider {
    fn has_family(&self, family: &str) -> bool {
        self.state
            .borrow_mut()
            .fonts
            .collection
            .family_id(family)
            .is_some()
    }

    fn families(&self) -> Vec<Str> {
        self.state
            .borrow_mut()
            .fonts
            .collection
            .family_names()
            .map(|name| Str::from(name.to_owned()))
            .collect()
    }

    fn faces(&self, family: &str) -> Vec<FontFace> {
        let mut state = self.state.borrow_mut();
        let ParleyProviderState { fonts, blobs, .. } = &mut *state;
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
        let mut state = self.state.borrow_mut();
        let ParleyProviderState {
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
        Rc::as_ptr(&self.state) as usize
    }
}

/// Wraps a Hydrolysis-owned `parley::FontContext` as a [`FontCollection`].
pub fn from_parley_context(fonts: parley::FontContext) -> FontCollection {
    FontCollection::from_provider(ParleyFontProvider::new(fonts))
}

#[cfg(not(target_arch = "wasm32"))]
use super::super::DeclaredFonts;

#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub use super::web_fonts::WebFonts;

/// The fallback role a resource face plays, recognized from its name.
///
/// The name is normalized (lowercased, spaces stripped) so the same rules
/// cover native file names (`NotoSansCJKsc-Regular.otf`) and web manifest
/// family names (`Noto Sans CJK SC`).
#[cfg(any(not(target_arch = "wasm32"), feature = "web"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FontRole {
    /// The generic sans-serif face (Roboto).
    Generic,
    /// Noto Sans's Latin, Greek and Cyrillic fallback coverage.
    LatinGreekCyrillic,
    /// The emoji face.
    Emoji,
    /// Han in its Simplified Chinese design.
    HaniSimplified,
    /// Han in its Traditional Chinese design.
    HaniTraditional,
    /// Han in its Japanese design.
    HaniJapanese,
    /// Han in its Korean design, and Hangul.
    HaniKorean,
    /// Arabic script.
    Arabic,
    /// Hebrew script.
    Hebrew,
    /// Thai script.
    Thai,
    /// Devanagari script.
    Devanagari,
}

#[cfg(any(not(target_arch = "wasm32"), feature = "web"))]
impl FontRole {
    /// The role the face `name` plays; `None` for a face that answers only
    /// to its own family name — an icon face, a text face a theme names.
    pub(super) fn of(name: &str) -> Option<Self> {
        let key = name.to_ascii_lowercase().replace(' ', "");
        if key == "notosans" || key.starts_with("notosans-") {
            return Some(Self::LatinGreekCyrillic);
        }
        let rules = [
            ("emoji", Self::Emoji),
            ("roboto", Self::Generic),
            ("notosanscjksc", Self::HaniSimplified),
            ("notosanscjktc", Self::HaniTraditional),
            ("notosanscjkjp", Self::HaniJapanese),
            ("notosanscjkkr", Self::HaniKorean),
            ("notosansarabic", Self::Arabic),
            ("notosanshebrew", Self::Hebrew),
            ("notosansthai", Self::Thai),
            ("notosansdevanagari", Self::Devanagari),
        ];
        rules
            .into_iter()
            .find(|(pattern, _)| key.contains(pattern))
            .map(|(_, role)| role)
    }
}

#[cfg(any(test, all(target_arch = "wasm32", feature = "web")))]
impl FontRole {
    /// Whether a reader whose language is `tag` — a BCP 47 tag, as
    /// `navigator.languages` lists them — reads text this role's face draws.
    ///
    /// The generic face draws Latin for every reader; the emoji face belongs
    /// to no language. Chinese reads the Traditional design under the `Hant`
    /// script or a Traditional region, and the Simplified one otherwise.
    pub(super) fn serves(self, tag: &str) -> bool {
        let mut subtags = tag.split(['-', '_']);
        let language = subtags.next().unwrap_or_default().to_ascii_lowercase();
        let mut script = None;
        let mut region = None;
        for subtag in subtags {
            if subtag.len() == 4 && subtag.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                script = Some(subtag.to_ascii_lowercase());
            } else if subtag.len() == 2 && subtag.bytes().all(|byte| byte.is_ascii_alphabetic())
                || subtag.len() == 3 && subtag.bytes().all(|byte| byte.is_ascii_digit())
            {
                region = Some(subtag.to_ascii_uppercase());
            }
        }
        let traditional_chinese = language == "zh"
            && (script.as_deref() == Some("hant")
                || script.is_none()
                    && region
                        .as_deref()
                        .is_some_and(|region| matches!(region, "TW" | "HK" | "MO")));
        match self {
            Self::Generic | Self::LatinGreekCyrillic => true,
            Self::Emoji => false,
            Self::HaniSimplified => language == "zh" && !traditional_chinese,
            Self::HaniTraditional => traditional_chinese,
            Self::HaniJapanese => language == "ja",
            Self::HaniKorean => language == "ko",
            Self::Arabic => matches!(
                language.as_str(),
                "ar" | "fa" | "ur" | "ps" | "sd" | "ug" | "ckb"
            ),
            Self::Hebrew => matches!(language.as_str(), "he" | "iw" | "yi"),
            Self::Thai => language == "th",
            Self::Devanagari => matches!(
                language.as_str(),
                "hi" | "mr" | "ne" | "sa" | "mai" | "kok" | "bho" | "doi"
            ),
        }
    }
}

/// Whether the face `name` loads before a web page's first frame, for a
/// visitor whose preferred languages are `languages`.
///
/// The page's default family, every face with no fallback role (selected by
/// its own name, so the first frame may draw it) and the generic face load
/// first; a script face loads first when one of the visitor's languages reads
/// that script. Every other face — the scripts the visitor does not read, and
/// the emoji face — loads after the first frame.
#[cfg(any(test, all(target_arch = "wasm32", feature = "web")))]
#[must_use]
pub fn loads_before_first_frame(name: &str, default_family: &str, languages: &[String]) -> bool {
    name == default_family
        || FontRole::of(name).is_none_or(|role| {
            matches!(role, FontRole::Generic | FontRole::LatinGreekCyrillic)
                || languages.iter().any(|language| role.serves(language))
        })
}

/// Font-family buckets recognized from `WaterUI`'s bundled resource fonts.
#[cfg(any(not(target_arch = "wasm32"), feature = "web"))]
#[derive(Default)]
pub(super) struct ResourceFontFamilies {
    generic: Vec<FamilyId>,
    latin_greek_cyrillic: Vec<FamilyId>,
    emoji: Vec<FamilyId>,
    hani_simplified: Vec<FamilyId>,
    hani_traditional: Vec<FamilyId>,
    hani_japanese: Vec<FamilyId>,
    hani_korean: Vec<FamilyId>,
    arabic: Vec<FamilyId>,
    hebrew: Vec<FamilyId>,
    thai: Vec<FamilyId>,
    devanagari: Vec<FamilyId>,
}

/// Install `families` for `key` ahead of any families a platform source
/// already registered: an application resource face outranks the platform
/// faces in its script's fallback list but never replaces them.
#[cfg(any(not(target_arch = "wasm32"), feature = "web"))]
fn set_fallbacks(
    collection: &mut Collection,
    key: impl Into<FallbackKey> + Copy,
    families: &[FamilyId],
) {
    if families.is_empty() {
        return;
    }
    let mut combined = families.to_vec();
    for family in collection.fallback_families(key) {
        if !combined.contains(&family) {
            combined.push(family);
        }
    }
    assert!(
        collection.set_fallbacks(key, combined.iter().copied()),
        "every key the loader installs is a fixed script fallback key the collection tracks"
    );
}

#[cfg(any(not(target_arch = "wasm32"), feature = "web"))]
impl ResourceFontFamilies {
    /// Classify registered font families into fallback buckets by font name
    /// (see [`FontRole::of`]).
    pub(super) fn classify(&mut self, name: &str, families: &[(FamilyId, Vec<FontInfo>)]) {
        let Some(role) = FontRole::of(name) else {
            return;
        };
        let bucket = match role {
            FontRole::Generic => &mut self.generic,
            FontRole::LatinGreekCyrillic => &mut self.latin_greek_cyrillic,
            FontRole::Emoji => &mut self.emoji,
            FontRole::HaniSimplified => &mut self.hani_simplified,
            FontRole::HaniTraditional => &mut self.hani_traditional,
            FontRole::HaniJapanese => &mut self.hani_japanese,
            FontRole::HaniKorean => &mut self.hani_korean,
            FontRole::Arabic => &mut self.arabic,
            FontRole::Hebrew => &mut self.hebrew,
            FontRole::Thai => &mut self.thai,
            FontRole::Devanagari => &mut self.devanagari,
        };
        bucket.extend(families.iter().map(|(family_id, _)| *family_id));
    }

    /// Install generic-family defaults and script fallbacks, including
    /// locale-specific Han families.
    pub(super) fn install(&self, collection: &mut Collection) {
        if !self.generic.is_empty() {
            collection.set_generic_families(GenericFamily::SansSerif, self.generic.iter().copied());
            collection
                .set_generic_families(GenericFamily::UiSansSerif, self.generic.iter().copied());
            collection.set_generic_families(GenericFamily::SystemUi, self.generic.iter().copied());
        }
        if !self.emoji.is_empty() {
            collection.set_generic_families(GenericFamily::Emoji, self.emoji.iter().copied());
        }

        for script in [
            Script::from_bytes(*b"Latn"),
            Script::from_bytes(*b"Grek"),
            Script::from_bytes(*b"Cyrl"),
        ] {
            set_fallbacks(collection, script, &self.latin_greek_cyrillic);
        }

        let hani = Script::from_bytes(*b"Hani");
        set_fallbacks(collection, hani, &self.hani_simplified);
        for locale in ["zh", "zh-CN", "zh-SG"] {
            set_fallbacks(collection, (hani, locale), &self.hani_simplified);
        }
        for locale in ["zh-Hant", "zh-TW", "zh-HK", "zh-MO"] {
            set_fallbacks(collection, (hani, locale), &self.hani_traditional);
        }
        set_fallbacks(collection, (hani, "ja"), &self.hani_japanese);
        set_fallbacks(collection, (hani, "ko"), &self.hani_korean);
        // Hangul text selects the Hang script, not Hani: the KR face a host
        // bundles for Korean must answer that key too or it sits unreachable.
        set_fallbacks(collection, Script::from_bytes(*b"Hang"), &self.hani_korean);
        set_fallbacks(collection, Script::from_bytes(*b"Arab"), &self.arabic);
        set_fallbacks(collection, Script::from_bytes(*b"Hebr"), &self.hebrew);
        set_fallbacks(collection, Script::from_bytes(*b"Thai"), &self.thai);
        set_fallbacks(collection, Script::from_bytes(*b"Deva"), &self.devanagari);
    }
}

/// Whether `path` names a font file this loader registers.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn is_font_file(path: &std::path::Path) -> bool {
    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("ttf" | "otf" | "ttc" | "otc")
    )
}

/// The directory an application's staged fonts live in.
///
/// Everywhere but Android that is the fonts directory the host installed. An
/// Android package namespaces exactly one asset tree, the `waterui_assets`
/// bundle `HydrolysisEnvironment` syncs, and the host application wins every
/// path shared beside it (water-rs/waterui#2348), so the build stages the
/// faces inside that bundle and they are read from there.
#[cfg(not(target_arch = "wasm32"))]
fn staged_fonts_dir(resources: &waterui_backend_core::ResourceContext) -> std::path::PathBuf {
    #[cfg(target_os = "android")]
    return resources
        .assets()
        .join(waterui_assets_core::STAGED_FONTS_DIR);
    #[cfg(not(target_os = "android"))]
    resources.fonts().to_path_buf()
}

/// The platform's own fonts plus every font file under the application's
/// staged fonts directory and every file of the environment's
/// [`DeclaredFonts`], with the recognized script fallbacks installed.
///
/// The platform's own faces are the ones `fontique` enumerates, except on
/// Android: fontique's Android backend reads the deprecated
/// `/system/etc/fonts.xml` under `/system` only and keeps a single family
/// per script or locale, so `android_fonts::platform_font_context`
/// registers the faces `ASystemFontIterator` enumerates, keyed by the
/// locale the platform declares. The application's half is the same on
/// every target.
///
/// The fonts directory is `staged_fonts_dir` of the environment's
/// [`waterui_backend_core::ResourceContext`] and is never probed from the process's
/// working directory or executable location, so an embedded host's fonts come
/// from the roots it installed. An environment without one breaks the host's
/// contract: a debug build panics, a release build logs it and loads only the
/// declared and system fonts.
///
/// A fonts directory, a directory entry or a declared font file that cannot
/// be read is logged naming the path and skipped: the collection carries the
/// fonts that did load.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn native_collection(env: &waterui_core::Environment) -> FontCollection {
    let root = waterui_backend_core::ResourceContext::from_environment(env).map(staged_fonts_dir);
    if root.is_none() {
        waterui_core::contract_violation!(
            "the host installed no ResourceContext, so only the declared and system fonts load"
        );
    }
    let mut resource_fonts = ResourceFontFamilies::default();
    #[cfg(target_os = "android")]
    let mut font_cx = super::android_fonts::platform_font_context();
    #[cfg(not(target_os = "android"))]
    let mut font_cx = parley::FontContext::new();
    if let Some(root) = root.filter(|root| root.is_dir()) {
        match std::fs::read_dir(&root) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            tracing::error!(
                                "hydrolysis native font loader failed to read an entry in `{}`: {error}; the entry is skipped",
                                root.display()
                            );
                            continue;
                        }
                    };
                    let path = entry.path();
                    if !is_font_file(&path) {
                        continue;
                    }
                    register_font_file(&mut font_cx, &mut resource_fonts, &path);
                }
            }
            Err(error) => tracing::error!(
                "hydrolysis native font loader failed to read `{}`: {error}; the staged fonts are not loaded",
                root.display()
            ),
        }
    }
    if let Some(declared) = env.get::<DeclaredFonts>() {
        for path in declared.paths() {
            register_font_file(&mut font_cx, &mut resource_fonts, path);
        }
    }
    resource_fonts.install(&mut font_cx.collection);
    from_parley_context(font_cx)
}

/// Registers the font file at `path` into `font_cx` and classifies its
/// families into `resource_fonts` by file name.
#[cfg(not(target_arch = "wasm32"))]
fn register_font_file(
    font_cx: &mut parley::FontContext,
    resource_fonts: &mut ResourceFontFamilies,
    path: &std::path::Path,
) {
    use parley::fontique::Blob;
    use std::sync::Arc;

    let font_data = match std::fs::read(path) {
        Ok(font_data) => font_data,
        Err(error) => {
            tracing::error!(
                "hydrolysis native font loader failed to read `{}`: {error}; the font is not loaded",
                path.display()
            );
            return;
        }
    };
    let families = font_cx
        .collection
        .register_fonts(Blob::new(Arc::new(font_data)), None);
    if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
        resource_fonts.classify(file_name, &families);
    } else {
        tracing::error!(
            "hydrolysis native font loader found a font path without UTF-8 file name: `{}`; its families join no script fallback",
            path.display()
        );
    }
    tracing::debug!(
        target: "waterui::hydrolysis::fonts",
        path = %path.display(),
        families = families.len(),
        "registered native Hydrolysis font"
    );
}

/// A collection carrying only the faces fontique discovers on the system —
/// for a wasm32 window without a font manifest, where there is no resource
/// directory to scan and no `WebFonts` collection to build on.
#[cfg(target_arch = "wasm32")]
pub fn system_collection() -> FontCollection {
    from_parley_context(parley::FontContext::new())
}

/// Raw data of the default face of an installed font `family`, resolved
/// through system font discovery as a runtime resolves a named family. The
/// repository commits no fonts: `backends/hydrolysis/test-fonts/install.py`
/// installs the fixtures, and a family that is not installed fails naming it.
#[cfg(test)]
pub fn installed_font_bytes(family: &str) -> std::sync::Arc<[u8]> {
    let mut collection =
        parley::fontique::Collection::new(parley::fontique::CollectionOptions::default());
    let info = collection.family_by_name(family).unwrap_or_else(|| {
        panic!(
            "font family `{family}` is not installed; install the test fonts with \
             `uv run backends/hydrolysis/test-fonts/install.py`"
        )
    });
    let face = info
        .default_font()
        .unwrap_or_else(|| panic!("the installed `{family}` family carries no face"));
    std::sync::Arc::from(
        face.load(None)
            .unwrap_or_else(|| panic!("the installed `{family}` face failed to load"))
            .as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::{FontRole, loads_before_first_frame};

    fn languages(tags: &[&str]) -> Vec<String> {
        tags.iter().map(ToString::to_string).collect()
    }

    /// A staged resource root under `dir`: the fonts directory a non-Android
    /// host installs, carrying `files`, and the environment an application
    /// is constructed in.
    #[cfg(not(target_arch = "wasm32"))]
    fn staged_environment(
        dir: &std::path::Path,
        files: &[(&str, &[u8])],
    ) -> (waterui_core::Environment, std::path::PathBuf) {
        let fonts = dir.join("fonts");
        std::fs::create_dir_all(&fonts).expect("the staged fonts directory is created");
        for (name, bytes) in files {
            std::fs::write(fonts.join(name), bytes).expect("a staged file is written");
        }
        let mut env = waterui_core::Environment::new();
        env.insert(waterui_backend_core::ResourceContext::new(
            dir.join("waterui_assets"),
            &fonts,
        ));
        (env, fonts)
    }

    /// The application's own faces reach the collection every native target
    /// builds, and reach it as the fallback role their file name names: a
    /// staged Roboto is the collection's sans-serif, which no platform's
    /// unconfigured collection resolves to a family of that name
    /// (water-rs/waterui#2433).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_staged_face_is_registered_with_its_fallback_role() {
        let roboto = super::installed_font_bytes("Roboto");
        let dir = tempfile::tempdir().expect("tempdir");
        let (env, _) = staged_environment(
            dir.path(),
            &[
                ("Roboto-Regular.ttf", &roboto),
                // Only font files are read: the loader panics on a file it
                // cannot parse, so a stray manifest beside the faces would
                // take the process down.
                ("waterui-fonts.json", b"{}"),
            ],
        );

        super::native_collection(&env)
            .provider::<super::ParleyFontProvider>()
            .expect("native_collection uses ParleyFontProvider")
            .with_context(|fonts| {
                let staged = fonts
                    .collection
                    .family_id("Roboto")
                    .expect("the staged face's family is registered");
                assert!(
                    fonts
                        .collection
                        .generic_families(parley::fontique::GenericFamily::SansSerif)
                        .any(|family| family == staged),
                    "the staged generic face answers sans-serif"
                );
            });
    }

    /// A face a dependency declares is registered too, wherever its file
    /// sits — an icon crate's fetched face is never inside the staged tree.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_declared_face_is_registered_from_outside_the_staged_tree() {
        let bungee = super::installed_font_bytes("Bungee Color");
        let dir = tempfile::tempdir().expect("tempdir");
        let declared = dir.path().join("BungeeColor-Regular.ttf");
        std::fs::write(&declared, &bungee).expect("the declared face is written");
        let (mut env, _) = staged_environment(dir.path(), &[]);
        env.insert(crate::text::DeclaredFonts::new([declared]));

        super::native_collection(&env)
            .provider::<super::ParleyFontProvider>()
            .expect("native_collection uses ParleyFontProvider")
            .with_context(|fonts| {
                assert!(
                    fonts.collection.family_id("Bungee Color").is_some(),
                    "the declared face's family is registered"
                );
            });
    }

    /// An application that staged nothing still gets the platform's own
    /// faces — the collection is the platform's plus the application's,
    /// never one or the other.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_platform_s_own_faces_are_always_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut env = waterui_core::Environment::new();
        env.insert(waterui_backend_core::ResourceContext::new(
            dir.path().join("waterui_assets"),
            dir.path().join("fonts"),
        ));

        let collection = super::native_collection(&env);
        let first_family = collection
            .provider::<super::ParleyFontProvider>()
            .expect("native_collection uses ParleyFontProvider")
            .with_context(|fonts| {
                fonts
                    .collection
                    .family_names()
                    .next()
                    .map(ToString::to_string)
            })
            .expect("the platform's collection enumerates its faces");
        assert!(
            !collection.faces(&first_family).is_empty(),
            "FontProvider::faces exposes the platform family's faces"
        );
        let font =
            waterui_text::font::ResolvedFont::new(16.0, waterui_text::font::FontWeight::Normal);
        let shaped_a = collection.shape("Hello map", &font, None);
        let shaped_b = collection.shape("Hello world", &font, None);
        assert!(!shaped_a.runs().is_empty());
        assert_eq!(
            shaped_a.runs()[0].font().bytes().id(),
            shaped_b.runs()[0].font().bytes().id(),
            "repeated shaping reuses cached FontBytes with a stable id"
        );
    }

    /// `U+2713 CHECK MARK` reports the `Zyyy` ("Common") script, so it reaches
    /// fonts only through the fallback tail configured by `ParleyFontProvider`
    /// (water-rs/waterui#1370).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_common_script_symbol_resolves_to_a_face_that_maps_it() {
        use parley::fontique::{QueryStatus, Script};

        let dir = tempfile::tempdir().expect("tempdir");
        let mut env = waterui_core::Environment::new();
        env.insert(waterui_backend_core::ResourceContext::new(
            dir.path().join("waterui_assets"),
            dir.path().join("fonts"),
        ));

        super::native_collection(&env)
            .provider::<super::ParleyFontProvider>()
            .expect("native_collection uses ParleyFontProvider")
            .with_context(|fonts| {
                let mut covered = None;
                {
                    let mut query = fonts.collection.query(&mut fonts.source_cache);
                    query.set_fallbacks(Script::from_bytes(*b"Latn"));
                    query.matches_with(|font| {
                        if font.charmap().is_some_and(|charmap| {
                            charmap.map('\u{2713}').is_some_and(|glyph| glyph != 0)
                        }) {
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
            });
    }

    #[test]
    fn chinese_reads_the_simplified_or_traditional_design_by_script_and_region() {
        for tag in ["zh", "zh-CN", "zh-Hans", "zh-Hans-HK", "zh-SG"] {
            assert!(FontRole::HaniSimplified.serves(tag), "{tag}");
            assert!(!FontRole::HaniTraditional.serves(tag), "{tag}");
        }
        for tag in ["zh-TW", "zh-HK", "zh-Hant", "zh-Hant-CN", "zh-MO"] {
            assert!(FontRole::HaniTraditional.serves(tag), "{tag}");
            assert!(!FontRole::HaniSimplified.serves(tag), "{tag}");
        }
        assert!(FontRole::HaniJapanese.serves("ja-JP"));
        assert!(FontRole::HaniKorean.serves("ko"));
        assert!(!FontRole::HaniJapanese.serves("zh-CN"));
    }

    #[test]
    fn the_first_frame_waits_for_the_faces_the_visitor_reads() {
        let zh = languages(&["zh-CN", "en-US"]);
        assert!(loads_before_first_frame("Roboto", "Roboto", &zh));
        assert!(loads_before_first_frame("Noto Sans CJK SC", "Roboto", &zh));
        assert!(!loads_before_first_frame("Noto Sans CJK JP", "Roboto", &zh));
        assert!(!loads_before_first_frame("Noto Sans Arabic", "Roboto", &zh));
        assert!(!loads_before_first_frame("Noto Color Emoji", "Roboto", &zh));
        // A face with no fallback role is selected by name, so the first
        // frame may draw it.
        assert!(loads_before_first_frame("Material Icons", "Roboto", &zh));
        // The default family loads first whatever its role.
        assert!(loads_before_first_frame(
            "Noto Sans CJK JP",
            "Noto Sans CJK JP",
            &zh
        ));
        // With no preferred language only the generic face is needed.
        assert!(loads_before_first_frame("Roboto", "Inter", &[]));
        assert!(loads_before_first_frame("Noto Sans", "Roboto", &[]));
        assert!(!loads_before_first_frame("Noto Sans Hebrew", "Roboto", &[]));
    }

    #[test]
    fn noto_sans_is_a_script_fallback_not_the_default_generic_face() {
        for name in ["Noto Sans", "NotoSans-Regular.ttf", "NotoSans-Bold.ttf"] {
            assert_eq!(FontRole::of(name), Some(FontRole::LatinGreekCyrillic));
        }
        assert_eq!(FontRole::of("Roboto"), Some(FontRole::Generic));
        assert_eq!(
            FontRole::of("Noto Sans CJK SC"),
            Some(FontRole::HaniSimplified)
        );
        assert_eq!(FontRole::of("Noto Sans Arabic"), Some(FontRole::Arabic));
        assert_eq!(FontRole::of("Noto Sans Cherokee"), None);
    }

    /// Semantic family discovery (`has_family` and `families`) exposes staged
    /// and declared faces alongside platform faces without downcasting.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn semantic_family_discovery_sees_staged_and_declared_fonts() {
        let roboto = super::installed_font_bytes("Roboto");
        let bungee = super::installed_font_bytes("Bungee Color");
        let dir = tempfile::tempdir().expect("tempdir");
        let declared = dir.path().join("BungeeColor-Regular.ttf");
        std::fs::write(&declared, &bungee).expect("the declared face is written");
        let (mut env, _) = staged_environment(dir.path(), &[("Roboto-Regular.ttf", &roboto)]);
        env.insert(crate::text::DeclaredFonts::new([declared]));

        let collection = super::native_collection(&env);
        assert!(collection.has_family("Roboto"));
        assert!(collection.has_family("Bungee Color"));
        assert!(!collection.has_family("WaterUI test: no such family"));
        let families = collection.families();
        assert!(families.iter().any(|name| name.as_str() == "Roboto"));
        assert!(families.iter().any(|name| name.as_str() == "Bungee Color"));
    }

    /// An isolated collection carrying a single regular face must report
    /// synthetic embolden and skew flags when asked for bold italic.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parley_provider_reports_synthetic_bold_and_oblique() {
        use parley::fontique::{Blob, Collection, CollectionOptions};
        use waterui_text::{FontSlant, ShapeRequest};

        let roboto = super::installed_font_bytes("Roboto");
        let mut isolated_cx = parley::FontContext {
            collection: Collection::new(CollectionOptions {
                shared: false,
                system_fonts: false,
            }),
            source_cache: parley::fontique::SourceCache::default(),
        };
        isolated_cx
            .collection
            .register_fonts(Blob::new(std::sync::Arc::new(roboto.to_vec())), None);
        let isolated = super::from_parley_context(isolated_cx);
        assert!(isolated.has_family("Roboto"));
        assert!(!isolated.has_family("Bungee Color"));

        let bold_italic = isolated.shape_request(
            &ShapeRequest::new("Hello", 16.0)
                .family("Roboto")
                .weight(700.0)
                .slant(FontSlant::Italic)
                .quantize(false),
        );
        assert_eq!(bold_italic.runs().len(), 1);
        assert_eq!(bold_italic.line_metrics().len(), 1);
        let metrics = bold_italic.line_metrics()[0];
        assert!(metrics.ascent > 0.0);
        assert!(metrics.baseline > 0.0);
        assert!(metrics.advance > 0.0);
        assert!(metrics.underline_size > 0.0);
        assert!(metrics.strikethrough_size > 0.0);
        let synthesis = bold_italic.runs()[0].synthesis();
        assert!(
            synthesis.embolden,
            "single regular face must request synthetic embolden for weight 700"
        );
        assert!(
            synthesis.skew.is_some(),
            "single regular face must request synthetic skew for italic"
        );
    }

    /// `ShapeRequest::family_range` routes the overridden byte range to the
    /// requested face while leaving surrounding text on the default stack.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parley_provider_routes_family_ranges_to_distinct_faces() {
        use parley::fontique::{Blob, Collection, CollectionOptions};
        use waterui_text::{FontFamilyName, FontFeature, FontTag, FontVariation, ShapeRequest};

        let roboto = super::installed_font_bytes("Roboto");
        let bungee = super::installed_font_bytes("Bungee Color");
        let mut two_face_cx = parley::FontContext {
            collection: Collection::new(CollectionOptions {
                shared: false,
                system_fonts: false,
            }),
            source_cache: parley::fontique::SourceCache::default(),
        };
        two_face_cx
            .collection
            .register_fonts(Blob::new(std::sync::Arc::new(roboto.to_vec())), None);
        two_face_cx
            .collection
            .register_fonts(Blob::new(std::sync::Arc::new(bungee.to_vec())), None);
        let two_face = super::from_parley_context(two_face_cx);
        let ranged = two_face.shape_request(
            &ShapeRequest::new("AB CD", 16.0)
                .family("Roboto")
                .feature(FontFeature::new(FontTag::new(*b"liga"), 1))
                .variation(FontVariation::new(FontTag::new(*b"wght"), 400.0))
                .family_range(3..5, [FontFamilyName::from("Bungee Color")]),
        );
        assert!(
            ranged.runs().len() >= 2,
            "family_range must split the text into distinct font runs"
        );
        assert!(
            ranged
                .runs()
                .iter()
                .any(|run| run.font().bytes().as_ref() == roboto.as_ref()),
            "default range resolves to Roboto"
        );
        assert!(
            ranged
                .runs()
                .iter()
                .any(|run| run.font().bytes().as_ref() == bungee.as_ref()),
            "overridden range resolves to Bungee Color"
        );
    }

    /// Native Hydrolysis collection shapes mixed ASCII, CJK (Chinese, Japanese,
    /// Korean), and emoji with valid UTF-8 cluster ranges and glyph slices.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parley_provider_shapes_multibyte_clusters_and_line_metrics() {
        use waterui_text::{GenericFontFamily, ShapeRequest};

        let roboto = super::installed_font_bytes("Roboto");
        let dir = tempfile::tempdir().expect("tempdir");
        let (env, _) = staged_environment(dir.path(), &[("Roboto-Regular.ttf", &roboto)]);
        let native = super::native_collection(&env);
        let sample = "Term 中文 日本語 한국어 😀";
        let shaped = native.shape_request(
            &ShapeRequest::new(sample, 14.0)
                .family("Roboto")
                .family(GenericFontFamily::Monospace)
                .family(GenericFontFamily::Emoji)
                .quantize(false),
        );
        assert!(!shaped.runs().is_empty());
        assert_eq!(shaped.line_metrics().len(), 1);
        let mut covered = 0usize;
        for run in shaped.runs() {
            assert_eq!(run.glyphs().len(), run.cluster_glyphs().len());
            for cluster in run.clusters() {
                assert!(sample.is_char_boundary(cluster.text_range.start));
                assert!(sample.is_char_boundary(cluster.text_range.end));
                assert_eq!(
                    run.glyphs_for_cluster(cluster).len(),
                    cluster.glyph_range.len()
                );
                covered += cluster.text_range.len();
            }
        }
        assert_eq!(covered, sample.len());
    }

    #[test]
    fn emoji_parley_family_list_prepends_and_deduplicates_emoji_generic() {
        use std::borrow::Cow;
        use waterui_text::{FontFamilyName, GenericFontFamily};

        assert_eq!(
            super::emoji_parley_family_list(&[]),
            parley::FontFamily::List(Cow::Owned(vec![
                parley::FontFamilyName::Generic(parley::GenericFamily::Emoji),
                parley::FontFamilyName::Generic(parley::GenericFamily::SansSerif),
            ]))
        );
        let families = [
            FontFamilyName::from("Menlo"),
            FontFamilyName::from(GenericFontFamily::Monospace),
            FontFamilyName::from(GenericFontFamily::Emoji),
        ];
        assert_eq!(
            super::emoji_parley_family_list(&families),
            parley::FontFamily::List(Cow::Owned(vec![
                parley::FontFamilyName::Generic(parley::GenericFamily::Emoji),
                parley::FontFamilyName::Named(Cow::Borrowed("Menlo")),
                parley::FontFamilyName::Generic(parley::GenericFamily::Monospace),
            ]))
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn test_font_bytes(file: &str) -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("test-fonts")
                .join(file),
        )
        .unwrap_or_else(|err| panic!("the test-fonts setup generates {file}: {err}"))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn isolated_font_collection(faces: &[(&str, &[u8], bool)]) -> waterui_text::FontCollection {
        use parley::fontique::{Blob, Collection, CollectionOptions};

        let mut cx = parley::FontContext {
            collection: Collection::new(CollectionOptions {
                shared: false,
                system_fonts: false,
            }),
            source_cache: parley::fontique::SourceCache::default(),
        };
        let mut resource_fonts = super::ResourceFontFamilies::default();
        for &(name, bytes, classify) in faces {
            let registered = cx
                .collection
                .register_fonts(Blob::new(std::sync::Arc::new(bytes.to_vec())), None);
            if classify {
                resource_fonts.classify(name, &registered);
            }
        }
        resource_fonts.install(&mut cx.collection);
        super::from_parley_context(cx)
    }

    /// Whether the collection's `GenericFamily::Emoji` faces map every
    /// codepoint in `codepoints`.
    #[cfg(not(target_arch = "wasm32"))]
    fn emoji_generic_covers(
        collection: &waterui_text::FontCollection,
        codepoints: &[char],
    ) -> bool {
        use parley::fontique::GenericFamily;
        use skrifa::MetadataProvider as _;

        collection
            .provider::<super::ParleyFontProvider>()
            .expect("collection uses ParleyFontProvider")
            .with_context(|fonts| {
                let emoji_families: Vec<_> = fonts
                    .collection
                    .generic_families(GenericFamily::Emoji)
                    .collect();
                for family_id in emoji_families {
                    let Some(info) = fonts.collection.family(family_id) else {
                        continue;
                    };
                    if info.fonts().iter().any(|font| {
                        let Some(blob) = font.load(Some(&mut fonts.source_cache)) else {
                            return false;
                        };
                        let Ok(face) = skrifa::FontRef::from_index(blob.data(), font.index())
                        else {
                            return false;
                        };
                        let charmap = face.charmap();
                        codepoints
                            .iter()
                            .all(|&ch| charmap.map(ch).is_some_and(|glyph| glyph.to_u32() != 0))
                    }) {
                        return true;
                    }
                }
                false
            })
    }

    /// `ParleyFontProvider::shape_request` must prioritize `GenericFamily::Emoji`
    /// for emoji-presentation grapheme clusters so ZWJ sequences such as `👩‍💻`
    /// shape as a single ligated emoji cluster instead of splitting across text
    /// and emoji faces (water-rs/waterui#5890).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parley_provider_shapes_zwj_emoji_as_single_cluster() {
        use waterui_text::{GenericFontFamily, ShapeRequest};

        let dir = tempfile::tempdir().expect("tempdir");
        let (env, _) = staged_environment(dir.path(), &[]);
        let native = super::native_collection(&env);

        let sample = "👩‍💻";
        let shaped = native.shape_request(
            &ShapeRequest::new(sample, 16.0)
                .family("Menlo")
                .family(GenericFontFamily::Monospace)
                .family(GenericFontFamily::Emoji)
                .quantize(false),
        );

        let mut covered = 0usize;
        for run in shaped.runs() {
            assert_eq!(run.glyphs().len(), run.cluster_glyphs().len());
            for cluster in run.clusters() {
                assert!(sample.is_char_boundary(cluster.text_range.start));
                assert!(sample.is_char_boundary(cluster.text_range.end));
                covered += cluster.text_range.len();
            }
        }
        assert_eq!(covered, sample.len());

        let has_zwj_emoji_face = emoji_generic_covers(&native, &['\u{1F469}', '\u{1F4BB}']);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        assert!(
            has_zwj_emoji_face,
            "macOS and Windows system emoji faces must cover U+1F469 and U+1F4BB"
        );
        if has_zwj_emoji_face {
            assert_eq!(
                shaped.runs().len(),
                1,
                "ZWJ emoji sequence must stay in a single font run rather than splitting across text and emoji faces"
            );
            let run = &shaped.runs()[0];
            assert_eq!(
                run.clusters().len(),
                1,
                "ZWJ emoji sequence must shape into a single cluster"
            );
            assert_eq!(run.clusters()[0].text_range, 0..sample.len());
            assert_eq!(
                run.glyphs().len(),
                1,
                "ZWJ emoji sequence must ligate into a single glyph"
            );
            assert_ne!(run.glyphs()[0].id, 0, "ZWJ emoji glyph must not be .notdef");
        }
    }

    /// Mixed CJK (Chinese, Japanese, Korean), ASCII, and ZWJ emoji text shaped
    /// through `ParleyFontProvider::shape_request` must cover every byte on
    /// valid UTF-8 boundaries and keep the ZWJ emoji sequence intact.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parley_provider_shapes_mixed_cjk_ascii_and_zwj_emoji() {
        use waterui_text::{GenericFontFamily, ShapeRequest};

        let dir = tempfile::tempdir().expect("tempdir");
        let (env, _) = staged_environment(dir.path(), &[]);
        let native = super::native_collection(&env);

        let zwj = "👩‍💻";
        let sample = "中文 日本語 한국어 👩‍💻 text";
        let zwj_start = sample.find(zwj).expect("sample contains ZWJ emoji");
        let zwj_range = zwj_start..zwj_start + zwj.len();

        let shaped = native.shape_request(
            &ShapeRequest::new(sample, 16.0)
                .family("Menlo")
                .family(GenericFontFamily::Monospace)
                .family(GenericFontFamily::Emoji)
                .quantize(false),
        );
        assert!(!shaped.runs().is_empty());
        assert_eq!(shaped.line_metrics().len(), 1);

        let mut covered = 0usize;
        let mut zwj_clusters = Vec::new();
        for (run_idx, run) in shaped.runs().iter().enumerate() {
            assert_eq!(run.glyphs().len(), run.cluster_glyphs().len());
            for cluster in run.clusters() {
                assert!(sample.is_char_boundary(cluster.text_range.start));
                assert!(sample.is_char_boundary(cluster.text_range.end));
                assert_eq!(
                    run.glyphs_for_cluster(cluster).len(),
                    cluster.glyph_range.len()
                );
                covered += cluster.text_range.len();
                if cluster.text_range.start < zwj_range.end
                    && cluster.text_range.end > zwj_range.start
                {
                    zwj_clusters.push((
                        run_idx,
                        cluster.text_range.clone(),
                        run.glyphs_for_cluster(cluster).to_vec(),
                    ));
                }
            }
        }
        assert_eq!(covered, sample.len());

        let has_zwj_emoji_face = emoji_generic_covers(&native, &['\u{1F469}', '\u{1F4BB}']);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        assert!(
            has_zwj_emoji_face,
            "macOS and Windows system emoji faces must cover U+1F469 and U+1F4BB"
        );
        if has_zwj_emoji_face {
            assert_eq!(
                zwj_clusters.len(),
                1,
                "ZWJ emoji inside mixed CJK/ASCII text must stay a single cluster"
            );
            assert_eq!(zwj_clusters[0].1, zwj_range);
            assert_eq!(zwj_clusters[0].2.len(), 1);
            assert_ne!(zwj_clusters[0].2[0].id, 0);
        }
    }

    /// Variation selectors U+FE0E (text presentation) and U+FE0F (emoji
    /// presentation) must control whether `ParleyFontProvider::shape_request`
    /// promotes a cluster to the colour emoji face ahead of a monochrome text
    /// face that also maps the same codepoint.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parley_provider_respects_emoji_and_text_variation_selectors() {
        use waterui_text::ShapeRequest;

        let dejavu = test_font_bytes("DejaVuSansEmojiCoverage.ttf");
        let noto_emoji = test_font_bytes("NotoColorEmojiSubset.ttf");
        let isolated = isolated_font_collection(&[
            ("DejaVuSansEmojiCoverage.ttf", &dejavu, false),
            ("NotoColorEmojiSubset.ttf", &noto_emoji, true),
        ]);

        // Default emoji presentation (U+1F600) and explicit emoji presentation
        // (U+2764 + U+FE0F) must select the colour emoji face ahead of DejaVu Sans.
        for emoji_text in ["😀", "❤\u{FE0F}"] {
            let shaped = isolated.shape_request(
                &ShapeRequest::new(emoji_text, 16.0)
                    .family("DejaVu Sans")
                    .quantize(false),
            );
            assert_eq!(
                shaped.runs().len(),
                1,
                "{emoji_text:?} should shape in one run"
            );
            assert_eq!(
                shaped.runs()[0].font().bytes().as_ref(),
                noto_emoji.as_slice(),
                "{emoji_text:?} must resolve to the colour emoji face"
            );
        }

        // Explicit text presentation (U+FE0E) must NOT promote to the colour
        // emoji face, even for a codepoint whose default presentation is emoji.
        for text_presentation in ["❤\u{FE0E}", "😀\u{FE0E}"] {
            let shaped = isolated.shape_request(
                &ShapeRequest::new(text_presentation, 16.0)
                    .family("DejaVu Sans")
                    .quantize(false),
            );
            assert_eq!(
                shaped.runs().len(),
                1,
                "{text_presentation:?} should shape in one run"
            );
            assert_eq!(
                shaped.runs()[0].font().bytes().as_ref(),
                dejavu.as_slice(),
                "{text_presentation:?} must stay on the text face rather than promoting to colour emoji"
            );
        }
    }

    /// Emoji cluster prioritization must preserve per-range family overrides
    /// from `ShapeRequest::family_range` as the fallback behind
    /// `GenericFamily::Emoji` and leave non-emoji / U+FE0E clusters on the
    /// overridden family.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parley_provider_emoji_prioritization_preserves_family_ranges() {
        use waterui_text::{FontFamilyName, ShapeRequest};

        let roboto = test_font_bytes("Roboto-Regular.ttf");
        let dejavu = test_font_bytes("DejaVuSansEmojiCoverage.ttf");
        let noto_emoji = test_font_bytes("NotoColorEmojiSubset.ttf");

        // 1. With a colour emoji face installed: within a family_range override,
        // U+FE0E stays on the overridden family while U+FE0F promotes to emoji.
        let with_emoji = isolated_font_collection(&[
            ("Roboto-Regular.ttf", &roboto, false),
            ("DejaVuSansEmojiCoverage.ttf", &dejavu, false),
            ("NotoColorEmojiSubset.ttf", &noto_emoji, true),
        ]);

        let text_heart = "❤\u{FE0E}";
        let emoji_heart = "❤\u{FE0F}";
        let sample = format!("A{text_heart}{emoji_heart}");
        let shaped = with_emoji.shape_request(
            &ShapeRequest::new(&sample, 16.0)
                .family("Roboto")
                .family_range(1..sample.len(), [FontFamilyName::from("DejaVu Sans")])
                .quantize(false),
        );
        let run_for_offset = |offset: usize| {
            shaped
                .runs()
                .iter()
                .find(|run| {
                    run.clusters()
                        .iter()
                        .any(|cluster| cluster.text_range.contains(&offset))
                })
                .expect("offset is covered by a shaped run")
        };
        assert_eq!(
            run_for_offset(0).font().bytes().as_ref(),
            roboto.as_slice(),
            "prefix outside family_range uses default Roboto"
        );
        assert_eq!(
            run_for_offset(1).font().bytes().as_ref(),
            dejavu.as_slice(),
            "U+FE0E inside family_range uses overridden DejaVu Sans"
        );
        assert_eq!(
            run_for_offset(1 + text_heart.len()).font().bytes().as_ref(),
            noto_emoji.as_slice(),
            "U+FE0F inside family_range promotes to colour emoji"
        );

        // 2. Without any colour emoji face installed: an emoji cluster inside a
        // family_range must fall through GenericFamily::Emoji to the range's
        // overridden family (DejaVu Sans) rather than the default (Roboto).
        let without_emoji = isolated_font_collection(&[
            ("Roboto-Regular.ttf", &roboto, false),
            ("DejaVuSansEmojiCoverage.ttf", &dejavu, false),
        ]);

        let fallback_sample = "A😀";
        let fallback_shaped = without_emoji.shape_request(
            &ShapeRequest::new(fallback_sample, 16.0)
                .family("Roboto")
                .family_range(
                    1..fallback_sample.len(),
                    [FontFamilyName::from("DejaVu Sans")],
                )
                .quantize(false),
        );
        let emoji_run = fallback_shaped
            .runs()
            .iter()
            .find(|run| {
                run.clusters()
                    .iter()
                    .any(|cluster| cluster.text_range.start == 1)
            })
            .expect("emoji cluster is covered");
        assert_eq!(
            emoji_run.font().bytes().as_ref(),
            dejavu.as_slice(),
            "emoji cluster without an emoji face must fall back to the family_range override"
        );
        assert!(
            emoji_run.glyphs().iter().all(|glyph| glyph.id != 0),
            "fallback to DejaVu Sans must produce a non-.notdef glyph"
        );
    }
}
