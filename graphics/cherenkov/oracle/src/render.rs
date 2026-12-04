//! The reference renderer: exact-coverage compositing in premultiplied
//! linear Display P3, `f64` throughout, single-threaded.
//!
//! Per the oracle rules:
//!
//! - **Clipping** is the geometric intersection of shape edges and clip
//!   edges ([`crate::clip`]) — never a product of coverages. Nested clips
//!   apply sequentially: each clip is its own edge set.
//! - **Shading** evaluates the paint at the pixel centre and multiplies by
//!   the exact coverage.
//! - **Items** composite source-over in order. A child layer or
//!   display-list group renders into a fresh canvas (with the layer clip
//!   in force), then composites onto the parent with its opacity and blend
//!   mode (W3C Compositing and Blending Level 1). A destructive
//!   Porter-Duff blend applies within the layer's clip, or over the whole
//!   parent when there is no clip. A layer's or group's members composite
//!   with each other in its `blend_space`, and it composites onto the
//!   parent in that space. A pass-through — an opaque, `Normal`-blended,
//!   unfiltered layer or group in linear space, holding no non-`Normal`
//!   blend — opens no canvas: its content draws
//!   straight into the canvas it composites into, as the engines open no
//!   isolation for it. A composite in a space other than the canvas's (an
//!   sRGB-encoded group, an encoded backdrop member's sample) inside it
//!   therefore blends against the content beneath, as it would at the
//!   root.
//! - **Shadows** expand or erode the shape by `spread` in local shape units
//!   (`Rect`, `RoundedRect`, `Circle` keep sharp `r == 0` corners under
//!   axis-aligned transforms; other shapes and transforms run local-space disk
//!   morphology before blurring), convolve the coverage with a Gaussian in
//!   `f64`, and fill it with the colour. Axis-aligned rectangles, rounded
//!   rectangles and circles without clips keep the legacy analytic
//!   reference: the offset shape's unclipped coverage blurred separably
//!   on the viewport grid. Every other shape or placement uses the
//!   general silhouette reference: coverage captured on a canvas padded
//!   by the spread and six-sigma halo — off-viewport coverage still
//!   contributes — blurred with the shape-space covariance, the enclosing clip
//!   applied to the completed shadow. Offsetting the edges before integration
//!   is exact because convolution commutes with translation.
//! - **Strokes** expand with `kurbo`'s stroker; glyph outlines come from
//!   `skrifa`, unhinted ([`crate::glyphs`]).
//!
//! **Backdrop groups** ([`cherenkov_scene::BackdropGroup`]): a group's
//! capture is taken when its first member layer (in paint order: a layer's
//! items in order, depth-first) is reached — a full-canvas copy of the
//! compositing canvas the member is drawn into at that moment, meaning the
//! nearest enclosing layer isolated for a filter, a non-Normal blend or a
//! non-linear blend space (clips and translucency never isolate). A member sitting inside
//! `opacity < 1` ancestors sees the semantic level's canvas composited
//! with each ancestor's partial contents in order, at each ancestor's
//! full opacity (see `flattened`): the sample is what lies behind
//! them; pass-through ancestors draw into that canvas already. Every looked-through ancestor's opacity still applies to the
//! whole result when that ancestor composites, so a fading material
//! panel fades rather than disappearing. A member that
//! is itself isolated sees the parent canvas, since the capture happens
//! before its own isolation begins. The group's filters then run over the copy: `GaussianBlur` is the
//! oracle's true Gaussian, the one layer filters run
//! (`filter::gaussian_blur_rgba`), clamp-to-edge; `ColorMatrix` applies its three rows to
//! the premultiplied `[r, g, b, a]` pixel, alpha untouched. The copy, its
//! area mean, its filters and its pyramid live in the group's
//! `blend_space`, so an sRGB-encoded group averages encoded premultiplied
//! values; every read of the capture interpolates in that space and
//! returns the linear working space. Every member
//! composites the filtered capture under its own clip's exact coverage,
//! source-over, as its bottom-most content; its items and children draw
//! after. The member — its backdrop sample and its content — composites
//! as a whole with its own opacity and blend: a filter covers the
//! member's items, never the sample. An unfiltered member's sample
//! lands in its own canvas; a filtered member's sample lands in an
//! outer member scope that composites at the member's opacity and
//! blend, holding the sample beside a nested filter scope over the
//! items — or in the enclosing canvas when opacity and blend are
//! no-ops; a pass-through member has no canvas of its own, so its sample
//! lands in the canvas it composites into. The member's blend applies to
//! the sample for both member kinds. The sample at its coverage blends
//! source-over in the group's `blend_space` against the canvas it lands
//! in — for a pass-through member, the content beneath it, antialiased
//! edge and outer extent included. Nested groups follow naturally: an inner group's capture is
//! taken at its first member's paint time and so includes an enclosing
//! member's sample and earlier content. A member without a clip or
//! referencing an undeclared group id is a render error.

use std::collections::{HashMap, HashSet};

use cherenkov_scene::{
    BackdropFilter, BackdropGroup, BlendMode, BlendSpace, CapturePyramid, Draw, FillRule, Group,
    GroupItem, Item, Layer, LayerFilter, Paint, Scene, Shape,
};
use kurbo::{Affine, Circle, Point, Rect, RoundedRect, RoundedRectRadii, Vec2};

use crate::blend::{blend, src_over};
use crate::clip::{Segment, intersect_edges};
use crate::color::{
    linear_p3_to_linear_srgb, linear_srgb_to_linear_p3, srgb_decode, srgb_encode, to_working,
};
use crate::coverage::Coverage;
use crate::glyphs;
use crate::image::{F32Image, Image};
/// The union member cap — the same file `cherenkov::BackdropUnion`
/// reads, pulled in by path so the oracle stays independent of the
/// engine crates.
#[path = "../../record/src/union_cap.rs"]
mod union_cap;
use crate::paint::{eval_paint, sample_image};
use crate::path::{edges, shape_polylines, stroke_polylines_device};
use crate::resources::Resources;
use crate::shadow::gaussian_blur;

/// The renderer's error type.
#[derive(Debug)]
pub enum RenderError {
    /// Glyph rendering failed.
    Glyphs(glyphs::GlyphError),
    /// A scene resource failed to load or decode.
    Resource(cherenkov_scene::SceneError),
    /// A backdrop-group violation: an undeclared group id or a member
    /// layer without a clip.
    Backdrop(String),
    /// A projective layer the model rejects: an invalid pose, a layer
    /// without a clip, a projective backdrop member, a backdrop group
    /// spanning composition spaces, or no finite density bound.
    Projective(String),
    /// A shader paint or backdrop shader whose composed module does not
    /// parse.
    Shader(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Glyphs(e) => write!(f, "glyph error: {e}"),
            Self::Resource(e) => write!(f, "resource error: {e}"),
            Self::Backdrop(e) => write!(f, "backdrop error: {e}"),
            Self::Projective(e) => write!(f, "projective error: {e}"),
            Self::Shader(e) => write!(f, "shader error: {e}"),
        }
    }
}

impl std::error::Error for RenderError {}

impl From<glyphs::GlyphError> for RenderError {
    fn from(e: glyphs::GlyphError) -> Self {
        Self::Glyphs(e)
    }
}

impl From<cherenkov_scene::SceneError> for RenderError {
    fn from(e: cherenkov_scene::SceneError) -> Self {
        Self::Resource(e)
    }
}

/// Premultiplied `f64` pixels in the canvas's storage space: premultiplied
/// linear Display P3 unless the level declared sRGB-encoded compositing.
#[derive(Clone)]
struct Canvas {
    pixels: Vec<[f64; 4]>,
    width: usize,
    height: usize,
}

/// Convert a premultiplied pixel between linear Display P3 and encoded
/// sRGB: `cpu/src/render/paint.rs::convert_pixel` in `f64`.
fn convert_pixel(pixel: [f64; 4], encode: bool) -> [f64; 4] {
    let alpha = pixel[3];
    if alpha == 0.0 {
        return [0.0; 4];
    }
    let straight = [pixel[0] / alpha, pixel[1] / alpha, pixel[2] / alpha];
    let converted = if encode {
        linear_p3_to_linear_srgb(straight).map(srgb_encode)
    } else {
        linear_srgb_to_linear_p3(straight.map(srgb_decode))
    };
    [
        converted[0] * alpha,
        converted[1] * alpha,
        converted[2] * alpha,
        alpha,
    ]
}

/// Move a premultiplied pixel between storage spaces.
fn move_space(pixel: [f64; 4], from: BlendSpace, to: BlendSpace) -> [f64; 4] {
    if from == to {
        pixel
    } else {
        convert_pixel(pixel, to == BlendSpace::SrgbEncoded)
    }
}

/// Move every pixel of `canvas` between storage spaces.
fn move_canvas(canvas: &mut Canvas, from: BlendSpace, to: BlendSpace) {
    if from != to {
        for pixel in &mut canvas.pixels {
            *pixel = move_space(*pixel, from, to);
        }
    }
}

/// Composite `src` onto `dst` blending in `blend` space: both operands are
/// converted from their storage spaces into `blend`, the blend applies,
/// and the result lands back in the destination's space. Matches
/// `cpu/src/render/blend.rs::in_space` generalized to stored-space levels.
fn composite_pixel(
    mode: BlendMode,
    blend_space: BlendSpace,
    dst_space: BlendSpace,
    src_space: BlendSpace,
    dst: [f64; 4],
    src: [f64; 4],
) -> [f64; 4] {
    let b = move_space(dst, dst_space, blend_space);
    let s = move_space(src, src_space, blend_space);
    move_space(blend(mode, b, s), blend_space, dst_space)
}

impl Canvas {
    fn new(width: usize, height: usize, clear: [f64; 4]) -> Self {
        Self {
            pixels: vec![clear; width * height],
            width,
            height,
        }
    }
}

/// One compositing level: a canvas plus the opacity and blend mode it
/// composites into the level below it with. `semantic` marks the canvases
/// a backdrop capture sees as its compositing target: the surface canvas
/// and every layer isolated for a filter, a non-Normal blend or a
/// non-linear blend space. An
/// `opacity < 1` level is not a root: a capture looks through it. A
/// pass-through layer or group opens no level at all. `space` is the
/// canvas's storage space — an isolated or translucent level's own
/// `blend_space`, or the enclosing level's for an opaque `Normal` level
/// that isolates only for a blend within, which inherits the space it
/// composites into.
struct Level {
    canvas: Canvas,
    opacity: f64,
    blend: BlendMode,
    space: BlendSpace,
    semantic: bool,
}

/// The canvas a backdrop member's sample is drawn into (see
/// [`Renderer::sample_canvas`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleCanvas {
    /// The canvas the member composites into, before its own level opens.
    Enclosing,
    /// A filtered member's outer scope, which composites at the member's
    /// opacity and blend.
    MemberScope,
    /// The bottom of the member's own level.
    Own,
}

/// Whether a group anywhere in `items` composites with a non-`Normal`
/// blend.
fn group_items_blend(items: &[GroupItem]) -> bool {
    items.iter().any(|item| match item {
        GroupItem::Group(group) => {
            group.blend != BlendMode::Normal || group_items_blend(&group.items)
        }
        GroupItem::Draw(_) => false,
    })
}

/// Whether a direct child layer, or a group anywhere in `layer`'s own
/// content, composites with a non-`Normal` blend. Such a blend reads the
/// layer's canvas beneath it, so the layer composites in isolation.
fn blends_within(layer: &Layer) -> bool {
    layer.items.iter().any(|item| match item {
        Item::Layer(child) => child.blend != BlendMode::Normal,
        Item::Group(group) => group.blend != BlendMode::Normal || group_items_blend(&group.items),
        Item::Draw(_) => false,
    })
}

