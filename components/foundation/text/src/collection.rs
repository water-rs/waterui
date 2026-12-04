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
//! What a component reads is semantic: either the faces registered under a
//! family name ([`FontCollection::faces`], each a [`FontFace`] carrying shared
//! [`FontBytes`] and its collection index), or shaped glyph runs for a text
//! string against a [`ResolvedFont`] ([`FontCollection::shape`]). Hosts that
//! own a font stack implement [`FontProvider`] and install a collection through
//! [`FontCollection::from_provider`]; no font-engine type appears in this API.
//!
//! # Ownership
//!
//! `WaterUI` is a main-thread UI framework and a host's font database is not
//! required to be `Sync`, so [`FontCollection`] is shared on the UI thread via
//! `Rc`. A face's [`FontBytes`] is `Send + Sync`, so a component may hand a
//! face's bytes to a worker thread that rasterizes or subsets it.

#[cfg(feature = "system-fonts")]
use alloc::borrow::Cow;
#[cfg(feature = "system-fonts")]
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
#[cfg(feature = "system-fonts")]
use core::cell::RefCell;
use core::fmt::{self, Debug, Formatter};

#[cfg(feature = "system-fonts")]
use parley::fontique::{Blob, Collection, FamilyId, Script, ScriptExt};
#[cfg(feature = "system-fonts")]
use parley::{FontContext, LayoutContext, PositionedLayoutItem, StyleProperty};
use waterui_core::{Environment, contract_violation};

use crate::font::ResolvedFont;
#[cfg(feature = "system-fonts")]
use crate::font::{FontDesign, FontWeight};

/// The message a component reports when the host installed no collection.
///
/// It names the host rather than the component, because a missing collection is
/// never something the view could have done differently.
const NOT_INSTALLED: &str = "no font collection is installed in the environment: \
     the host must install exactly one at startup with `FontCollection::install`, \
     before it hands the environment to the application";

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

/// One shaped glyph run sharing a font face, size, and variation coordinates.
#[derive(Clone, Debug)]
pub struct ShapedRun {
    font: FontFace,
    font_size: f32,
    coords: Arc<[i16]>,
    glyphs: Arc<[ShapedGlyph]>,
}

impl ShapedRun {
    /// Creates a shaped glyph run.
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
}

/// A shaped text block produced by [`FontCollection::shape`].
#[derive(Clone, Debug, Default)]
pub struct ShapedText {
    width: f32,
    height: f32,
    runs: Vec<ShapedRun>,
}

impl ShapedText {
    /// Creates a shaped text block.
    #[must_use]
    pub const fn new(width: f32, height: f32, runs: Vec<ShapedRun>) -> Self {
        Self {
            width,
            height,
            runs,
        }
    }

    /// An empty shaped text block with zero extent and no runs.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            width: 0.0,
            height: 0.0,
            runs: Vec::new(),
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
}