/// The space a layer or group declaring `declared` composites in, inside
/// a level storing `parent`: its own when declared, the parent's
/// otherwise.
fn resolve_space(declared: Option<BlendSpace>, parent: BlendSpace) -> BlendSpace {
    declared.unwrap_or(parent)
}

/// Whether a non-projective `layer`, inside a level storing `parent`, is
/// a pass-through: opaque, `Normal`-blended, in the parent's space,
/// unfiltered and holding no non-`Normal` blend. Its content and children
/// draw straight into the canvas it composites into, as the engines open
/// no isolation for it.
fn layer_passes_through(layer: &Layer, parent: BlendSpace) -> bool {
    layer.filter.is_none()
        && layer.opacity >= 1.0
        && layer.blend == BlendMode::Normal
        && resolve_space(layer.blend_space, parent) == parent
        && !blends_within(layer)
}

/// Whether a non-projective `layer`'s level, inside a level storing
/// `parent`, is a semantic isolation — filtered, blended or in a space
/// unlike the parent's — whose canvas a backdrop capture inside it reads,
/// matching `open_isolation` in gpu/src/render/lower.rs.
fn layer_is_semantic(layer: &Layer, parent: BlendSpace) -> bool {
    layer.filter.is_some()
        || layer.blend != BlendMode::Normal
        || resolve_space(layer.blend_space, parent) != parent
}

/// Whether `group`, inside a level storing `parent`, is a pass-through:
/// opaque, `Normal`-blended, in the parent's space, unfiltered and
/// holding no non-`Normal` blend. Its members draw straight into the
/// canvas it composites into, as the engines open no isolation for it.
fn group_passes_through(group: &Group, parent: BlendSpace) -> bool {
    group.filter.is_none()
        && group.opacity >= 1.0
        && group.blend == BlendMode::Normal
        && resolve_space(group.blend_space, parent) == parent
        && !group_items_blend(&group.items)
}

/// The canvas at the top of `chain`.
const fn top(chain: &mut [Level]) -> &mut Canvas {
    &mut chain.last_mut().expect("a canvas is always pushed").canvas
}

/// What has been painted so far into the top level's compositing target:
/// the nearest semantic level's canvas, composited with the partial
/// contents of every looked-through level above it in order — what the
/// chain would produce if every pending level composited right now at
/// full opacity. A looked-through level is provably `Normal`-blended and
/// linear (a non-Normal or non-linear level is a root), so each
/// composites source-over in the linear space as its pop would at
/// opacity 1; the result stays in the semantic level's storage space.
fn flattened(chain: &[Level]) -> Canvas {
    let sem = chain
        .iter()
        .rposition(|level| level.semantic)
        .expect("the root level is semantic");
    let mut acc = chain[sem].canvas.clone();
    let space = chain[sem].space;
    for level in &chain[sem + 1..] {
        for (dst, &src) in acc.pixels.iter_mut().zip(&level.canvas.pixels) {
            *dst = if level.space == space {
                src_over(*dst, src)
            } else {
                composite_pixel(
                    BlendMode::Normal,
                    level.space,
                    space,
                    level.space,
                    *dst,
                    src,
                )
            };
        }
    }
    acc
}

/// One group's filtered capture of `chain`'s flattened image, at the
/// group's scale and pyramid depth, in the group's working space
/// (`blend_space`): the area mean, the filters and the pyramid average
/// premultiplied values in that space.
fn backdrop_capture(chain: &[Level], group: &BackdropGroup) -> Capture {
    // The flattened image stores the nearest semantic level's space — the
    // surface's own storage space at the root.
    let stored = chain[chain
        .iter()
        .rposition(|level| level.semantic)
        .expect("the root level is semantic")]
    .space;
    let space = group.blend_space;
    let scale = group.scale;
    let mut flat = flattened(chain);
    move_canvas(&mut flat, stored, space);
    let mut capture = if scale < 1.0 {
        downsample(&flat, scale)
    } else {
        flat
    };
    for filter in &group.filters {
        apply_backdrop_filter(&mut capture, filter);
    }
    // The blur pyramid: level `k` is the group's reduction of level
    // `k − 1` (the filtered capture) — the exact 2×2 box, or the
    // `[1, 5, 10, 10, 5, 1] / 32` kernel centred on it — matching the GPU's mip
    // chain.
    let deeper = group
        .levels
        .checked_sub(1)
        .expect("a scene's backdrop group has at least one level");
    let deeper = usize::try_from(deeper).expect("a validated level count fits usize");
    let mut levels = Vec::with_capacity(deeper);
    for _ in 1..group.levels {
        let src = levels.last().unwrap_or(&capture);
        levels.push(match group.pyramid {
            CapturePyramid::Box => reduce_level(src),
            CapturePyramid::Gaussian => reduce_level_gaussian(src),
        });
    }
    Capture {
        space,
        canvas: capture,
        levels,
        scale,
    }
}

/// One group's filtered capture: the capture grid's pixels, the group's
/// working space they are stored and averaged in (every read of them
/// returns the linear working space), the grid's scale against device
/// pixels, and
/// the pyramid's deeper levels (`levels[k − 1]` is level `k`,
/// `k` in `1..n`; empty on a one-level capture).
struct Capture {
    space: BlendSpace,
    canvas: Canvas,
    levels: Vec<Canvas>,
    scale: f64,
}

/// One anchored group's member positions as the paint-order walk records
/// them: enclosing canvas, paint-order index and whether the member sits
/// inside the anchor's subtree.
type MemberPositions = HashMap<u32, Vec<(Option<usize>, usize)>>;

/// The paint-order walk behind [`Renderer::plan_anchors`]: records each
/// `id`'d layer's canvas and index, and each anchored member's
/// `(canvas, index)`. `space` is the storage space of the level `layer`'s
/// children composite into.
fn walk_anchor_positions(
    layer: &Layer,
    (canvas, space): (Option<usize>, BlendSpace),
    anchor_of: &HashMap<u32, u32>,
    anchor_pos: &mut HashMap<u32, (Option<usize>, usize)>,
    projective: &mut HashSet<u32>,
    member_pos: &mut MemberPositions,
    order: &mut usize,
) {
    for item in &layer.items {
        let Item::Layer(child) = item else {
            continue;
        };
        *order += 1;
        let idx = *order;
        if let Some(id) = child.id {
            anchor_pos.insert(id.get(), (canvas, idx));
            if child.projection.is_some() {
                projective.insert(id.get());
            }
        }
        if let Some(gid) = child.backdrop
            && anchor_of.contains_key(&gid)
        {
            member_pos.entry(gid).or_default().push((canvas, idx));
        }
        // A filtered, blended, cross-space or projective layer is its
        // children's compositing canvas; other layers share their
        // parent's.
        let canvas = if layer_is_semantic(child, space) || child.projection.is_some() {
            Some(idx)
        } else {
            canvas
        };
        let child_space = if child.projection.is_some() {
            BlendSpace::Linear
        } else {
            resolve_space(child.blend_space, space)
        };
        walk_anchor_positions(
            child,
            (canvas, child_space),
            anchor_of,
            anchor_pos,
            projective,
            member_pos,
            order,
        );
    }
}

/// Backdrop-group render state: the scene's declared groups plus each
/// group's filtered capture, taken at its first member's paint point.
struct Backdrops<'a> {
    groups: &'a [BackdropGroup],
    captures: HashMap<u32, Capture>,
    /// The composition space being painted: 0 for the surface, a fresh
    /// number for each projective layer's local image.
    space: usize,
    /// The last composition space number handed out.
    spaces: usize,
    /// The composition space each group's first member was found in.
    member_space: HashMap<u32, usize>,
    /// The groups anchored at each layer `id`, in group id order.
    anchors: HashMap<u32, Vec<u32>>,
    /// Each union group's member clip boxes — `(box shape,
    /// device-from-box-local)` — in paint order, collected ahead of the
    /// walk because a member's field reads every member's distance.
    unions: HashMap<u32, Vec<(crate::sdf::BoxShape, Affine)>>,
    /// Per-group count of members already sampled: the next member's
    /// index in the group's paint order.
    ords: HashMap<u32, usize>,
}

impl Backdrops<'_> {
    /// The declared group `id`, or the unknown-group render error.
    fn group(&self, id: u32) -> Result<&BackdropGroup, RenderError> {
        self.groups.iter().find(|g| g.id == id).ok_or_else(|| {
            RenderError::Backdrop(format!("layer samples unknown backdrop group {id}"))
        })
    }
}

/// The oracle renderer.
#[derive(Debug)]
pub struct Renderer {
    width: usize,
    height: usize,
    scene_rect: Rect,
    reconstruction: crate::projective::Reconstruction,
}

impl Renderer {
    /// A renderer for `width`×`height` output pixels.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "pixel dimensions are far below 2^53"
    )]
    pub const fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            scene_rect: Rect::new(0.0, 0.0, width as f64, height as f64),
            reconstruction: crate::projective::Reconstruction::Model,
        }
    }

    /// The renderer reconstructing projective layers with `reconstruction`
    /// (the specified model by default; see
    /// [`crate::projective::Reconstruction`]).
    #[must_use]
    pub const fn with_reconstruction(
        mut self,
        reconstruction: crate::projective::Reconstruction,
    ) -> Self {
        self.reconstruction = reconstruction;
        self
    }

    /// Render `scene` into a premultiplied linear-P3 `f32` image.
    /// `scene_dir` locates the `resources/` directory.
    ///
    /// # Errors
    /// `RenderError` on glyph failures or missing resources.
    ///
    /// # Panics
    /// If the canvas chain is corrupted (internal invariant).
    pub fn render(
        &self,
        scene: &Scene,
        scene_dir: &std::path::Path,
    ) -> Result<F32Image, RenderError> {
        self.render_image(scene, scene_dir)
            .map(|image| F32Image::from_f64(&image))
    }

    /// Render `scene` into a premultiplied linear-P3 `f64` image — the
    /// full-precision reference the presentation functions
    /// ([`crate::present`]) consume.
    ///
    /// # Errors
    /// `RenderError` on glyph failures or missing resources.
    ///
    /// # Panics
    /// Never; the root canvas is always pushed, so the final `pop` cannot
    /// fail.
    pub fn render_image(
        &self,
        scene: &Scene,
        scene_dir: &std::path::Path,
    ) -> Result<Image, RenderError> {
        let mut resources = Resources::new(scene_dir.to_path_buf());
        // The surface canvas stores the scene's storage space; the image
        // returns to the linear working space at the end.
        let storage = scene.storage_space;
        let clear = move_space(to_working(&scene.clear), BlendSpace::Linear, storage);
        let mut chain = vec![Level {
            canvas: Canvas::new(self.width, self.height, clear),
            opacity: 1.0,
            blend: BlendMode::Normal,
            space: storage,
            semantic: true,
        }];
        Self::plan_anchors(scene)?;
        let mut anchors: HashMap<u32, Vec<u32>> = HashMap::new();
        for group in &scene.backdrop_groups {
            if let Some(anchor) = group.anchor {
                anchors.entry(anchor.get()).or_default().push(group.id);
            }
        }
        for gids in anchors.values_mut() {
            gids.sort_unstable();
        }
        let root_tf = scene.root.transform
            * Affine::translate((-scene.root.scroll_offset.x, -scene.root.scroll_offset.y));
        let unions = self.union_members(scene, root_tf)?;
        let mut backdrops = Backdrops {
            groups: &scene.backdrop_groups,
            captures: HashMap::new(),
            space: 0,
            spaces: 0,
            member_space: HashMap::new(),
            anchors,
            unions,
            ords: HashMap::new(),
        };
        self.render_items(
            &scene.root.items,
            root_tf,
            &scene_clip_stack(&scene.root, scene.root.transform, self.width, self.height),
            &mut chain,
            &mut resources,
            &mut backdrops,
        )?;
        let Level { mut canvas, .. } = chain.pop().expect("the root canvas is always pushed");
        move_canvas(&mut canvas, storage, BlendSpace::Linear);
        Ok(Image {
            width: self.width,
            height: self.height,
            pixels: canvas.pixels,
        })
    }

    /// Validates every anchored group's member range before rendering:
    /// each member can be any layer painting after the group's anchor in
    /// the anchor's compositing canvas, never falling back to a
    /// first-member capture.
    fn plan_anchors(scene: &Scene) -> Result<(), RenderError> {
        if scene
            .backdrop_groups
            .iter()
            .all(|group| group.anchor.is_none())
        {
            return Ok(());
        }
        let anchor_of: HashMap<u32, u32> = scene
            .backdrop_groups
            .iter()
            .filter_map(|group| group.anchor.map(|anchor| (group.id, anchor.get())))
            .collect();
        // Layer `id`s that anchor a group, their compositing canvas and
        // paint-order index; members' the same — the canvas is the
        // nearest enclosing filtered, blended or projective layer.
        let mut anchor_pos: HashMap<u32, (Option<usize>, usize)> = HashMap::new();
        let mut projective: HashSet<u32> = HashSet::new();
        let mut member_pos: MemberPositions = HashMap::new();
        walk_anchor_positions(
            &scene.root,
            (None, scene.storage_space),
            &anchor_of,
            &mut anchor_pos,
            &mut projective,
            &mut member_pos,
            &mut 0,
        );
        let mut anchored: Vec<(&u32, &u32)> = anchor_of.iter().collect();
        anchored.sort_unstable();
        for &(gid, anchor) in &anchored {
            if scene.root.id.is_some_and(|id| id.get() == *anchor) {
                return Err(RenderError::Backdrop("backdrop-anchor-at-root".into()));
            }
            if projective.contains(anchor) {
                return Err(RenderError::Backdrop("backdrop-anchor-projective".into()));
            }
            let Some(&(anchor_canvas, anchor_order)) = anchor_pos.get(anchor) else {
                return Err(RenderError::Backdrop("backdrop-unknown-anchor".into()));
            };
            for &(canvas, order) in member_pos.get(gid).into_iter().flatten() {
                if canvas == anchor_canvas && order > anchor_order {
                    continue;
                }
                return Err(RenderError::Backdrop(
                    if canvas == anchor_canvas {
                        "backdrop-member-before-anchor"
                    } else {
                        "backdrop-member-outside-anchor-canvas"
                    }
                    .into(),
                ));
            }
        }
        Ok(())
    }

    /// Every union group's member clip boxes — `(box shape,
    /// device-from-box-local)` — in paint order. A member's union field
    /// reads every member's distance, so the list is collected ahead of
    /// the walk on the same traversal the walk itself makes. A union
    /// member whose clip has no analytic SDF fails with
    /// `backdrop-effect-sdf-path`, as it does at sample time on every
    /// implementation.
    fn union_members(
        &self,
        scene: &Scene,
        root_tf: Affine,
    ) -> Result<HashMap<u32, Vec<(crate::sdf::BoxShape, Affine)>>, RenderError> {
        let union: std::collections::HashSet<u32> = scene
            .backdrop_groups
            .iter()
            .filter(|g| g.union.is_some())
            .map(|g| g.id)
            .collect();
        let mut out = HashMap::new();
        if union.is_empty() {
            return Ok(out);
        }
        self.collect_members(
            &scene.root.items,
            root_tf,
            (self.width, self.height),
            &union,
            &mut out,
        )?;
        for members in out.values() {
            if members.len() > union_cap::UNION_MAX_MEMBERS as usize {
                return Err(RenderError::Backdrop("backdrop-union-members".to_string()));
            }
        }
        Ok(out)
    }

    /// The member-collection traversal: the paint-order walk's
    /// transform accumulation, recording union-group members' clip
    /// boxes. Display-list groups hold no layers, so they hold no
    /// members; a projective layer's members live in its local image's
    /// texel space, which the same placement math reaches. `dims` is
    /// the enclosing renderer's pixel size — a projective placement is
    /// computed against it.
    fn collect_members(
        &self,
        items: &[Item],
        tf: Affine,
        dims: (usize, usize),
        union: &std::collections::HashSet<u32>,
        out: &mut HashMap<u32, Vec<(crate::sdf::BoxShape, Affine)>>,
    ) -> Result<(), RenderError> {
        use crate::projective::{domain, place, pose, to_raster};
        for item in items {
            let Item::Layer(child) = item else {
                continue;
            };
            let ctf = tf * child.transform;
            if let Some(gid) = child.backdrop
                && union.contains(&gid)
            {
                let clip = child.clip.as_ref().ok_or_else(|| {
                    RenderError::Backdrop(format!("backdrop group {gid} member layer has no clip"))
                })?;
                let member = crate::sdf::box_params(clip)
                    .map(|(shape, extra)| (shape, ctf * extra))
                    .ok_or_else(|| union_member_clip_error(clip))?;
                out.entry(gid).or_default().push(member);
            }
            let scroll = Affine::translate((-child.scroll_offset.x, -child.scroll_offset.y));
            if let Some(projection) = &child.projection {
                let clip = child
                    .clip
                    .as_ref()
                    .ok_or_else(|| RenderError::Projective("projective-unclipped".into()))?;
                let pose = pose(projection, child.transform).map_err(RenderError::Projective)?;
                let homography = to_raster(&pose, tf);
                if let Some(placement) = place(
                    &homography,
                    domain(clip),
                    dims,
                    self.reconstruction.refine(),
                )
                .map_err(RenderError::Projective)?
                {
                    let local = Self::new(placement.width, placement.height)
                        .with_reconstruction(self.reconstruction);
                    local.collect_members(
                        &child.items,
                        placement.local_to_texel * scroll,
                        (placement.width, placement.height),
                        union,
                        out,
                    )?;
                }
            } else {
                self.collect_members(&child.items, ctf * scroll, dims, union, out)?;
            }
        }
        Ok(())
    }

    /// Render `items` (a layer's contents) into the canvas on top of
    /// `chain`.
    ///
    /// `tf` maps the items' user space to scene space; `clips` is the stack
    /// of active clip boundary edge sets, already in scene space.
    fn render_items(
        &self,
        items: &[Item],
        tf: Affine,
        clips: &[Vec<Segment>],
        chain: &mut Vec<Level>,
        resources: &mut Resources,
        backdrops: &mut Backdrops<'_>,
    ) -> Result<(), RenderError> {
        for item in items {
            match item {
                Item::Draw(draw) => {
                    self.render_draw(draw, tf, clips, chain, resources, backdrops)?;
                }
                Item::Layer(child) => {
                    // The layers a group anchors at capture beneath the
                    // anchor: its position in painter order, before its own
                    // content and children.
                    if let Some(gids) = child.id.and_then(|id| backdrops.anchors.get(&id.get())) {
                        let gids = gids.clone();
                        for gid in gids {
                            let group = backdrops.group(gid)?;
                            let capture = backdrop_capture(chain, group);
                            backdrops.captures.entry(gid).or_insert(capture);
                        }
                    }
                    if let Some(gid) = child.backdrop {
                        // One capture per group: its members share one
                        // composition space.
                        let space = backdrops.space;
                        if *backdrops.member_space.entry(gid).or_insert(space) != space {
                            return Err(RenderError::Projective(
                                "projective-backdrop-cross-space".into(),
                            ));
                        }
                        if child.projection.is_some() {
                            return Err(RenderError::Projective(
                                "projective-backdrop-member".into(),
                            ));
                        }
                        // The group's one capture point is this position in
                        // painter order: what has been painted so far into
                        // the member's compositing canvas — the nearest
                        // semantic level's canvas plus, in order, the
                        // partial contents of every looked-through level
                        // the member sits inside — filtered once and shared by
                        // all members. An anchored group captured at its
                        // anchor already.
                        let group = backdrops.group(gid)?;
                        if group.anchor.is_none() {
                            let capture = backdrop_capture(chain, group);
                            backdrops.captures.entry(gid).or_insert(capture);
                        }
                    }
                    self.render_child_layer(child, tf, clips, chain, resources, backdrops)?;
                }
                Item::Group(group) => {
                    self.render_group(group, tf, clips, chain, resources, backdrops)?;
                }
            }
        }
        Ok(())
    }

    /// Composite a child layer. A pass-through child draws its content and
    /// children into the canvas on top of `chain` under the accumulated
    /// clips plus its own clip. Every other child renders into a fresh
    /// canvas under those clips, then composites with opacity and blend
    /// mode: what it holds blends against only what painted into its own
    /// canvas, never the parent's. `opacity < 1` levels are not semantic
    /// isolations — a backdrop capture looks through them to the nearest
    /// filtered or `blend != Normal` level (see `flattened`).
    fn render_child_layer(
        &self,
        child: &Layer,
        parent_tf: Affine,
        clips: &[Vec<Segment>],
        chain: &mut Vec<Level>,
        resources: &mut Resources,
        backdrops: &mut Backdrops<'_>,
    ) -> Result<(), RenderError> {
        if child.projection.is_some() {
            return self.render_projective(child, parent_tf, clips, chain, resources, backdrops);
        }
        let tf = parent_tf * child.transform;
        let mut child_clips = clips.to_vec();
        if let Some(clip) = &child.clip {
            child_clips.push(shape_edges(clip, tf));
        }
        // Content and children draw translated by -scroll_offset inside
        // the clip; `motion` is ignored — the oracle renders the settled
        // scene.
        let content_tf = tf * Affine::translate((-child.scroll_offset.x, -child.scroll_offset.y));
        let enclosing = chain.last().expect("a canvas is always pushed").space;
        // The space the child's content composites in: its declared one,
        // else the enclosing level's.
        let space = resolve_space(child.blend_space, enclosing);
        if layer_passes_through(child, enclosing) {
            // No level: a member's sample is the bottom-most content drawn
            // into the enclosing canvas, so it blends in the member space
            // against what lies beneath.
            if child.backdrop.is_some() {
                self.backdrop_sample(child, tf, clips, top(chain), enclosing, backdrops)?;
            }
            return self.render_items(
                &child.items,
                content_tf,
                &child_clips,
                chain,
                resources,
                backdrops,
            );
        }

        let (w, h) = (top(chain).width, top(chain).height);
        // A member's sample is drawn once, into the canvas
        // `sample_canvas` picks: the enclosing canvas before the member's
        // level opens; a filtered member's outer scope, which holds the
        // sample at full strength beside a nested filter scope over the
        // items and composites the whole at the member's opacity and
        // blend; or the bottom of the member's own level. The filter never
        // covers the sample.
        let sample = child
            .backdrop
            .map(|_| Self::sample_canvas(child, enclosing));
        if sample == Some(SampleCanvas::Enclosing) {
            self.backdrop_sample(child, tf, clips, top(chain), enclosing, backdrops)?;
        }
        let member_scope = sample == Some(SampleCanvas::MemberScope);
        if member_scope {
            chain.push(Level {
                canvas: Canvas::new(w, h, [0.0; 4]),
                opacity: child.opacity,
                blend: child.blend,
                space,
                semantic: child.blend != BlendMode::Normal || space != enclosing,
            });
            self.backdrop_sample(child, tf, clips, top(chain), space, backdrops)?;
        }
        // A filtered or cross-space layer is a semantic isolation too: a
        // backdrop capture inside it reads this canvas, matching `isolate`
        // in gpu/src/render/lower.rs. Translucency is not an isolation:
        // `opacity < 1` levels are looked through.
        let semantic = layer_is_semantic(child, enclosing);
        // Every level stores the space its members composite in: the
        // declared space, or the enclosing level's for a layer declaring
        // none — so an opaque `Normal` level that isolates only for a
        // blend within shares the space it composites into, and a member
        // inside it composites in that space too.
        chain.push(Level {
            canvas: Canvas::new(w, h, [0.0; 4]),
            opacity: if member_scope { 1.0 } else { child.opacity },
            blend: if member_scope {
                BlendMode::Normal
            } else {
                child.blend
            },
            space,
            semantic,
        });
        if sample == Some(SampleCanvas::Own) {
            // The sample is the level's bottom-most content: the level's
            // opacity and blend attenuate it at composite.
            self.backdrop_sample(child, tf, clips, top(chain), space, backdrops)?;
        }
        self.render_items(
            &child.items,
            content_tf,
            &child_clips,
            chain,
            resources,
            backdrops,
        )?;
        self.pop_level(&child_clips, child.filter.as_deref(), chain, resources)?;
        if member_scope {
            // The member scope composites the whole — sample and
            // filtered content — at the member's opacity and blend,
            // with the member clip bounding a destructive operator.
            self.pop_level(&child_clips, None, chain, resources)?;
        }
        Ok(())
    }

    /// Pops the level on top of `chain` and composites it into the level
    /// beneath: applies `filter` — the child's layer filter — to the
    /// level's pixels and masks the result by `child_clips`, then
    /// composites with the level's own opacity and blend. A destructive
    /// operator is bounded by the `child_clips` coverage: outside it the
    /// destination is untouched, and the clip edge is antialiased between
    /// the backdrop and the blended result; unclipped it covers the whole
    /// parent.
    fn pop_level(
        &self,
        child_clips: &[Vec<Segment>],
        filter: Option<&LayerFilter>,
        chain: &mut Vec<Level>,
        resources: &mut Resources,
    ) -> Result<(), RenderError> {
        let Level {
            canvas: mut sub,
            opacity,
            blend: mode,
            space,
            ..
        } = chain.pop().expect("the child level is pushed above");
        if let Some(filter) = filter {
            self.filter_level(&mut sub, space, filter, child_clips, resources)?;
        }

        let clip_cov: Option<Vec<f64>> = if Self::is_destructive(mode) && !child_clips.is_empty() {
            let mut segs = child_clips[0].clone();
            for c in &child_clips[1..] {
                segs = intersect_edges(&segs, FillRule::NonZero, c);
            }
            let mut cov = Coverage::new(self.width, self.height);
            for &s in &segs {
                cov.add_line(s.0, s.1, s.2, s.3);
            }
            Some(cov.finish(FillRule::NonZero))
        } else {
            None
        };

        let dst_space = chain.last().map_or(BlendSpace::Linear, |l| l.space);
        for (i, (dst, &src)) in top(chain).pixels.iter_mut().zip(&sub.pixels).enumerate() {
            let s = src.map(|v| v * opacity);
            *dst = if mode == BlendMode::Normal && space == dst_space {
                src_over(*dst, s)
            } else {
                let b = composite_pixel(mode, space, dst_space, space, *dst, s);
                match clip_cov.as_ref().map(|v| v[i]) {
                    Some(c) if c >= 1.0 => b,
                    Some(c) if c <= 0.0 => *dst,
                    Some(c) => std::array::from_fn(|ch| c.mul_add(b[ch] - dst[ch], dst[ch])),
                    None => b,
                }
            };
        }
        Ok(())
    }

    /// Applies `filter` to a level's canvas stored in `space`, then masks
    /// the output by `clips`. The filter runs in the working space
    /// whatever space the level stores its pixels in; the clips mask its
    /// output, not only its input.
    fn filter_level(
        &self,
        canvas: &mut Canvas,
        space: BlendSpace,
        filter: &LayerFilter,
        clips: &[Vec<Segment>],
        resources: &mut Resources,
    ) -> Result<(), RenderError> {
        let texels = match filter {
            LayerFilter::BlendImage { image, .. } => {
                Some(resources.texels(*image).map_err(RenderError::Resource)?)
            }
            _ => None,
        };
        move_canvas(canvas, space, BlendSpace::Linear);
        crate::filter::apply(
            filter,
            texels,
            &mut canvas.pixels,
            canvas.width,
            canvas.height,
        );
        move_canvas(canvas, BlendSpace::Linear, space);
        if !clips.is_empty() {
            let mask = self.shape_coverage(
                &Shape::Rect(self.scene_rect),
                FillRule::NonZero,
                Affine::IDENTITY,
                clips,
            );
            for (px, m) in canvas.pixels.iter_mut().zip(mask) {
                *px = px.map(|v| v * m);
            }
        }
        Ok(())
    }

    /// A projective child (see [`crate::projective`]): its content, clip,
    /// filter and children render into a fresh local image — a semantic
    /// isolation of its own composition space — which is mipmapped and
    /// reconstructed at every parent pixel. The ancestor clips' exact
    /// coverage and the layer's opacity scale the sample, and the blend
    /// mode composites it. A destructive operator's domain is the
    /// projected layer clip geometrically intersected with the ancestor
    /// clips.
    #[expect(
        clippy::cast_precision_loss,
        reason = "pixel indices are far below 2^53"
    )]
    fn render_projective(
        &self,
        child: &Layer,
        parent_tf: Affine,
        clips: &[Vec<Segment>],
        chain: &mut [Level],
        resources: &mut Resources,
        backdrops: &mut Backdrops<'_>,
    ) -> Result<(), RenderError> {
        use crate::projective::{
            Mipmapped, Reconstruction, domain, place, pose, project_edges, to_raster,
        };
        let projection = child.projection.as_ref().expect("callers check projection");
        let clip = child
            .clip
            .as_ref()
            .ok_or_else(|| RenderError::Projective("projective-unclipped".into()))?;
        // The local image is reconstructed in the linear working space;
        // a projective layer composites in no other, so it composites as
        // a linear island over an encoded canvas.
        if child.blend_space == Some(BlendSpace::SrgbEncoded) {
            return Err(RenderError::Projective("projective-blend-space".into()));
        }
        let pose = pose(projection, child.transform).map_err(RenderError::Projective)?;
        let homography = to_raster(&pose, parent_tf);
        let Some(placement) = place(
            &homography,
            domain(clip),
            (self.width, self.height),
            self.reconstruction.refine(),
        )
        .map_err(RenderError::Projective)?
        else {
            return Ok(());
        };
        let image = Mipmapped::new(
            self.render_local(child, clip, &placement, resources, backdrops)?,
            placement.width,
            placement.height,
        );
        let ancestors = (!clips.is_empty()).then(|| {
            self.shape_coverage(
                &Shape::Rect(self.scene_rect),
                FillRule::NonZero,
                Affine::IDENTITY,
                clips,
            )
        });
        let domain = Self::is_destructive(child.blend).then(|| {
            let outline = crate::path::shape_polylines(clip, placement.local_to_texel);
            let mut segs = project_edges(&placement.forward, &outline, (self.width, self.height));
            for c in clips {
                segs = intersect_edges(&segs, FillRule::NonZero, c);
            }
            let mut cov = Coverage::new(self.width, self.height);
            for &s in &segs {
                cov.add_line(s.0, s.1, s.2, s.3);
            }
            cov.finish(FillRule::NonZero)
        });
        let dst_space = chain.last().map_or(BlendSpace::Linear, |l| l.space);
        let mode = child.blend;
        for (i, dst) in top(chain).pixels.iter_mut().enumerate() {
            let at = [(i % self.width) as f64 + 0.5, (i / self.width) as f64 + 0.5];
            let inside = ancestors.as_ref().map_or(1.0, |cov| cov[i]);
            let sample = match self.reconstruction {
                Reconstruction::Model => image.sample(&placement.inverse, at),
                Reconstruction::Supersampled { grid, .. } => {
                    image.box_sample(&placement.inverse, [at[0] - 0.5, at[1] - 0.5], grid)
                }
            };
            let src = sample.map(|v| v * child.opacity * inside);
            *dst = if mode == BlendMode::Normal && dst_space == BlendSpace::Linear {
                src_over(*dst, src)
            } else {
                let blended = composite_pixel(
                    mode,
                    BlendSpace::Linear,
                    dst_space,
                    BlendSpace::Linear,
                    *dst,
                    src,
                );
                match domain.as_ref().map(|cov| cov[i]) {
                    Some(c) if c >= 1.0 => blended,
                    Some(c) if c <= 0.0 => *dst,
                    Some(c) => std::array::from_fn(|ch| c.mul_add(blended[ch] - dst[ch], dst[ch])),
                    None => blended,
                }
            };
        }
        Ok(())
    }

    /// A projective layer's completed local image: its content and
    /// children under its clip in texel space, then its filter, masked
    /// by the clip. The image is its own semantic level and composition
    /// space.
    fn render_local(
        &self,
        child: &Layer,
        clip: &Shape,
        placement: &crate::projective::Placement,
        resources: &mut Resources,
        backdrops: &mut Backdrops<'_>,
    ) -> Result<Vec<[f64; 4]>, RenderError> {
        let (width, height) = (placement.width, placement.height);
        let local = Self::new(width, height).with_reconstruction(self.reconstruction);
        let mut local_chain = vec![Level {
            canvas: Canvas::new(width, height, [0.0; 4]),
            opacity: 1.0,
            blend: BlendMode::Normal,
            space: BlendSpace::Linear,
            semantic: true,
        }];
        let local_clips = vec![shape_edges(clip, placement.local_to_texel)];
        let content_tf = placement.local_to_texel
            * Affine::translate((-child.scroll_offset.x, -child.scroll_offset.y));
        let outer = backdrops.space;
        backdrops.spaces += 1;
        backdrops.space = backdrops.spaces;
        local.render_items(
            &child.items,
            content_tf,
            &local_clips,
            &mut local_chain,
            resources,
            backdrops,
        )?;
        backdrops.space = outer;
        let Level {
            canvas: mut sub, ..
        } = local_chain.pop().expect("the local root is pushed");
        if let Some(filter) = child.filter.as_deref() {
            if self.reconstruction != crate::projective::Reconstruction::Model {
                // Filter parameters are in local raster pixels, which the
                // refinement would shrink: a different image, not a finer
                // reconstruction of the same one.
                return Err(RenderError::Projective(
                    "the quality reference does not refine a filtered projective layer".into(),
                ));
            }
            let texels = match filter {
                LayerFilter::BlendImage { image, .. } => {
                    Some(resources.texels(*image).map_err(RenderError::Resource)?)
                }
                _ => None,
            };
            crate::filter::apply(filter, texels, &mut sub.pixels, width, height);
            let mask = local.shape_coverage(
                &Shape::Rect(local.scene_rect),
                FillRule::NonZero,
                Affine::IDENTITY,
                &local_clips,
            );
            for (px, m) in sub.pixels.iter_mut().zip(mask) {
                *px = px.map(|v| v * m);
            }
        }
        Ok(sub.pixels)
    }

    /// A display-list group: members composite with each other in the
    /// group's `blend_space` (the level's canvas stores premultiplied
    /// values in that space), its filter applies, and the group composites
    /// onto the level below with `opacity` and `blend`. A pass-through
    /// group opens no level: its members draw into the canvas on top of
    /// `chain`. An opaque `Normal` linear group that isolates only for a
    /// blend within shares the enclosing level's space.
    fn render_group(
        &self,
        group: &Group,
        tf: Affine,
        clips: &[Vec<Segment>],
        chain: &mut Vec<Level>,
        resources: &mut Resources,
        backdrops: &mut Backdrops<'_>,
    ) -> Result<(), RenderError> {
        let parent_space = chain.last().expect("a canvas is always pushed").space;
        if group_passes_through(group, parent_space) {
            return self.render_group_items(&group.items, tf, clips, chain, resources, backdrops);
        }
        // The group's level stores the space its members composite in:
        // its declared `blend_space`, else the space it composites into.
        let space = resolve_space(group.blend_space, parent_space);
        let semantic =
            group.blend != BlendMode::Normal || space != parent_space || group.filter.is_some();
        let (w, h) = (top(chain).width, top(chain).height);
        chain.push(Level {
            canvas: Canvas::new(w, h, [0.0; 4]),
            opacity: group.opacity,
            blend: group.blend,
            space,
            semantic,
        });
        self.render_group_items(&group.items, tf, clips, chain, resources, backdrops)?;
        let Level {
            canvas: mut sub,
            opacity,
            blend: mode,
            space,
            ..
        } = chain.pop().expect("the group level is pushed above");
        if let Some(filter) = group.filter.as_deref() {
            self.filter_level(&mut sub, space, filter, clips, resources)?;
        }
        let dst_space = chain.last().map_or(BlendSpace::Linear, |l| l.space);
        for (dst, &src) in top(chain).pixels.iter_mut().zip(&sub.pixels) {
            let s = src.map(|v| v * opacity);
            *dst = if mode == BlendMode::Normal && space == dst_space {
                src_over(*dst, s)
            } else {
                composite_pixel(mode, space, dst_space, space, *dst, s)
            };
        }
        Ok(())
    }

    /// A group's members, in order, into the canvas on top of `chain`.
    fn render_group_items(
        &self,
        items: &[GroupItem],
        tf: Affine,
        clips: &[Vec<Segment>],
        chain: &mut Vec<Level>,
        resources: &mut Resources,
        backdrops: &mut Backdrops<'_>,
    ) -> Result<(), RenderError> {
        for item in items {
            match item {
                GroupItem::Draw(draw) => {
                    self.render_draw(draw, tf, clips, chain, resources, backdrops)?;
                }
                GroupItem::Group(inner) => {
                    self.render_group(inner, tf, clips, chain, resources, backdrops)?;
                }
            }
        }
        Ok(())
    }

    /// Porter-Duff operators where a transparent source changes the
    /// destination: the composite is bounded by the effective clip (or the
    /// whole parent when unclipped).
    const fn is_destructive(blend: BlendMode) -> bool {
        matches!(
            blend,
            BlendMode::Clear
                | BlendMode::Src
                | BlendMode::SrcIn
                | BlendMode::SrcOut
                | BlendMode::DestIn
                | BlendMode::DestAtop
        )
    }

    /// The canvas member `child`, which opens a level of its own, draws
    /// its sample into. A filtered member's sample stays outside the
    /// filter: in the enclosing canvas when the member's composite — its
    /// opacity, blend and blend space — is a no-op, otherwise in its
    /// member scope. Any other member's sample is its own level's
    /// bottom-most content.
    fn sample_canvas(child: &Layer, enclosing: BlendSpace) -> SampleCanvas {
        if child.filter.is_none() {
            SampleCanvas::Own
        } else if child.opacity >= 1.0
            && child.blend == BlendMode::Normal
            && resolve_space(child.blend_space, enclosing) == enclosing
        {
            SampleCanvas::Enclosing
        } else {
            SampleCanvas::MemberScope
        }
    }

    /// Draw the member's shared group capture into `canvas`,
    /// source-over, at full strength — the member's own scope
    /// attenuates it at composite. `clips` is the enclosing clip stack;
    /// the member's own clip is the sampled shape.
    ///
    /// A union member's composite coverage is its antialiased ownership
    /// weight times the antialiased coverage of `field < outer`,
    /// evaluated at pixel centres against the group's shared field —
    /// it replaces the member's clip coverage here only; the member's
    /// own content stays clipped as today. A lone member with `outer >
    /// 0` folds to its own field. SDF built-ins read the field's
    /// distance and normal, the same way a shader effect does.
    ///
    /// # Errors
    /// `RenderError::Backdrop` when the member has no clip, or a union
    /// member's clip has no analytic SDF.
    fn backdrop_sample(
        &self,
        child: &Layer,
        tf: Affine,
        clips: &[Vec<Segment>],
        canvas: &mut Canvas,
        space: BlendSpace,
        backdrops: &mut Backdrops<'_>,
    ) -> Result<(), RenderError> {
        let gid = child.backdrop.expect("callers check backdrop membership");
        let clip = child.clip.as_ref().ok_or_else(|| {
            RenderError::Backdrop(format!("backdrop group {gid} member layer has no clip"))
        })?;
        let union = backdrops.group(gid)?.union;
        let member_space = backdrops.group(gid)?.blend_space;
        let outer = child.backdrop_outer;
        let field_member = union.is_some() || outer > 0.0;
        // The union composite's clip is the ancestors' alone; the
        // member's own clip enters through the field below.
        let coverage = if field_member {
            self.shape_coverage(
                &Shape::Rect(self.scene_rect),
                FillRule::NonZero,
                Affine::IDENTITY,
                clips,
            )
        } else {
            self.shape_coverage(clip, FillRule::NonZero, tf, clips)
        };
        if let Some(capture) = backdrops.captures.get(&gid) {
            let sdf_clip = member_sdf_clip(child, clip, tf, field_member)?;
            // The member's position in the group's paint order — the
            // ownership tie-break's `ord`.
            let ord = if union.is_some() {
                let next = backdrops.ords.entry(gid).or_insert(0);
                let ord = *next;
                *next += 1;
                ord
            } else {
                0
            };
            // A shader effect's capture reads, bound once for the member.
            let shader_module = member_shader(child)?;
            let union_members = || {
                backdrops
                    .unions
                    .get(&gid)
                    .expect("union members are collected before sampling")
                    .as_slice()
            };
            let reads = MemberReads {
                capture,
                union: union.map(|k| (union_members(), k, ord)),
                sdf_clip: sdf_clip.as_ref(),
                inv_tf: tf.inverse(),
                bounds: tf.transform_rect_bbox(clip.bounding_box()),
            };
            let shader = shader_module
                .as_ref()
                .map(|(module, params)| (module.eval(&reads), params));
            let cw = canvas.width;
            #[expect(
                clippy::cast_precision_loss,
                reason = "pixel indices are far below 2^53"
            )]
            for (i, dst) in canvas.pixels.iter_mut().enumerate() {
                let p = [(i % cw) as f64 + 0.5, (i / cw) as f64 + 0.5];
                // The field's coverage factor: `w_own · coverage(field −
                // outer, w)` for a union member, `coverage(d − outer, 1)`
                // for a lone `outer` member (an own field's gradient is
                // unit), 1 otherwise.
                let (field_cov, field) = if let Some((members, k, ord)) = reads.union {
                    let (d, n, w_own, w) = union_field(members, k, ord, p);
                    (
                        w_own * (0.5 - (d - outer) / w).clamp(0.0, 1.0),
                        Some((d, n)),
                    )
                } else if outer > 0.0 {
                    let (shape, clip_tf) =
                        sdf_clip.as_ref().expect("outer members carry a box clip");
                    let (d, _) = crate::sdf::distance_and_normal(shape, clip_tf, p);
                    ((0.5 - (d - outer)).clamp(0.0, 1.0), None)
                } else {
                    (1.0, None)
                };
                let c = coverage[i] * field_cov;
                if c == 0.0 {
                    continue;
                }
                let src = match &shader {
                    Some((eval, params)) => eval.at(&reads.pixel(p, field), params),
                    None => sample_backdrop(child, capture, p, sdf_clip.as_ref(), field),
                };
                // The sample — read in the linear working space — at its
                // coverage blends source-over in the group's member
                // space: the canvas converts into it and the result back.
                let src = move_space(src.map(|v| v * c), BlendSpace::Linear, member_space);
                *dst = if member_space == space {
                    src_over(*dst, src)
                } else {
                    move_space(
                        src_over(move_space(*dst, space, member_space), src),
                        member_space,
                        space,
                    )
                };
            }
        }
        Ok(())
    }

    /// Exact coverage of `shape` under `tf`, clipped by every clip set.
    fn shape_coverage(
        &self,
        shape: &Shape,
        rule: FillRule,
        tf: Affine,
        clips: &[Vec<Segment>],
    ) -> Vec<f64> {
        let mut segs = edges(&shape_polylines(shape, tf));
        for clip in clips {
            segs = intersect_edges(&segs, rule, clip);
        }
        let mut cov = Coverage::new(self.width, self.height);
        for &s in &segs {
            cov.add_line(s.0, s.1, s.2, s.3);
        }
        cov.finish(rule)
    }

    /// The general silhouette reference: capture outside the viewport, blur
    /// with shape-space covariance, and apply the enclosing clip afterwards.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "corpus shapes and surface dimensions are finite and small"
    )]
    fn silhouette_coverage(
        &self,
        shape: &Shape,
        sigma: f64,
        spread: f64,
        offset: [f64; 2],
        tf: Affine,
        clips: &[Vec<Segment>],
    ) -> Vec<f64> {
        let [a, b, c, d, _, _] = tf.as_coeffs();
        let reach = 6.0f64.mul_add(sigma, spread.abs());
        let px = reach.mul_add(a.hypot(c), 2.0).ceil().max(0.0) as usize;
        let py = reach.mul_add(b.hypot(d), 2.0).ceil().max(0.0) as usize;
        let (width, height) = (self.width + 2 * px, self.height + 2 * py);
        let renderer = Self::new(width, height);
        let place = Affine::translate((px as f64, py as f64))
            * tf
            * Affine::translate(Vec2::new(offset[0], offset[1]));
        let coverage = renderer.shape_coverage(shape, FillRule::NonZero, place, &[]);
        let spread_cov =
            crate::shadow::morph_spread(&coverage, width, height, spread, [a, b, c, d]);
        let blurred = crate::shadow::affine_blur(&spread_cov, width, height, sigma, [a, b, c, d]);
        let clip = (!clips.is_empty()).then(|| {
            self.shape_coverage(
                &Shape::Rect(self.scene_rect),
                FillRule::NonZero,
                Affine::IDENTITY,
                clips,
            )
        });
        let mut out = Vec::with_capacity(self.width * self.height);
        for y in 0..self.height {
            for x in 0..self.width {
                let value = blurred[(y + py) * width + x + px]
                    * clip.as_ref().map_or(1.0, |c| c[y * self.width + x]);
                out.push(value);
            }
        }
        out
    }

    /// Composite `paint` over `canvas`, multiplied by `coverage`; the paint
    /// is sampled at pixel centres in the items' user space (`inv_tf`).
    /// # Errors
    /// `RenderError` on missing resources.
    fn composite_paint(
        canvas: &mut Canvas,
        space: BlendSpace,
        coverage: &[f64],
        paint: &Paint,
        inv_tf: Affine,
        resources: &mut Resources,
    ) -> Result<(), RenderError> {
        let (w, h) = (canvas.width, canvas.height);
        #[expect(
            clippy::cast_precision_loss,
            reason = "pixel indices are far below 2^53"
        )]
        for py in 0..h {
            for px in 0..w {
                let c = coverage[py * w + px];
                if c <= 0.0 {
                    continue;
                }
                let p = inv_tf * Point::new(px as f64 + 0.5, py as f64 + 0.5);
                // A member draw lands in the level's storage space.
                let src = move_space(
                    eval_paint(paint, p, resources)?.map(|v| v * c),
                    BlendSpace::Linear,
                    space,
                );
                let idx = py * w + px;
                canvas.pixels[idx] = src_over(canvas.pixels[idx], src);
            }
        }
        Ok(())
    }

    /// Composite a fill's shader paint over `canvas`, multiplied by
    /// `coverage`: the shader is evaluated at each pixel centre, at the
    /// `uv` its user-space point takes across `bounds`. `resolution` is the
    /// ceiled device size of `bounds`, the texture an engine renders the
    /// paint into.
    /// # Errors
    /// [`RenderError::Shader`] when the composed module does not parse.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "pixel indices are far below 2^53; the shader's inputs are f32"
    )]
    fn composite_shader(
        canvas: &mut Canvas,
        space: BlendSpace,
        coverage: &[f64],
        shader: &cherenkov_scene::ShaderPaint,
        bounds: kurbo::Rect,
        tf: Affine,
    ) -> Result<(), RenderError> {
        let module = crate::shader::PaintModule::new(&shader.source)?;
        let device = tf.transform_rect_bbox(bounds);
        let resolution = [
            device.width().ceil().max(1.0) as f32,
            device.height().ceil().max(1.0) as f32,
        ];
        let eval = module.eval(&shader.params, resolution);
        let inv_tf = tf.inverse();
        let w = canvas.width;
        for (idx, &c) in coverage.iter().enumerate() {
            if c <= 0.0 {
                continue;
            }
            let p = inv_tf * Point::new((idx % w) as f64 + 0.5, (idx / w) as f64 + 0.5);
            let uv = [
                ((p.x - bounds.x0) / bounds.width()) as f32,
                ((p.y - bounds.y0) / bounds.height()) as f32,
            ];
            let position = [uv[0] * resolution[0], uv[1] * resolution[1]];
            let src = move_space(
                eval.at(uv, position).map(|v| v * c),
                BlendSpace::Linear,
                space,
            );
            canvas.pixels[idx] = src_over(canvas.pixels[idx], src);
        }
        Ok(())
    }

    #[allow(clippy::many_single_char_names)] // u/v/w/h/x/y are the natural names
    #[expect(
        clippy::cast_precision_loss,
        reason = "pixel and image indices are far below 2^53"
    )]
    fn render_draw(
        &self,
        draw: &Draw,
        tf: Affine,
        clips: &[Vec<Segment>],
        chain: &mut Vec<Level>,
        resources: &mut Resources,
        backdrops: &mut Backdrops<'_>,
    ) -> Result<(), RenderError> {
        let inv_tf = tf.inverse();
        match draw {
            Draw::Fill { shape, rule, paint } => {
                let coverage = self.shape_coverage(shape, *rule, tf, clips);
                let space = chain.last().map_or(BlendSpace::Linear, |l| l.space);
                let canvas = top(chain);
                if let Paint::Shader(shader) = paint {
                    let bounds = shape.bounding_box();
                    Self::composite_shader(canvas, space, &coverage, shader, bounds, tf)?;
                } else {
                    Self::composite_paint(canvas, space, &coverage, paint, inv_tf, resources)?;
                }
            }
            Draw::Stroke {
                shape,
                stroke,
                paint,
            } => {
                let mut segs = edges(&stroke_polylines_device(shape, stroke, tf));
                for clip in clips {
                    segs = intersect_edges(&segs, FillRule::NonZero, clip);
                }
                let mut cov = Coverage::new(self.width, self.height);
                for &s in &segs {
                    cov.add_line(s.0, s.1, s.2, s.3);
                }
                let coverage = cov.finish(FillRule::NonZero);
                let space = chain.last().map_or(BlendSpace::Linear, |l| l.space);
                Self::composite_paint(top(chain), space, &coverage, paint, inv_tf, resources)?;
            }
            Draw::Shadow {
                shape,
                blur_sigma,
                spread,
                offset,
                color,
            } => {
                let blurred = self.shadow_coverage(shape, *blur_sigma, *spread, *offset, tf, clips);
                let src = to_working(color);
                let space = chain.last().map_or(BlendSpace::Linear, |l| l.space);
                for (px, &cov) in top(chain).pixels.iter_mut().zip(&blurred) {
                    if cov > 0.0 {
                        *px = src_over(
                            *px,
                            move_space(src.map(|v| v * cov), BlendSpace::Linear, space),
                        );
                    }
                }
            }
            Draw::Glyphs(run) => {
                let items = glyphs::items_for_glyph_run(run, tf, resources, self.scene_rect)?;
                self.render_items(&items, tf, clips, chain, resources, backdrops)?;
            }
            Draw::Image {
                image,
                encoding,
                dst,
                sampling,
            } => {
                let (dw, dh) = (dst.x1 - dst.x0, dst.y1 - dst.y0);
                let coverage =
                    self.shape_coverage(&Shape::Rect(*dst), FillRule::NonZero, tf, clips);
                let img = resources.image(*image, *encoding)?.clone();
                let (w, h) = (top(chain).width, top(chain).height);
                for py in 0..h {
                    for px in 0..w {
                        let c = coverage[py * w + px];
                        if c <= 0.0 {
                            continue;
                        }
                        let p = inv_tf * Point::new(px as f64 + 0.5, py as f64 + 0.5);
                        // sample_image takes image-space coordinates: the
                        // image spans [0, w] × [0, h] over `dst`.
                        let u = (p.x - dst.x0) / dw * img.width as f64;
                        let v = (p.y - dst.y0) / dh * img.height as f64;
                        let src = sample_image(&img, u, v, *sampling).map(|x| x * c);
                        let idx = py * w + px;
                        let space = chain.last().map_or(BlendSpace::Linear, |l| l.space);
                        top(chain).pixels[idx] = src_over(
                            top(chain).pixels[idx],
                            move_space(src, BlendSpace::Linear, space),
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

/// The member's backdrop composite at device pixel centre `p`: the
/// per-member effect's sample of the filtered capture, before coverage and
/// opacity. The capture is `width × height` texels at `scale` against
/// device pixels: a device point `q` samples it bilinearly at `q · scale`.
/// `sdf_clip` is the member clip's box shape and box → box-local inverse,
/// `Some` whenever the effect reads the clip's SDF. `field` is the
/// union field's `(distance, normal)` at `p` — `Some` exactly when the
/// group has one, and then it is what the SDF effects read.
#[allow(clippy::many_single_char_names)] // p/q/c/t/d/n name points and pixel values
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "pixel-centre coordinates index the capture after clamping"
)]
fn sample_backdrop(
    layer: &Layer,
    capture: &Capture,
    p: [f64; 2],
    sdf_clip: Option<&(crate::sdf::BoxShape, Affine)>,
    field: Option<(f64, [f64; 2])>,
) -> [f64; 4] {
    use cherenkov_scene::BackdropEffectSpec as E;
    let (base, scale) = (&capture.canvas, capture.scale);
    let (width, height) = (base.width, base.height);
    let pixels = &base.pixels;
    let at = |q: [f64; 2]| capture_at(capture, q);
    let at_level = |q: [f64; 2], level: f64| capture_level(capture, q, level);
    // The SDF effects' `(d, n)`: the union field when the group has
    // one, else the member's own box SDF — evaluated once, lazily.
    let dn = || {
        field.unwrap_or_else(|| {
            let (shape, clip_tf) = sdf_clip.expect("SDF effects carry a box clip");
            crate::sdf::distance_and_normal(shape, clip_tf, p)
        })
    };
    match &layer.backdrop_effect {
        // `bilinear` at a texel centre is the texel: a 1:1 capture keeps
        // the exact pre-effect read.
        None if scale >= 1.0 => move_space(
            pixels[usize::min(p[1] as usize, height - 1) * width
                + usize::min(p[0] as usize, width - 1)],
            capture.space,
            BlendSpace::Linear,
        ),
        None => at(p),
        Some(E::ColorMatrix { matrix }) => {
            // 3x4 on the premultiplied sample, filtrate layout: the fourth
            // column is a bias that scales with alpha; alpha passes through.
            let c = at(p);
            [
                matrix[0].mul_add(
                    c[0],
                    matrix[1].mul_add(c[1], matrix[2].mul_add(c[2], matrix[3] * c[3])),
                ),
                matrix[4].mul_add(
                    c[0],
                    matrix[5].mul_add(c[1], matrix[6].mul_add(c[2], matrix[7] * c[3])),
                ),
                matrix[8].mul_add(
                    c[0],
                    matrix[9].mul_add(c[1], matrix[10].mul_add(c[2], matrix[11] * c[3])),
                ),
                c[3],
            ]
        }
        Some(E::Refraction { depth, strength }) => {
            let (d, n) = dn();
            let t = (1.0 + d / depth).clamp(0.0, 1.0);
            let q = [
                (-n[0] * strength).mul_add(t * t, p[0]),
                (-n[1] * strength).mul_add(t * t, p[1]),
            ];
            at(q)
        }
        Some(E::RimLight {
            width: rim_w,
            color,
            gain,
        }) => {
            let (d, _) = dn();
            let t = (1.0 + d / rim_w).clamp(0.0, 1.0);
            let mut c = at(p);
            let k = color[3] * gain * t * t;
            c[0] = color[0].mul_add(k, c[0]);
            c[1] = color[1].mul_add(k, c[1]);
            c[2] = color[2].mul_add(k, c[2]);
            c
        }
        Some(E::Level {
            depth,
            edge_level,
            interior_level,
        }) => {
            let (d, _) = dn();
            let t = (1.0 + d / depth).clamp(0.0, 1.0);
            at_level(p, (edge_level - interior_level).mul_add(t, *interior_level))
        }
        Some(E::Shader { .. }) => {
            unreachable!("a shader effect evaluates through `crate::shader`")
        }
    }
}

/// The member clip's analytic box and box → device transform, which SDF
/// effects and field members need (the GPU errors the same name for a mask
/// or path clip); `None` for an effect that reads only the member pixel.
///
/// # Errors
/// [`RenderError::Backdrop`] when the clip has no analytic box.
fn member_sdf_clip(
    layer: &Layer,
    clip: &Shape,
    tf: Affine,
    field_member: bool,
) -> Result<Option<(crate::sdf::BoxShape, Affine)>, RenderError> {
    match &layer.backdrop_effect {
        None | Some(cherenkov_scene::BackdropEffectSpec::ColorMatrix { .. }) if !field_member => {
            Ok(None)
        }
        _ => crate::sdf::box_params(clip)
            .map(|(shape, extra)| Some((shape, tf * extra)))
            .ok_or_else(|| {
                if field_member {
                    union_member_clip_error(clip)
                } else {
                    RenderError::Backdrop("backdrop-effect-sdf-path".to_string())
                }
            }),
    }
}

/// A union group's members: each one's box shape and box → device
/// transform.
type UnionMembers = [(crate::sdf::BoxShape, Affine)];

/// A member's backdrop shader effect: its parsed module and packed params.
///
/// # Errors
/// [`RenderError::Shader`] when the module does not parse.
fn member_shader(
    layer: &Layer,
) -> Result<Option<(crate::shader::BackdropModule, cherenkov_shader::eval::Value)>, RenderError> {
    let Some(cherenkov_scene::BackdropEffectSpec::Shader { source, params, .. }) =
        &layer.backdrop_effect
    else {
        return Ok(None);
    };
    Ok(Some((
        crate::shader::BackdropModule::new(source)?,
        crate::shader::params(params),
    )))
}

/// A backdrop member as its shader effect sees it: the group's capture,
/// the field it draws against and its own geometry.
struct MemberReads<'a> {
    capture: &'a Capture,
    /// The group's union members, smoothing and this member's ord, when
    /// the group has a union field.
    union: Option<(&'a UnionMembers, f64, usize)>,
    /// The member clip's box shape and box → device transform.
    sdf_clip: Option<&'a (crate::sdf::BoxShape, Affine)>,
    /// Device → member-layer space.
    inv_tf: Affine,
    /// The member's device bounds.
    bounds: kurbo::Rect,
}

impl MemberReads<'_> {
    fn own_field(&self, q: [f64; 2]) -> (f64, [f64; 2]) {
        let (shape, clip_tf) = self.sdf_clip.expect("a shader effect carries a box clip");
        crate::sdf::distance_and_normal(shape, clip_tf, q)
    }

    /// The `BackdropPixel` at device pixel centre `p`, whose union field
    /// is `field` when the group has one.
    fn pixel(&self, p: [f64; 2], field: Option<(f64, [f64; 2])>) -> crate::shader::BackdropPixel {
        let (own_sdf, own_normal) = self.own_field(p);
        let (sdf, normal) = field.unwrap_or((own_sdf, own_normal));
        let local = self.inv_tf * Point::new(p[0], p[1]);
        crate::shader::BackdropPixel {
            p,
            sdf,
            normal,
            own_sdf,
            size: [self.bounds.width(), self.bounds.height()],
            // The scene records at one device pixel per logical pixel.
            scale: 1.0,
            local: [local.x, local.y],
        }
    }
}

impl crate::shader::BackdropReads for MemberReads<'_> {
    fn sample(&self, q: [f64; 2]) -> [f64; 4] {
        capture_at(self.capture, q)
    }

    fn sample_level(&self, q: [f64; 2], level: f64) -> [f64; 4] {
        capture_level(self.capture, q, level)
    }

    fn field(&self, q: [f64; 2]) -> (f64, [f64; 2], f64) {
        self.union.map_or_else(
            || {
                let (d, n) = self.own_field(q);
                (d, n, 1.0)
            },
            |(members, smoothing, ord)| {
                let (d, n, own, _) = union_field(members, smoothing, ord, q);
                (d, n, own)
            },
        )
    }

    fn sibling_count(&self) -> u32 {
        self.union.map_or(0, |(members, _, _)| {
            u32::try_from(members.len()).expect("union member count fits in u32")
        })
    }

    fn sibling_index(&self) -> u32 {
        self.union.map_or(0, |(_, _, ord)| {
            u32::try_from(ord).expect("union member index fits in u32")
        })
    }

    fn sibling(&self, index: u32, q: [f64; 2]) -> (f64, [f64; 2], [f64; 4]) {
        use crate::sdf::distance_and_normal;

        let Some((members, _, _)) = self.union else {
            return (0.0, [0.0, 0.0], [0.0; 4]);
        };
        let Some((shape, clip_tf)) = members.get(index as usize) else {
            return (0.0, [0.0, 0.0], [0.0; 4]);
        };
        let (d, n) = distance_and_normal(shape, clip_tf, q);
        (d, n, [0.0; 4])
    }
}

/// `backdrop_sample(q)`: the capture's bilinear read at device point `q`,
/// texel coordinate `q · s`, interpolated in the capture's space and
/// returned in the linear working space.
fn capture_at(capture: &Capture, q: [f64; 2]) -> [f64; 4] {
    let (base, scale) = (&capture.canvas, capture.scale);
    let read = crate::sdf::bilinear(
        &base.pixels,
        base.width,
        base.height,
        [q[0] * scale, q[1] * scale],
    );
    move_space(read, capture.space, BlendSpace::Linear)
}

/// `backdrop_sample_level(q, level)`: `level` clamped to `[0, n−1]`,
/// bilinear at `floor`/`ceil` mixed by `fract`, at level-k texel
/// coordinate `q · s / 2^k`, interpolated in the capture's space and
/// returned in the linear working space.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the clamped level indexes the pyramid"
)]
fn capture_level(capture: &Capture, q: [f64; 2], level: f64) -> [f64; 4] {
    let (base, levels, scale) = (&capture.canvas, &capture.levels, capture.scale);
    let n = f64::from(u32::try_from(levels.len()).expect("levels ≤ 8")) + 1.0;
    let lc = level.clamp(0.0, n - 1.0);
    let k0 = lc.floor();
    let k1 = (k0 + 1.0).min(n - 1.0);
    let read = |k: f64| {
        let k = k as usize;
        let c = if k == 0 { base } else { &levels[k - 1] };
        let div = f64::from(1u32 << k);
        crate::sdf::bilinear(
            &c.pixels,
            c.width,
            c.height,
            [q[0] * scale / div, q[1] * scale / div],
        )
    };
    let (lo, hi) = (read(k0), read(k1));
    let t = lc - k0;
    move_space(
        std::array::from_fn(|i| (hi[i] - lo[i]).mul_add(t, lo[i])),
        capture.space,
        BlendSpace::Linear,
    )
}