/// A backend-supplied font database backing a [`FontCollection`].
///
/// Hosts that own a font stack implement this trait and install the resulting
/// collection via [`FontCollection::from_provider`]. Self-drawing components
/// query faces and shape text semantically through [`FontCollection`] without
/// coupling to the host's shaping or font-discovery engine.
pub trait FontProvider: 'static {
    /// The faces registered under `family`, in the provider's order.
    fn faces(&self, family: &str) -> Vec<FontFace>;

    /// Shapes `text` against `font`, wrapping lines at `max_width` when set.
    fn shape(&self, text: &str, font: &ResolvedFont, max_width: Option<f32>) -> ShapedText;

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
    fn faces(&self, _family: &str) -> Vec<FontFace> {
        Vec::new()
    }

    fn shape(&self, _text: &str, _font: &ResolvedFont, _max_width: Option<f32>) -> ShapedText {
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

#[cfg(feature = "system-fonts")]
fn parley_weight(font: &ResolvedFont) -> parley::FontWeight {
    let base = weight_value(font.weight());
    let resolved = if font.bold() {
        font.bold_weight()
            .map_or_else(|| (base + 300.0).min(1000.0), weight_value)
    } else {
        base
    };
    parley::FontWeight::new(resolved)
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
impl FontProvider for ParleySystemProvider {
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

    fn shape(&self, text: &str, font: &ResolvedFont, max_width: Option<f32>) -> ShapedText {
        let mut state = self.0.borrow_mut();
        let ParleySystemState {
            fonts,
            layouts,
            blobs,
        } = &mut *state;
        let mut builder = layouts.ranged_builder(fonts, text, 1.0, true);
        builder.push_default(StyleProperty::FontSize(font.size()));
        builder.push_default(StyleProperty::FontWeight(parley_weight(font)));
        let family = font.family().map_or_else(
            || match font.design() {
                FontDesign::Monospaced => parley::style::GenericFamily::Monospace.into(),
                FontDesign::Default => parley::style::GenericFamily::SansSerif.into(),
            },
            |family| parley::FontFamily::Source(Cow::Borrowed(family.as_str())),
        );
        builder.push_default(StyleProperty::FontFamily(family));
        builder.push_default(StyleProperty::LetterSpacing(font.letter_spacing()));
        if let Some(line_height) = font.line_height() {
            builder.push_default(StyleProperty::LineHeight(parley::LineHeight::Absolute(
                line_height,
            )));
        }
        let mut layout = builder.build(text);
        layout.break_all_lines(max_width);
        let mut runs = Vec::new();
        for line in layout.lines() {
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                    continue;
                };
                let run = glyph_run.run();
                let font_data = run.font();
                let face = FontFace::new(cache_blob(blobs, &font_data.data), font_data.index);
                let coords = run
                    .normalized_coords()
                    .iter()
                    .map(|coord| coord.to_bits())
                    .collect();
                let glyphs = glyph_run
                    .positioned_glyphs()
                    .map(|glyph| ShapedGlyph {
                        id: glyph.id,
                        x: glyph.x,
                        y: glyph.y,
                    })
                    .collect();
                runs.push(ShapedRun::new(face, run.font_size(), coords, glyphs));
            }
        }
        ShapedText::new(layout.width(), layout.height(), runs)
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
        self.0.shape(text, font, max_width)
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
    #[cfg(feature = "system-fonts")]
    use alloc::borrow::ToOwned;
    use alloc::vec;
    use alloc::vec::Vec;

    use waterui_core::Environment;

    use super::{FontBytes, FontCollection, FontFace, FontProvider, NOT_INSTALLED, ShapedText};
    use crate::font::{FontWeight, ResolvedFont};

    struct StaticProvider {
        family: &'static str,
        bytes: &'static [u8],
        index: u32,
    }

    impl FontProvider for StaticProvider {
        fn faces(&self, family: &str) -> Vec<FontFace> {
            if family == self.family {
                vec![FontFace::new(FontBytes::from(self.bytes), self.index)]
            } else {
                Vec::new()
            }
        }

        fn shape(&self, _text: &str, _font: &ResolvedFont, _max_width: Option<f32>) -> ShapedText {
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

    /// A host-supplied provider serves semantic faces and can be recovered by
    /// its concrete type without exposing backend types in `waterui-text`.
    #[test]
    fn a_custom_provider_serves_faces_and_downcasts() {
        let collection = FontCollection::from_provider(StaticProvider {
            family: "Test Sans",
            bytes: b"fake-sfnt-bytes",
            index: 2,
        });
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

    /// An empty collection shapes nothing.
    #[test]
    fn empty_collection_shapes_no_runs() {
        let shaped = empty().shape("Hello", &ResolvedFont::new(14.0, FontWeight::Normal), None);
        assert!(shaped.runs().is_empty());
        assert_eq!(shaped.width(), 0.0);
        assert_eq!(shaped.height(), 0.0);
    }

    /// The faces a family answers carry its bytes and its index — the whole
    /// of the semantic read a self-drawing component takes. The family is
    /// the first the system enumerates: the test cannot name one a runner
    /// may not have installed.
    #[cfg(feature = "system-fonts")]
    #[test]
    fn a_family_answers_its_registered_faces() {
        let collection = FontCollection::system();
        let family = {
            let provider = collection
                .provider::<super::ParleySystemProvider>()
                .expect("system collection is backed by ParleySystemProvider");
            let mut state = provider.0.borrow_mut();
            state
                .fonts
                .collection
                .family_names()
                .next()
                .expect("the system collection enumerates no families")
                .to_owned()
        };

        let faces = collection.faces(&family);
        let repeated = collection.faces(&family);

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
    /// stable font byte identities across repeated calls.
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
        assert_ne!(first.runs()[0].glyphs(), []);
        assert_eq!(
            first.runs()[0].font().bytes().id(),
            second.runs()[0].font().bytes().id(),
            "repeated shaping reuses the same cached FontBytes handle"
        );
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