/// The `Backdrop` error for a union member whose clip gives
/// [`crate::sdf::box_params`] no shape: `backdrop-union-degenerate-member`
/// for a degenerate box (a zero-radius circle or ellipse, or a line —
/// the cases `box_shape` maps to `None`), `backdrop-effect-sdf-path`
/// for a clip with no analytic boundary at all (a path).
fn union_member_clip_error(clip: &cherenkov_scene::Shape) -> RenderError {
    let degenerate = match clip {
        cherenkov_scene::Shape::Circle(c) => c.radius <= 0.0,
        cherenkov_scene::Shape::Ellipse(e) => e.radii().x <= 0.0 || e.radii().y <= 0.0,
        cherenkov_scene::Shape::Line(_) => true,
        _ => false,
    };
    RenderError::Backdrop(if degenerate {
        "backdrop-union-degenerate-member".to_string()
    } else {
        "backdrop-effect-sdf-path".to_string()
    })
}

/// A union group's field at device pixel centre `p`, in f64:
/// `(field, normal, w_own, w)` — every member's distance and outward
/// normal folded in ascending order with the quadratic smin
/// `m ← min(m, d) − h²·k/4`, `h = max(k − |m − d|, 0)/k` (the fold is
/// sorted, so `|m − d| = d − m`), the folded gradient's unit normal,
/// member `ord`'s ownership weight `a_ord / Σ_j a_j`, and the folded
/// gradient's length `w` (the field's pixel width).
///
/// `a_i` is the antialiased ownership of member `i` against its nearest
/// competitor: `f_i = d₂ − d_i`, `a_i = clamp(0.5 + f_i/|∇d₂ − ∇d_i|,
/// 0, 1)`, where `d₂` is the smallest distance among the *other*
/// members — the ownership boundary's own slope, which does not cancel
/// between facing edges. Only where `|∇d₂ − ∇d_i| < 1e-6` (coincident
/// shapes) is ownership a hard step, an exact `f_i == 0` tie going to
/// the earliest member in paint order — which `order[0]` names, the
/// stable sort keeping ties in that order. The weights partition unity,
/// including near a triple point.
fn union_field(
    members: &[(crate::sdf::BoxShape, Affine)],
    smoothing: f64,
    ord: usize,
    pixel: [f64; 2],
) -> (f64, [f64; 2], f64, f64) {
    let count = members.len();
    let mut dists = Vec::with_capacity(count);
    let mut grads = Vec::with_capacity(count);
    for (shape, clip_tf) in members {
        let (dist, grad) = crate::sdf::distance_and_normal(shape, clip_tf, pixel);
        dists.push(dist);
        grads.push(grad);
    }
    // Ascending by distance; `sort_by` is stable, keeping exact ties in
    // paint order.
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by(|&a, &b| dists[a].total_cmp(&dists[b]));
    let mut field = dists[order[0]];
    let mut grad = grads[order[0]];
    for &j in &order[1..] {
        let blend = (smoothing - (dists[j] - field)).max(0.0) / smoothing;
        field = (blend * blend * smoothing).mul_add(-0.25, field);
        let share = 0.5 * blend;
        grad[0] = share.mul_add(grads[j][0] - grad[0], grad[0]);
        grad[1] = share.mul_add(grads[j][1] - grad[1], grad[1]);
    }
    let width = grad[0].hypot(grad[1]).max(1e-6);
    let nrm = [grad[0] / width, grad[1] / width];
    // `a_j` per member, against its nearest competitor `order[0]` (or
    // `order[1]` when `j` itself is the argmin).
    let w_own = if count == 1 {
        1.0
    } else {
        let mut sum = 0.0f64;
        let mut own = 0.0f64;
        for j in 0..count {
            let other = if order[0] == j { order[1] } else { order[0] };
            let f = dists[other] - dists[j];
            let slope = (grads[other][0] - grads[j][0]).hypot(grads[other][1] - grads[j][1]);
            let a = if slope < 1e-6 {
                if f > 0.0 || (f == 0.0 && j == order[0]) {
                    1.0
                } else {
                    0.0
                }
            } else {
                (0.5 + f / slope).clamp(0.0, 1.0)
            };
            sum += a;
            if j == ord {
                own = a;
            }
        }
        own / sum
    };
    (field, nrm, w_own, width)
}

/// The capture grid of `canvas` at `scale` (`0 < s < 1`): texel `(i, j)`
/// holds the area-weighted mean of `canvas` over the device rect
/// `[i/s, (i+1)/s) × [j/s, (j+1)/s)` clipped to the canvas, so the grid is
/// `⌈w·s⌉ × ⌈h·s⌉` texels anchored at the device origin.
fn downsample(canvas: &Canvas, scale: f64) -> Canvas {
    let (cw, ch) = (
        grid_len(canvas.width, scale),
        grid_len(canvas.height, scale),
    );
    let wx = box_weights(canvas.width, cw, scale);
    let wy = box_weights(canvas.height, ch, scale);
    // Rows first, then columns: the box is separable and its weights are
    // normalized per axis.
    let mut rows = vec![[0.0; 4]; cw * canvas.height];
    for y in 0..canvas.height {
        for (i, taps) in wx.iter().enumerate() {
            let mut acc = [0.0; 4];
            for &(k, w) in taps {
                let s = canvas.pixels[y * canvas.width + k];
                for (a, &c) in acc.iter_mut().zip(&s) {
                    *a = w.mul_add(c, *a);
                }
            }
            rows[y * cw + i] = acc;
        }
    }
    let mut pixels = vec![[0.0; 4]; cw * ch];
    for (j, taps) in wy.iter().enumerate() {
        for i in 0..cw {
            let mut acc = [0.0; 4];
            for &(k, w) in taps {
                let s = rows[k * cw + i];
                for (a, &c) in acc.iter_mut().zip(&s) {
                    *a = w.mul_add(c, *a);
                }
            }
            pixels[j * cw + i] = acc;
        }
    }
    Canvas {
        pixels,
        width: cw,
        height: ch,
    }
}

/// The next pyramid level: texel `(i, j)` is the mean of `src` texels
/// `(2i..=2i+1, 2j..=2j+1)` — a partial box at the grid's edge averages
/// the texels present, matching the GPU's reduce pass.
fn reduce_level(src: &Canvas) -> Canvas {
    let (w, h) = (src.width.div_ceil(2), src.height.div_ceil(2));
    let mut pixels = vec![[0.0; 4]; w * h];
    for j in 0..h {
        let (y0, y1) = (2 * j, (2 * j + 1).min(src.height - 1));
        for i in 0..w {
            let (x0, x1) = (2 * i, (2 * i + 1).min(src.width - 1));
            let mut acc = [0.0; 4];
            for y in y0..=y1 {
                for x in x0..=x1 {
                    let c = src.pixels[y * src.width + x];
                    for (a, &v) in acc.iter_mut().zip(&c) {
                        *a += v;
                    }
                }
            }
            let n = f64::from(
                u32::try_from(y1 - y0 + 1).expect("box ≤ 2 rows")
                    * u32::try_from(x1 - x0 + 1).expect("box ≤ 2 columns"),
            );
            pixels[j * w + i] = acc.map(|v| v / n);
        }
    }
    Canvas {
        pixels,
        width: w,
        height: h,
    }
}

/// The next Gaussian pyramid level: texel `(i, j)` is
/// `Σ_{a, b ∈ 0..=5} w[a]·w[b]·src(2i − 2 + a, 2j − 2 + b)` with
/// `w = [1, 5, 10, 10, 5, 1] / 32`, source indices clamped to the source
/// extent, values unclamped. The extents are the box reduction's.
fn reduce_level_gaussian(src: &Canvas) -> Canvas {
    const W: [f64; 6] = [
        1.0 / 32.0,
        5.0 / 32.0,
        10.0 / 32.0,
        10.0 / 32.0,
        5.0 / 32.0,
        1.0 / 32.0,
    ];
    let (w, h) = (src.width.div_ceil(2), src.height.div_ceil(2));
    let tap = |centre: usize, a: usize, len: usize| (2 * centre + a).saturating_sub(2).min(len - 1);
    let mut pixels = vec![[0.0; 4]; w * h];
    for j in 0..h {
        for i in 0..w {
            let mut acc = [0.0; 4];
            for (b, wy) in W.iter().enumerate() {
                let y = tap(j, b, src.height);
                for (a, wx) in W.iter().enumerate() {
                    let c = src.pixels[y * src.width + tap(i, a, src.width)];
                    for (s, &v) in acc.iter_mut().zip(&c) {
                        *s = (wx * wy).mul_add(v, *s);
                    }
                }
            }
            pixels[j * w + i] = acc;
        }
    }
    Canvas {
        pixels,
        width: w,
        height: h,
    }
}

/// `⌈len · scale⌉`: the capture grid's texel count over `len` device pixels.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "canvas sizes are small positive integers"
)]
fn grid_len(len: usize, scale: f64) -> usize {
    (len as f64 * scale).ceil() as usize
}

/// Per capture texel along one axis, the device pixels it covers and
/// their weights: texel `i` spans `[i/s, (i+1)/s)` clipped to `[0, len)`,
/// and pixel `k` weighs its overlap with that span over the span's length.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "spans are clipped to the canvas before indexing"
)]
fn box_weights(len: usize, texels: usize, scale: f64) -> Vec<Vec<(usize, f64)>> {
    let end = len as f64;
    (0..texels)
        .map(|i| {
            let lo = i as f64 / scale;
            let hi = ((i + 1) as f64 / scale).min(end);
            let span = hi - lo;
            (lo.floor() as usize..hi.ceil() as usize)
                .map(|k| {
                    let k0 = k as f64;
                    (k, ((k0 + 1.0).min(hi) - k0.max(lo)) / span)
                })
                .collect()
        })
        .collect()
}

enum BoxSpread {
    Analytic(Shape),
    Collapsed,
    Silhouette,
}

impl Renderer {
    fn shadow_coverage(
        &self,
        shape: &Shape,
        blur_sigma: f64,
        spread: f64,
        offset: [f64; 2],
        tf: Affine,
        clips: &[Vec<Segment>],
    ) -> Vec<f64> {
        let [a, b, c, d, _, _] = tf.as_coeffs();
        let axis_aligned = (b == 0.0 && c == 0.0) || (a == 0.0 && d == 0.0);
        if axis_aligned {
            match spread_box_shape(shape, spread) {
                BoxSpread::Analytic(boxed) => {
                    if tf.as_coeffs()[..4] == [1.0, 0.0, 0.0, 1.0] && clips.is_empty() {
                        let tf_off = tf * Affine::translate(Vec2::new(offset[0], offset[1]));
                        let coverage =
                            self.shape_coverage(&boxed, FillRule::NonZero, tf_off, clips);
                        return gaussian_blur(&coverage, self.width, self.height, blur_sigma);
                    }
                    return self.silhouette_coverage(&boxed, blur_sigma, 0.0, offset, tf, clips);
                }
                BoxSpread::Collapsed => return Vec::new(),
                BoxSpread::Silhouette => {}
            }
        }
        self.silhouette_coverage(shape, blur_sigma, spread, offset, tf, clips)
    }
}

/// Adjust an analytic box/circle shape by `spread` in local shape units.
fn spread_box_shape(shape: &Shape, spread: f64) -> BoxSpread {
    match shape {
        Shape::Rect(r) => {
            if spread == 0.0 {
                return BoxSpread::Analytic(Shape::Rect(*r));
            }
            let (hx, hy) = (r.width() / 2.0 + spread, r.height() / 2.0 + spread);
            if hx <= 0.0 || hy <= 0.0 {
                return BoxSpread::Collapsed;
            }
            BoxSpread::Analytic(Shape::Rect(Rect::new(
                r.x0 - spread,
                r.y0 - spread,
                r.x1 + spread,
                r.y1 + spread,
            )))
        }
        Shape::RoundedRect(rr) => {
            if spread == 0.0 {
                return BoxSpread::Analytic(Shape::RoundedRect(*rr));
            }
            let r = rr.rect();
            let (hx, hy) = (r.width() / 2.0 + spread, r.height() / 2.0 + spread);
            if hx <= 0.0 || hy <= 0.0 {
                return BoxSpread::Collapsed;
            }
            let limit = hx.min(hy);
            let map_r = |rad: f64| {
                if rad > 0.0 {
                    (rad + spread).clamp(0.0, limit)
                } else {
                    0.0
                }
            };
            let rad = rr.radii();
            BoxSpread::Analytic(Shape::RoundedRect(RoundedRect::from_rect(
                Rect::new(r.x0 - spread, r.y0 - spread, r.x1 + spread, r.y1 + spread),
                RoundedRectRadii::new(
                    map_r(rad.top_left),
                    map_r(rad.top_right),
                    map_r(rad.bottom_right),
                    map_r(rad.bottom_left),
                ),
            )))
        }
        Shape::Circle(c) => {
            if spread == 0.0 {
                return BoxSpread::Analytic(Shape::Circle(*c));
            }
            let radius = c.radius + spread;
            if radius <= 0.0 {
                return BoxSpread::Collapsed;
            }
            BoxSpread::Analytic(Shape::Circle(Circle::new(c.center, radius)))
        }
        _ => BoxSpread::Silhouette,
    }
}

/// Apply one backdrop-group filter to a captured canvas, in place.
fn apply_backdrop_filter(canvas: &mut Canvas, filter: &BackdropFilter) {
    match filter {
        BackdropFilter::GaussianBlur { sigma } => {
            crate::filter::gaussian_blur_rgba(
                *sigma,
                &mut canvas.pixels,
                canvas.width,
                canvas.height,
            );
        }
        BackdropFilter::ColorMatrix { matrix } => {
            for px in &mut canvas.pixels {
                let c = *px;
                *px = [
                    matrix[0].mul_add(
                        c[0],
                        matrix[1].mul_add(c[1], matrix[2].mul_add(c[2], matrix[3] * c[3])),
                    ),
                    matrix[4].mul_add(
                        c[0],
                        matrix[5].mul_add(c[1], matrix[6].mul_add(c[2], matrix[7] * c[3])),
                    ),
                    matrix[8].mul_add(
                        c[0],
                        matrix[9].mul_add(c[1], matrix[10].mul_add(c[2], matrix[11] * c[3])),
                    ),
                    c[3],
                ];
            }
        }
    }
}

/// Edges of `shape` under `tf` (used for clip boundaries), flattened in
/// device space.
fn shape_edges(shape: &Shape, tf: Affine) -> Vec<Segment> {
    edges(&shape_polylines(shape, tf))
}

/// The clip stack for `layer`: its own clip (in scene space), empty if none.
fn scene_clip_stack(layer: &Layer, tf: Affine, _w: usize, _h: usize) -> Vec<Vec<Segment>> {
    layer
        .clip
        .as_ref()
        .map_or_default(|c| vec![shape_edges(c, tf)])
}

#[cfg(test)]
mod tests {
    use super::{Canvas, reduce_level, reduce_level_gaussian};

    /// Texel `(x, y)` of the source level: every channel varies, alpha
    /// included.
    fn texel(x: u8, y: u8) -> [f64; 4] {
        [
            f64::from(x),
            f64::from(y).mul_add(0.5, 0.25),
            f64::from(x * y),
            f64::from(x + 3 * y).mul_add(0.05, 0.1),
        ]
    }

    /// The mean of the listed source texels.
    fn mean(texels: &[(u8, u8)]) -> [f64; 4] {
        let n = f64::from(u8::try_from(texels.len()).expect("a box holds at most 4 texels"));
        std::array::from_fn(|c| texels.iter().map(|&(x, y)| texel(x, y)[c]).sum::<f64>() / n)
    }

    #[track_caller]
    fn assert_texel(actual: [f64; 4], expected: [f64; 4]) {
        crate::metrics::assert_close(&actual, &expected);
    }

    #[test]
    fn pyramid_partial_boxes_average_the_texels_present() {
        let src = Canvas {
            pixels: (0..5)
                .flat_map(|y| (0..5).map(move |x| texel(x, y)))
                .collect(),
            width: 5,
            height: 5,
        };
        let level = reduce_level(&src);
        assert_eq!((level.width, level.height), (3, 3));
        let at = |x: usize, y: usize| level.pixels[y * 3 + x];
        // A full box.
        assert_texel(at(1, 1), mean(&[(2, 2), (3, 2), (2, 3), (3, 3)]));
        // The right edge's partial box: column 4 alone, two rows.
        assert_texel(at(2, 1), mean(&[(4, 2), (4, 3)]));
        // The bottom edge's partial box: row 4 alone, two columns.
        assert_texel(at(1, 2), mean(&[(2, 4), (3, 4)]));
        // The corner: the single texel present.
        assert_texel(at(2, 2), texel(4, 4));
    }

    /// The Gaussian kernel weight of tap `a` in `0..=5`.
    fn weight(a: usize) -> f64 {
        [1.0, 5.0, 10.0, 10.0, 5.0, 1.0][a] / 32.0
    }

    #[test]
    fn gaussian_pyramid_weights_a_clamped_six_by_six_footprint() {
        let src = Canvas {
            pixels: (0..5)
                .flat_map(|y| (0..5).map(move |x| texel(x, y)))
                .collect(),
            width: 5,
            height: 5,
        };
        let level = reduce_level_gaussian(&src);
        assert_eq!((level.width, level.height), (3, 3));
        // The footprint of texel `(i, j)` is source texels `2i − 2 ..= 2i + 3`
        // by `2j − 2 ..= 2j + 3`, indices clamped to `0..=4`.
        let expected = |i: usize, j: usize| {
            let mut acc = [0.0; 4];
            for b in 0..6 {
                for a in 0..6 {
                    let x = u8::try_from((2 * i + a).saturating_sub(2).min(4)).expect("clamped");
                    let y = u8::try_from((2 * j + b).saturating_sub(2).min(4)).expect("clamped");
                    for (s, v) in acc.iter_mut().zip(texel(x, y)) {
                        *s = (weight(a) * weight(b)).mul_add(v, *s);
                    }
                }
            }
            acc
        };
        for j in 0..3 {
            for i in 0..3 {
                assert_texel(level.pixels[j * 3 + i], expected(i, j));
            }
        }
    }
}
