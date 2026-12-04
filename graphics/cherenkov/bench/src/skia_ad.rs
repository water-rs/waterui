//! Skia adapter: `skia-cpu` (raster surface), `skia-vulkan` (Ganesh on
//! Vulkan, Linux and Android only) and `skia-metal` (Graphite on Metal,
//! Apple platforms only).
//!
//! Colour: `skia-safe` renders into premultiplied `RGBAF16` surfaces whose
//! colour space is linear Display P3 (CICP primaries 12 / transfer 8) —
//! the suite working space — so HDR and wide-gamut values are carried
//! unclamped end to end and the `HdrColor`/`WideGamut` claims are real.
//! A scene whose root level composites in encoded sRGB (every root item
//! an encoded-sRGB group, through ordinary transform layers) renders into
//! an encoded-sRGB surface instead,
//! and each group into a layer of its own space, so every composite
//! happens in the space the scene declares. Readback is `f16`
//! premultiplied linear P3 decoded to `f32`.
//!
//! Prepare/encode/submit split: `prepare` runs once per scene — feature
//! check, render-target creation, PNG decode, typeface/font creation,
//! gradient shaders — and converts the scene into a `Cmd` list of
//! pre-resolved Skia objects. The timed per-frame `encode` replays that
//! list: the `Canvas` draw calls themselves (Skia's recording API — on a
//! raster surface they rasterize immediately; on the Ganesh surface they
//! record into the deferred display list that `submit` flushes). `submit`
//! is flush + optional readback.
//!
//! Ganesh Vulkan and Graphite Metal submit asynchronously. Neither pinned
//! backend implements GPU timing statistics, so GPU time is unavailable.
//! Completion is awaited at the measurement-window boundary, or per frame
//! for a synchronous capacity probe.
//!
//! Variable fonts: scene `normalized_coords` are post-avar normalized
//! values; Skia wants design (user) coordinates, so the adapter inverts
//! the avar1 per-axis segment maps and then unnormalizes through fvar.
//! For `avar` version 2 fonts the var-store warps cannot be inverted
//! pointwise — only the segment maps are applied, an approximation
//! documented in `sk_font`.

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use cherenkov_oracle::{F32Image, color as oc};
use cherenkov_scene::{
    BlendMode as SBlend, BlendSpace, Draw, Extend, Feature, FillRule, GlyphRun, Group, GroupItem,
    Item, Layer, Paint as SPaint, ResourceHash, Sampling as SSampling, Scene, Shape as SShape,
    StrokeStyle,
};
use kurbo::{Affine, BezPath, PathEl};
use read_fonts::TableProvider;
use read_fonts::tables::avar::AxisValueMap;
use skia_safe::{
    AlphaType, BlurStyle, Canvas, ClipOp, Color4f, ColorSpace, ColorType, Data, Font,
    FontArguments, FontMgr, FourByteTag, GlyphId, Image, ImageInfo, MaskFilter, Matrix, Paint,
    Path, PathBuilder, PathEffect, PathFillType, Point, RRect, Rect, SamplingOptions, Surface,
    TileMode, Typeface, Vector,
    canvas::{SaveLayerRec, SrcRectConstraint},
    font_arguments::{VariationPosition, variation_position},
    gradient::{
        Colors as GradColors, Gradient, Interpolation, interpolation as grad_interpolation,
        shaders as grad_shaders,
    },
    image_filters, named_primaries, named_transfer_fn,
    paint::{Cap, Join, Style},
    sampling_options::{FilterMode, MipmapMode},
    surfaces,
};

use crate::convert::{self, Blobs};
use crate::memory::{AdapterMemory, Reading};
#[cfg(all(feature = "skia", any(target_os = "linux", target_os = "android")))]
use crate::memory::{ash_vk_memory_budget, skia_budget};
use crate::{BenchError, Counters, DeviceInfo, EncodeInput, Engine, EngineInfo, Submit};

/// Features the Skia adapter executes faithfully on its `RGBAF16`
/// linear-P3 route.
///
/// All scene features: [`Extend::None`] via `TileMode::Decal`,
/// [`Feature::Shadow`] for every shape via a blur image filter, real
/// HDR/wide-gamut output, and every gradient interpolation space
/// `SkGradient_Interpolation_ColorSpace` names — `linear-p3` is the one
/// absence and is reported unsupported.
#[must_use]
pub fn skia_features() -> Vec<Feature> {
    let mut v = vec![
        Feature::Fill,
        Feature::EvenOdd,
        Feature::Stroke,
        Feature::StrokeDash,
        Feature::Path,
        Feature::ContinuousCorners,
        Feature::LinearGradient,
        Feature::RadialGradient,
        Feature::SweepGradient,
        Feature::Image,
        Feature::ImagePaint,
        Feature::Clip,
        Feature::Opacity,
        Feature::Scroll,
        Feature::Shadow,
        Feature::Glyphs,
        Feature::FontVariations,
        // A group composites in its own `SaveLayerRec::color_space` layer,
        // where its enclosing level stores the same space (`encode_group`).
        Feature::BlendSpace(BlendSpace::SrgbEncoded),
        Feature::HdrColor,
        Feature::WideGamut,
        // Skia maps `Extend::None` to `SkTileMode::kDecal`.
        Feature::ExtendNone,
        Feature::InterpolationSpace(cherenkov_scene::ColorSpace::Srgb),
        Feature::InterpolationSpace(cherenkov_scene::ColorSpace::LinearSrgb),
        Feature::InterpolationSpace(cherenkov_scene::ColorSpace::DisplayP3),
        Feature::InterpolationSpace(cherenkov_scene::ColorSpace::Rec2020),
    ];
    for m in SBlend::ALL {
        v.push(Feature::Blend(m));
    }
    v
}

/// The upstream API the Skia adapter lacks for a declared feature — the
/// `missing_api` recorded on the report.
#[must_use]
pub const fn skia_missing_api(f: &Feature) -> Option<&'static str> {
    match f {
        Feature::InterpolationSpace(_) => {
            Some("SkGradient_Interpolation_ColorSpace has no linear-P3 value (Skia m143)")
        }
        _ => None,
    }
}

/// The surface colour space: linear Display P3 via CICP (P3-D65 primaries
/// id 12, linear transfer id 8) — the suite working space.
///
/// # Errors
/// [`BenchError::Gpu`] when Skia rejects the standard CICP combo.
fn p3_cs(engine: &'static str) -> Result<ColorSpace, BenchError> {
    ColorSpace::new_cicp(
        named_primaries::CicpId::SMPTE_EG_432_1,
        named_transfer_fn::CicpId::Linear,
    )
    .ok_or_else(|| {
        BenchError::Gpu(format!(
            "{engine}: SkColorSpace::MakeCICP(12, 8) returned null"
        ))
    })
}

/// Whether this level contains only encoded-sRGB groups and layers,
/// possibly nested in non-isolating transform layers such as
/// native-resolution scaling.
fn encoded_root(layer: &Layer) -> bool {
    layer.opacity >= 1.0
        && layer.blend == SBlend::Normal
        && !layer.items.is_empty()
        && layer.items.iter().all(|item| match item {
            Item::Group(group) => group.blend_space == Some(BlendSpace::SrgbEncoded),
            Item::Layer(child) => {
                child.blend_space == Some(BlendSpace::SrgbEncoded)
                    || (child.clip.is_none() && encoded_root(child))
            }
            Item::Draw(_) => false,
        })
}

/// The surface stores encoded sRGB when the scene declares that storage
/// space or the root's composites all use it. Ordinary transform nesting
/// does not change compositing; mixed content keeps the linear Display P3
/// working space.
fn root_space(scene: &Scene) -> BlendSpace {
    if scene.storage_space == BlendSpace::SrgbEncoded || encoded_root(&scene.root) {
        BlendSpace::SrgbEncoded
    } else {
        BlendSpace::Linear
    }
}

/// The colour space a surface or layer storing `space` is created in.
///
/// # Errors
/// [`BenchError::Gpu`] when Skia rejects the linear-P3 CICP combo.
fn space_cs(engine: &'static str, space: BlendSpace) -> Result<ColorSpace, BenchError> {
    match space {
        BlendSpace::Linear => p3_cs(engine),
        BlendSpace::SrgbEncoded => Ok(ColorSpace::new_srgb()),
    }
}

/// The surface colour space for `scene`: the space its root level
/// composites in ([`root_space`]). Readback converts it to linear P3.
///
/// # Errors
/// As [`space_cs`].
fn surface_cs(engine: &'static str, scene: &Scene) -> Result<ColorSpace, BenchError> {
    space_cs(engine, root_space(scene))
}

/// One recorded canvas operation.
enum Cmd {
    /// `canvas.draw_paint(paint)` — paints over the whole clip; a paint
    /// carries a `Color4f` + colour space, unlike `clear(Color)` which
    /// quantizes to rgba8.
    DrawPaint(Paint),
    /// `canvas.save()`.
    Save,
    /// `canvas.restore()`.
    Restore,
    /// `canvas.concat(m)`.
    Concat(Matrix),
    /// `canvas.clip_rect(r, Intersect, aa)`.
    ClipRect(Rect),
    /// `canvas.clip_rrect(rr, Intersect, aa)`.
    ClipRRect(RRect),
    /// `canvas.clip_path(p, Intersect, aa)`.
    Clip(Path),
    /// `canvas.save_layer(paint)` (blend + alpha), in the given colour
    /// space or, with `None`, the enclosing device's.
    SaveLayer(Paint, Option<ColorSpace>),
    /// `canvas.draw_rect(r, paint)`.
    DrawRect(Rect, Paint),
    /// `canvas.draw_rrect(rr, paint)`.
    DrawRRect(RRect, Paint),
    /// `canvas.draw_oval(r, paint)`.
    DrawOval(Rect, Paint),
    /// `canvas.draw_line(p0, p1, paint)`.
    DrawLine(Point, Point, Paint),
    /// `canvas.draw_path(p, paint)` (fill or stroke paint).
    Draw(Path, Paint),
    /// `canvas.draw_image_rect` with sampling.
    Image(Image, Rect, SamplingOptions, Paint),
    /// `canvas.draw_glyphs_at`.
    Glyphs(Font, Vec<GlyphId>, Vec<Point>, Paint),
}

/// Cache key for a variation-cloned typeface: `(font_blob, font_index, axis_coords)`.
type VarTypefaceKey = (ResourceHash, u32, Vec<(String, u32)>);

/// Deduplicated Skia-native resources built once per `prepare` so glyph
/// strikes and image textures share `SkTypefaceID` / `SkImage::uniqueID`
/// across draws in the same scene.
struct SkiaResources {
    font_mgr: FontMgr,
    base_typefaces: HashMap<(ResourceHash, u32), Typeface>,
    var_typefaces: HashMap<VarTypefaceKey, Typeface>,
    images: HashMap<ResourceHash, Image>,
}

impl SkiaResources {
    fn new() -> Self {
        Self {
            font_mgr: FontMgr::new(),
            base_typefaces: HashMap::new(),
            var_typefaces: HashMap::new(),
            images: HashMap::new(),
        }
    }

    fn image(&mut self, blobs: &Blobs, hash: ResourceHash) -> Result<Image, BenchError> {
        if let Some(img) = self.images.get(&hash) {
            return Ok(img.clone());
        }
        let (w, h, rgba) = convert::decode_png(blob(blobs, hash)?)?;
        let img = sk_image(w, h, &rgba);
        self.images.insert(hash, img.clone());
        Ok(img)
    }

    fn font(
        &mut self,
        engine: &'static str,
        blobs: &Blobs,
        run: &GlyphRun,
    ) -> Result<Font, BenchError> {
        let base_key = (run.font, run.font_index);
        let bytes = blob(blobs, run.font)?;
        let base = if let Some(tf) = self.base_typefaces.get(&base_key) {
            tf.clone()
        } else {
            let data = Data::new_copy(bytes.as_slice());
            let tf = self.font_mgr.new_from_data(data, run.font_index).ok_or({
                // `newFromData` delegates to the platform font service; on some
                // platforms it rejects bitmap-only fonts that carry no outline
                // tables, which is an unsupported case for this adapter, not an
                // engine error.
                BenchError::Unsupported {
                    engine,
                    feature: Feature::Glyphs,
                    api: Some("platform typeface creation requires glyph outlines"),
                }
            })?;
            self.base_typefaces.insert(base_key, tf.clone());
            tf
        };
        let tf = if run.normalized_coords.is_empty() {
            base
        } else {
            let var_key = (
                run.font,
                run.font_index,
                run.normalized_coords
                    .iter()
                    .map(|c| (c.tag.clone(), c.value.to_bits()))
                    .collect(),
            );
            if let Some(tf) = self.var_typefaces.get(&var_key) {
                tf.clone()
            } else {
                let coords = design_coords(engine, bytes, run.font_index, &run.normalized_coords)?;
                let args = FontArguments::new().set_variation_design_position(VariationPosition {
                    coordinates: &coords,
                });
                let cloned = base.clone_with_arguments(&args).ok_or_else(|| {
                    BenchError::Engine(format!("{engine}: variation clone failed"))
                })?;
                self.var_typefaces.insert(var_key, cloned.clone());
                cloned
            }
        };
        Ok(Font::from_typeface(tf, run.size))
    }
}

/// Converts the scene to the adapter's pre-resolved form — a `Cmd` list
/// of Skia-native objects (paths, paints with live shaders, `Font`s,
/// raster `Image`s). Called once in `Engine::prepare`; the per-frame
/// `encode` only replays it on the canvas.
fn build_cmds(
    scene: &Scene,
    blobs: &Blobs,
    engine: &'static str,
    counters: &mut Counters,
) -> Result<Vec<Cmd>, BenchError> {
    let mut clear = Paint::default();
    clear.set_color4f(p3_linear4f(&scene.clear), &p3_cs(engine)?);
    let mut cmds = vec![Cmd::DrawPaint(clear)];
    let mut res = SkiaResources::new();
    encode_layer(
        &mut cmds,
        &mut res,
        blobs,
        &scene.root,
        root_space(scene),
        engine,
        counters,
    )?;
    Ok(cmds)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia APIs take f32; scene geometry fits"
)]
fn encode_layer(
    cmds: &mut Vec<Cmd>,
    res: &mut SkiaResources,
    blobs: &Blobs,
    layer: &Layer,
    space: BlendSpace,
    engine: &'static str,
    counters: &mut Counters,
) -> Result<(), BenchError> {
    counters.layers += 1;
    // A layer declaring a space maps like a group in it: only where the
    // enclosing level stores that same space (`encode_group`).
    if let Some(declared) = layer.blend_space
        && declared != space
    {
        return Err(BenchError::Unsupported {
            engine,
            feature: Feature::BlendSpace(declared),
            api: Some(GROUP_SPACE_API),
        });
    }
    let encoded = layer.blend_space == Some(BlendSpace::SrgbEncoded);
    cmds.push(Cmd::Save);
    cmds.push(Cmd::Concat(sk_matrix(layer.transform)));
    let grouped =
        layer.clip.is_some() || layer.blend != SBlend::Normal || layer.opacity < 1.0 || encoded;
    if grouped {
        if let Some(clip) = &layer.clip {
            push_clip_shape(cmds, clip);
        }
        let mut lp = Paint::default();
        lp.set_blend_mode(blend(layer.blend));
        lp.set_alpha_f(layer.opacity.clamp(0.0, 1.0) as f32);
        let cs = encoded.then(|| space_cs(engine, space)).transpose()?;
        cmds.push(Cmd::SaveLayer(lp, cs));
    }
    // Content and children draw translated by -scroll_offset inside the
    // clip; `motion` is unsupported (not in `skia_features`).
    if layer.scroll_offset != kurbo::Vec2::ZERO {
        cmds.push(Cmd::Concat(sk_matrix(kurbo::Affine::translate((
            -layer.scroll_offset.x,
            -layer.scroll_offset.y,
        )))));
    }
    for item in &layer.items {
        match item {
            Item::Layer(l) => encode_layer(cmds, res, blobs, l, space, engine, counters)?,
            Item::Draw(d) => {
                counters.draw_commands += 1;
                encode_draw(cmds, res, blobs, d, engine)?;
            }
            Item::Group(g) => encode_group(cmds, res, blobs, g, space, engine, counters)?,
        }
    }
    if grouped {
        cmds.push(Cmd::Restore);
    }
    cmds.push(Cmd::Restore);
    Ok(())
}

/// The upstream API Skia lacks for a group whose blend space differs from
/// the level it composites onto.
const GROUP_SPACE_API: &str = "SkCanvas::restore composites a layer in the enclosing device's \
     colour space, not the layer's own";

/// Encodes a [`Group`] as a `saveLayer` created in the group's blend space
/// (`SaveLayerRec::color_space`): its members composite with each other in
/// that space, and the layer composites onto the enclosing level with the
/// group's opacity and blend.
///
/// Skia composites a restored layer in the enclosing device's space, so
/// the group composites in its declared space only where the enclosing
/// level stores that same space; a group under a level of another space
/// is unsupported. Only encoded-sRGB groups are mapped; a linear group
/// keeps reporting unsupported.
///
/// # Errors
/// [`BenchError::Unsupported`] for a linear group or one whose space
/// differs from `space`, the enclosing level's; any error encoding its
/// members.
#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia paint alpha is f32; scene opacity is f64"
)]
fn encode_group(
    cmds: &mut Vec<Cmd>,
    res: &mut SkiaResources,
    blobs: &Blobs,
    group: &Group,
    space: BlendSpace,
    engine: &'static str,
    counters: &mut Counters,
) -> Result<(), BenchError> {
    let declared = group.blend_space.unwrap_or(space);
    if declared != BlendSpace::SrgbEncoded || declared != space {
        return Err(BenchError::Unsupported {
            engine,
            feature: Feature::BlendSpace(declared),
            api: Some(GROUP_SPACE_API),
        });
    }
    let mut lp = Paint::default();
    lp.set_blend_mode(blend(group.blend));
    lp.set_alpha_f(group.opacity.clamp(0.0, 1.0) as f32);
    cmds.push(Cmd::SaveLayer(lp, Some(space_cs(engine, space)?)));
    for item in &group.items {
        match item {
            GroupItem::Draw(d) => {
                counters.draw_commands += 1;
                encode_draw(cmds, res, blobs, d, engine)?;
            }
            GroupItem::Group(g) => {
                encode_group(cmds, res, blobs, g, space, engine, counters)?;
            }
        }
    }
    cmds.push(Cmd::Restore);
    Ok(())
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia APIs take f32; scene geometry fits"
)]
fn sk_rrect(rr: kurbo::RoundedRect) -> RRect {
    let radii = rr.radii();
    RRect::new_rect_radii(
        sk_rect(rr.rect()),
        &[
            Vector::new(radii.top_left as f32, radii.top_left as f32),
            Vector::new(radii.top_right as f32, radii.top_right as f32),
            Vector::new(radii.bottom_right as f32, radii.bottom_right as f32),
            Vector::new(radii.bottom_left as f32, radii.bottom_left as f32),
        ],
    )
}

fn push_clip_shape(cmds: &mut Vec<Cmd>, shape: &SShape) {
    match shape {
        SShape::Rect(r) => cmds.push(Cmd::ClipRect(sk_rect(*r))),
        SShape::RoundedRect(rr) => cmds.push(Cmd::ClipRRect(sk_rrect(*rr))),
        _ => cmds.push(Cmd::Clip(sk_path(
            &convert::shape_path(shape),
            FillRule::NonZero,
        ))),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia APIs take f32; scene geometry fits"
)]
fn push_draw_shape(
    cmds: &mut Vec<Cmd>,
    shape: &SShape,
    rule: FillRule,
    offset: Option<[f64; 2]>,
    paint: Paint,
    allow_line: bool,
) {
    let shift = offset.map_or(kurbo::Vec2::ZERO, |[dx, dy]| kurbo::Vec2::new(dx, dy));
    match shape {
        SShape::Rect(r) => cmds.push(Cmd::DrawRect(sk_rect(*r + shift), paint)),
        SShape::RoundedRect(rr) => {
            let shifted = kurbo::RoundedRect::from_rect(rr.rect() + shift, rr.radii());
            cmds.push(Cmd::DrawRRect(sk_rrect(shifted), paint));
        }
        SShape::Circle(c) => {
            let c = *c + shift;
            let bounds = kurbo::Rect::new(
                c.center.x - c.radius,
                c.center.y - c.radius,
                c.center.x + c.radius,
                c.center.y + c.radius,
            );
            cmds.push(Cmd::DrawOval(sk_rect(bounds), paint));
        }
        SShape::Ellipse(e) if e.rotation() == 0.0 => {
            let e = *e + shift;
            let c = e.center();
            let r = e.radii();
            let bounds = kurbo::Rect::new(c.x - r.x, c.y - r.y, c.x + r.x, c.y + r.y);
            cmds.push(Cmd::DrawOval(sk_rect(bounds), paint));
        }
        SShape::Line(l) if allow_line => {
            let l = *l + shift;
            cmds.push(Cmd::DrawLine(sk_pt(l.p0), sk_pt(l.p1), paint));
        }
        _ => {
            let path = sk_path(&convert::shape_path(shape), rule);
            let path = if let Some([dx, dy]) = offset {
                path.with_offset((dx as f32, dy as f32))
            } else {
                path
            };
            cmds.push(Cmd::Draw(path, paint));
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia APIs take f32; scene geometry fits"
)]
fn encode_draw(
    cmds: &mut Vec<Cmd>,
    res: &mut SkiaResources,
    blobs: &Blobs,
    draw: &Draw,
    engine: &'static str,
) -> Result<(), BenchError> {
    match draw {
        Draw::Fill { shape, rule, paint } => {
            let paint = mk_paint(engine, res, paint, blobs)?;
            push_draw_shape(cmds, shape, *rule, None, paint, false);
        }
        Draw::Stroke {
            shape,
            stroke,
            paint,
        } => {
            let mut p = mk_paint(engine, res, paint, blobs)?;
            stroke_paint(engine, stroke, &mut p)?;
            push_draw_shape(cmds, shape, FillRule::NonZero, None, p, true);
        }
        Draw::Image {
            image,
            dst,
            sampling,
            ..
        } => {
            let img = res.image(blobs, *image)?;
            let mut p = Paint::default();
            p.set_anti_alias(true);
            cmds.push(Cmd::Image(img, sk_rect(*dst), sampling_opts(*sampling), p));
        }
        Draw::Glyphs(run) => {
            let font = res.font(engine, blobs, run)?;
            let ids: Vec<GlyphId> = run
                .glyphs
                .iter()
                .map(|g| u16::try_from(g.id))
                .collect::<Result<_, _>>()
                .map_err(|_| BenchError::Engine("skia: glyph id does not fit u16".into()))?;
            let pos = run.glyphs.iter().map(|g| Point::new(g.x, g.y)).collect();
            cmds.push(Cmd::Glyphs(
                font,
                ids,
                pos,
                mk_paint(engine, res, &run.paint, blobs)?,
            ));
        }
        Draw::Shadow {
            shape,
            blur_sigma,
            spread,
            offset,
            color,
        } => {
            if *spread != 0.0 {
                return Err(BenchError::Unsupported {
                    engine,
                    feature: Feature::Shadow,
                    api: Some("shadow spread"),
                });
            }
            let mut p = Paint::default();
            p.set_anti_alias(true);
            p.set_color4f(p3_linear4f(color), &p3_cs(engine)?);
            if *blur_sigma > 0.0 {
                if color.is_hdr() {
                    // `MaskFilter::blur` quantizes coverage through an 8-bit A8
                    // mask, which bands visibly when multiplied by HDR colours
                    // above SDR white; `image_filters::blur` blurs in the F16
                    // working format.
                    p.set_image_filter(image_filters::blur(
                        (*blur_sigma as f32, *blur_sigma as f32),
                        TileMode::Decal,
                        None,
                        image_filters::CropRect::default(),
                    ));
                } else {
                    p.set_mask_filter(MaskFilter::blur(
                        BlurStyle::Normal,
                        *blur_sigma as f32,
                        true,
                    ));
                }
            }
            push_draw_shape(cmds, shape, FillRule::NonZero, Some(*offset), p, false);
        }
    }
    Ok(())
}

fn replay_scrolled(canvas: &Canvas, cmds: &[Cmd], scroll: Option<Affine>) {
    if let Some(scroll) = scroll {
        canvas.save();
        canvas.concat(&sk_matrix(scroll));
        replay(canvas, cmds);
        canvas.restore();
    } else {
        replay(canvas, cmds);
    }
}

#[expect(clippy::cast_precision_loss, reason = "image pixel dims fit f32")]
fn replay(canvas: &Canvas, cmds: &[Cmd]) {
    for cmd in cmds {
        match cmd {
            Cmd::DrawPaint(p) => {
                canvas.draw_paint(p);
            }
            Cmd::Save => {
                canvas.save();
            }
            Cmd::Restore => {
                canvas.restore();
            }
            Cmd::Concat(m) => {
                canvas.concat(m);
            }
            Cmd::ClipRect(r) => {
                canvas.clip_rect(r, ClipOp::Intersect, true);
            }
            Cmd::ClipRRect(rr) => {
                canvas.clip_rrect(rr, ClipOp::Intersect, true);
            }
            Cmd::Clip(p) => {
                canvas.clip_path(p, ClipOp::Intersect, true);
            }
            Cmd::SaveLayer(p, None) => {
                canvas.save_layer(&SaveLayerRec::default().paint(p));
            }
            Cmd::SaveLayer(p, Some(cs)) => {
                canvas.save_layer(&SaveLayerRec::default().paint(p).color_space(cs));
            }
            Cmd::DrawRect(r, paint) => {
                canvas.draw_rect(r, paint);
            }
            Cmd::DrawRRect(rr, paint) => {
                canvas.draw_rrect(rr, paint);
            }
            Cmd::DrawOval(r, paint) => {
                canvas.draw_oval(r, paint);
            }
            Cmd::DrawLine(p0, p1, paint) => {
                canvas.draw_line(*p0, *p1, paint);
            }
            Cmd::Draw(p, paint) => {
                canvas.draw_path(p, paint);
            }
            Cmd::Image(img, dst, sam, paint) => {
                let src = Rect::from_xywh(0.0, 0.0, img.width() as f32, img.height() as f32);
                canvas.draw_image_rect_with_sampling_options(
                    img,
                    Some((&src, SrcRectConstraint::Fast)),
                    dst,
                    *sam,
                    paint,
                );
            }
            Cmd::Glyphs(font, ids, pos, paint) => {
                canvas.draw_glyphs_at(
                    ids.as_slice(),
                    pos.as_slice(),
                    Point::new(0.0, 0.0),
                    font,
                    paint,
                );
            }
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia APIs take f32; scene geometry fits"
)]
fn mk_paint(
    engine: &'static str,
    res: &mut SkiaResources,
    paint: &SPaint,
    blobs: &Blobs,
) -> Result<Paint, BenchError> {
    let mut p = Paint::default();
    p.set_anti_alias(true);
    let p3 = p3_cs(engine)?;
    match paint {
        SPaint::Transformed { .. } => {
            return Err(BenchError::Unsupported {
                engine,
                feature: Feature::PaintTransform,
                api: Some("independent paint transform adapter"),
            });
        }
        SPaint::Solid(c) => {
            p.set_color4f(p3_linear4f(c), &p3);
        }
        SPaint::Linear(g) => {
            let (colors, pos, tm, interp) =
                grad_parts(engine, &g.stops, g.extend, g.interpolation)?;
            let grad = Gradient::new(GradColors::new(&colors, Some(&pos), tm, p3), interp);
            p.set_shader(grad_shaders::linear_gradient(
                (sk_pt(g.start), sk_pt(g.end)),
                &grad,
                None,
            ));
        }
        SPaint::Radial(g) => {
            let (colors, pos, tm, interp) =
                grad_parts(engine, &g.stops, g.extend, g.interpolation)?;
            let grad = Gradient::new(GradColors::new(&colors, Some(&pos), tm, p3), interp);
            p.set_shader(grad_shaders::two_point_conical_gradient(
                (sk_pt(g.center0), g.r0 as f32),
                (sk_pt(g.center1), g.r1 as f32),
                &grad,
                None,
            ));
        }
        SPaint::Sweep(g) => {
            let (colors, pos, tm, interp) =
                grad_parts(engine, &g.stops, g.extend, g.interpolation)?;
            let grad = Gradient::new(GradColors::new(&colors, Some(&pos), tm, p3), interp);
            p.set_shader(grad_shaders::sweep_gradient(
                sk_pt(g.center),
                (
                    (g.start_angle as f32).to_degrees(),
                    (g.end_angle as f32).to_degrees(),
                ),
                &grad,
                None,
            ));
        }
        SPaint::Mesh(_) => {
            return Err(BenchError::Unsupported {
                engine,
                feature: Feature::MeshGradient,
                api: Some("bilinear mesh paint"),
            });
        }
        SPaint::Shader(_) => return Err(convert::shader_paint_unsupported(engine)),
        SPaint::Image(ip) => {
            let img = res.image(blobs, ip.image)?;
            let tm = (tile(ip.extend_x), tile(ip.extend_y));
            let m = sk_matrix(ip.transform);
            p.set_shader(img.to_shader(Some(tm), sampling_opts(ip.sampling), &m));
        }
    }
    Ok(p)
}

/// Maps a scene interpolation space onto Skia's gradient interpolation
/// colour spaces; `linear-p3` has no value and is reported unsupported.
const fn interpolation_space(
    engine: &'static str,
    space: cherenkov_scene::ColorSpace,
) -> Result<grad_interpolation::ColorSpace, BenchError> {
    use cherenkov_scene::ColorSpace as S;
    Ok(match space {
        S::Srgb => grad_interpolation::ColorSpace::SRGB,
        S::LinearSrgb => grad_interpolation::ColorSpace::SRGBLinear,
        S::DisplayP3 => grad_interpolation::ColorSpace::DisplayP3,
        S::Rec2020 => grad_interpolation::ColorSpace::Rec2020,
        S::LinearP3 => {
            return Err(BenchError::Unsupported {
                engine,
                feature: Feature::InterpolationSpace(space),
                api: skia_missing_api(&Feature::InterpolationSpace(space)),
            });
        }
    })
}

/// Converts scene gradient stops to owned Skia inputs. Stop colours are
/// expressed in the surface's linear-P3 space; Skia interpolates between
/// them in the declared interpolation space.
fn grad_parts(
    engine: &'static str,
    stops: &[cherenkov_scene::GradientStop],
    extend: Extend,
    interpolation: cherenkov_scene::ColorSpace,
) -> Result<(Vec<Color4f>, Vec<f32>, TileMode, Interpolation), BenchError> {
    if stops.is_empty() {
        return Err(BenchError::Engine(format!(
            "{engine}: gradient with no stops"
        )));
    }
    let colors: Vec<Color4f> = stops.iter().map(|s| p3_linear4f(&s.color)).collect();
    let pos: Vec<f32> = stops.iter().map(|s| s.offset).collect();
    let interp = Interpolation {
        color_space: interpolation_space(engine, interpolation)?,
        ..Interpolation::default()
    };
    Ok((colors, pos, tile(extend), interp))
}

/// Maps the scene colour to straight `Color4f` in linear P3 — the surface's
/// own colour space, so values pass through unclamped and HDR/wide-gamut
/// content survives (unlike the old rgba8 sRGB route which clamped).
#[expect(clippy::many_single_char_names, reason = "r/g/b/a channel names")]
#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia Color4f takes f32; linear sRGB values fit"
)]
fn p3_linear4f(c: &cherenkov_scene::Color) -> Color4f {
    let [r, g, b, a] = oc::to_working(c);
    let a = a.clamp(0.0, 1.0);
    let [r, g, b] = if a > 0.0 {
        [r / a, g / a, b / a]
    } else {
        [0.0; 3]
    };
    Color4f::new(r as f32, g as f32, b as f32, a as f32)
}

/// Inverts one avar1 segment map. `axis_value_maps` maps pre-avar
/// normalized coordinates (`from_coordinate`) to post-avar ones
/// (`to_coordinate`); it is piecewise linear and non-decreasing, so the
/// piecewise inverse is defined except on degenerate (zero-length)
/// segments.
fn avar_invert(maps: &[AxisValueMap], post: f64) -> f64 {
    let from = |m: &AxisValueMap| m.from_coordinate().to_f64();
    let to = |m: &AxisValueMap| m.to_coordinate().to_f64();
    if maps.len() < 2 {
        return maps.first().map_or(post, |m| post - to(m) + from(m));
    }
    if post <= to(&maps[0]) {
        return from(&maps[0]);
    }
    for w in maps.windows(2) {
        let (t0, t1) = (to(&w[0]), to(&w[1]));
        if post <= t1 {
            let f = if t1 > t0 {
                (post - t0) / (t1 - t0)
            } else {
                0.0
            };
            return from(&w[0]).mul_add(1.0 - f, from(&w[1]) * f);
        }
    }
    from(maps.last().expect("len >= 2"))
}

/// Converts the scene's post-avar normalized variation coordinates to the
/// design (user) coordinates `set_variation_design_position` expects:
/// invert the font's avar1 per-axis segment map, then unnormalize through
/// the fvar axis ranges. `avar` version 2 adds var-store warps that cannot
/// be inverted pointwise — for those fonts only the segment maps are
/// inverted, an approximation recorded in the adapter's notes.
#[expect(
    clippy::cast_possible_truncation,
    reason = "fvar design values fit f32"
)]
fn design_coords(
    engine: &'static str,
    bytes: &[u8],
    font_index: u32,
    coords: &[cherenkov_scene::NormalizedCoord],
) -> Result<Vec<variation_position::Coordinate>, BenchError> {
    let font = skrifa::FontRef::from_index(bytes, font_index)
        .map_err(|e| BenchError::Engine(format!("{engine}: font not parsed: {e}")))?;
    let axes = skrifa::MetadataProvider::axes(&font);
    let avar = font.avar().ok().filter(|a| a.version().major == 1);
    // The iterator yields one entry per axis in order; collect the
    // Results so element `i` always addresses axis `i` — skipping a
    // failed map would misalign the indices — and propagate a failed
    // map instead of falling back to a linear warp.
    let seg_maps: Vec<read_fonts::tables::avar::SegmentMaps<'_>> = match avar {
        Some(a) => a
            .axis_segment_maps()
            .iter()
            .collect::<Result<_, _>>()
            .map_err(|e| BenchError::Engine(format!("{engine}: avar segment map failed: {e}")))?,
        None => Vec::new(),
    };
    coords
        .iter()
        .map(|c| {
            let tag = tag4(engine, &c.tag)?;
            let font_axis = axes.get_by_tag(skrifa::Tag::from_u32(tag)).ok_or_else(|| {
                BenchError::Engine(format!("{engine}: font has no {:?} variation axis", c.tag))
            })?;
            let n = f64::from(c.value);
            let pre = seg_maps
                .get(font_axis.index())
                .map_or(n, |m| avar_invert(m.axis_value_maps(), n));
            let (min, def, max) = (
                f64::from(font_axis.min_value()),
                f64::from(font_axis.default_value()),
                f64::from(font_axis.max_value()),
            );
            let design = if pre >= 0.0 {
                pre.mul_add(max - def, def)
            } else {
                pre.mul_add(def - min, def)
            };
            Ok(variation_position::Coordinate {
                axis: FourByteTag::from(tag),
                value: design as f32,
            })
        })
        .collect()
}

fn tag4(engine: &'static str, tag: &str) -> Result<u32, BenchError> {
    let b = tag.as_bytes();
    if b.len() != 4 {
        return Err(BenchError::Engine(format!(
            "{engine}: bad axis tag {tag:?}"
        )));
    }
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia APIs take f32; stroke geometry fits"
)]
fn stroke_paint(
    engine: &'static str,
    style: &StrokeStyle,
    p: &mut Paint,
) -> Result<(), BenchError> {
    p.set_style(Style::Stroke);
    p.set_stroke_width(style.width as f32);
    p.set_stroke_miter(style.miter_limit as f32);
    p.set_stroke_join(match style.join {
        kurbo::Join::Miter => Join::Miter,
        kurbo::Join::Round => Join::Round,
        kurbo::Join::Bevel => Join::Bevel,
    });
    if style.start_cap != style.end_cap {
        return Err(BenchError::Unsupported {
            engine,
            feature: Feature::Stroke,
            api: Some("SkPaint::setStrokeCap sets a single cap for both ends of a stroke"),
        });
    }
    p.set_stroke_cap(match style.start_cap {
        kurbo::Cap::Butt => Cap::Butt,
        kurbo::Cap::Round => Cap::Round,
        kurbo::Cap::Square => Cap::Square,
    });
    if !style.dash_pattern.is_empty() {
        let intervals: Vec<f32> = style.dash_pattern.iter().map(|v| *v as f32).collect();
        p.set_path_effect(PathEffect::dash(&intervals, style.dash_offset as f32));
    }
    Ok(())
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Skia paths take f32; scene geometry fits"
)]
fn sk_path(bez: &BezPath, rule: FillRule) -> Path {
    let mut b = PathBuilder::new_with_fill_type(match rule {
        FillRule::NonZero => PathFillType::Winding,
        FillRule::EvenOdd => PathFillType::EvenOdd,
    });
    for el in bez.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                b.move_to((p.x as f32, p.y as f32));
            }
            PathEl::LineTo(p) => {
                b.line_to((p.x as f32, p.y as f32));
            }
            PathEl::QuadTo(p1, p2) => {
                b.quad_to((p1.x as f32, p1.y as f32), (p2.x as f32, p2.y as f32));
            }
            PathEl::CurveTo(p1, p2, p3) => {
                b.cubic_to(
                    (p1.x as f32, p1.y as f32),
                    (p2.x as f32, p2.y as f32),
                    (p3.x as f32, p3.y as f32),
                );
            }
            PathEl::ClosePath => {
                b.close();
            }
        }
    }
    b.detach()
}

fn sk_image(w: u32, h: u32, rgba: &[u8]) -> Image {
    let info = ImageInfo::new(
        (
            i32::try_from(w).expect("image dims fit i32"),
            i32::try_from(h).expect("image dims fit i32"),
        ),
        ColorType::RGBA8888,
        AlphaType::Unpremul,
        ColorSpace::new_srgb(),
    );
    skia_safe::images::raster_from_data(&info, Data::new_copy(rgba), w as usize * 4)
        .expect("skia raster image")
}

#[expect(clippy::cast_possible_truncation, reason = "Skia matrices take f32")]
#[allow(clippy::many_single_char_names)] // matrix coefficient names
fn sk_matrix(t: Affine) -> Matrix {
    let [a, b, c, d, e, f] = t.as_coeffs();
    Matrix::new_all(
        a as f32, c as f32, e as f32, b as f32, d as f32, f as f32, 0.0, 0.0, 1.0,
    )
}

#[expect(clippy::cast_possible_truncation, reason = "Skia points take f32")]
const fn sk_pt(p: kurbo::Point) -> Point {
    Point::new(p.x as f32, p.y as f32)
}

#[expect(clippy::cast_possible_truncation, reason = "Skia rects take f32")]
fn sk_rect(r: kurbo::Rect) -> Rect {
    Rect::from_ltrb(r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32)
}

const fn tile(e: Extend) -> TileMode {
    match e {
        Extend::Pad => TileMode::Clamp,
        Extend::Repeat => TileMode::Repeat,
        Extend::Reflect => TileMode::Mirror,
        Extend::None => TileMode::Decal,
    }
}

fn sampling_opts(s: SSampling) -> SamplingOptions {
    match s {
        SSampling::Nearest => SamplingOptions::new(FilterMode::Nearest, MipmapMode::None),
        SSampling::Bilinear => SamplingOptions::new(FilterMode::Linear, MipmapMode::None),
    }
}

const fn blend(m: SBlend) -> skia_safe::BlendMode {
    use skia_safe::BlendMode as B;
    match m {
        SBlend::Normal => B::SrcOver,
        SBlend::Multiply => B::Multiply,
        SBlend::Screen => B::Screen,
        SBlend::Overlay => B::Overlay,
        SBlend::Darken => B::Darken,
        SBlend::Lighten => B::Lighten,
        SBlend::ColorDodge => B::ColorDodge,
        SBlend::ColorBurn => B::ColorBurn,
        SBlend::HardLight => B::HardLight,
        SBlend::SoftLight => B::SoftLight,
        SBlend::Difference => B::Difference,
        SBlend::Exclusion => B::Exclusion,
        SBlend::Hue => B::Hue,
        SBlend::Saturation => B::Saturation,
        SBlend::Color => B::Color,
        SBlend::Luminosity => B::Luminosity,
        // Skia's non-Mix modes cover the COLRv1 compositing operators.
        SBlend::Clear => B::Clear,
        SBlend::Src => B::Src,
        SBlend::Dst => B::Dst,
        SBlend::DestOver => B::DstOver,
        SBlend::SrcIn => B::SrcIn,
        SBlend::DestIn => B::DstIn,
        SBlend::SrcOut => B::SrcOut,
        SBlend::DestOut => B::DstOut,
        SBlend::SrcAtop => B::SrcATop,
        SBlend::DestAtop => B::DstATop,
        SBlend::Xor => B::Xor,
        SBlend::PlusLighter => B::Plus,
    }
}

/// Reads the surface as premultiplied `f16` linear-P3 pixels and decodes
/// to the suite `f32` working image — HDR values survive the round trip.
fn read_surface(
    surface: &mut Surface,
    engine: &'static str,
    w: u32,
    h: u32,
) -> Result<F32Image, BenchError> {
    let info = ImageInfo::new(
        (
            i32::try_from(w).expect("surface dims fit i32"),
            i32::try_from(h).expect("surface dims fit i32"),
        ),
        ColorType::RGBAF16,
        AlphaType::Premul,
        p3_cs(engine)?,
    );
    let mut buf = vec![0u8; w as usize * h as usize * 8];
    if !surface.read_pixels(&info, &mut buf, w as usize * 8, (0, 0)) {
        return Err(BenchError::Gpu("skia read_pixels failed".into()));
    }
    let pixels = buf
        .as_chunks::<8>()
        .0
        .iter()
        .map(|q| {
            [
                convert::f16_to_f32(u16::from_le_bytes([q[0], q[1]])),
                convert::f16_to_f32(u16::from_le_bytes([q[2], q[3]])),
                convert::f16_to_f32(u16::from_le_bytes([q[4], q[5]])),
                convert::f16_to_f32(u16::from_le_bytes([q[6], q[7]])),
            ]
        })
        .collect();
    Ok(F32Image {
        width: w,
        height: h,
        pixels,
    })
}

fn blob(blobs: &Blobs, hash: ResourceHash) -> Result<&Vec<u8>, BenchError> {
    blobs
        .get(&hash)
        .ok_or_else(|| cherenkov_scene::SceneError::MissingResource(hash).into())
}

/// `skia-cpu`: Ganesh/raster CPU surface adapter.
pub struct SkiaCpu {
    info: EngineInfo,
    /// Prepared scene state: the surface and the resolved `Cmd` list.
    prepared: Option<SkiaPrepared>,
    size: (u32, u32),
    counters: Counters,
    /// When the last submit began, by which the raster work had ended.
    completed: crate::ObservedCompletion,
}

impl std::fmt::Debug for SkiaCpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkiaCpu")
            .field("info", &self.info)
            .field("size", &self.size)
            .field("counters", &self.counters)
            .finish_non_exhaustive()
    }
}

/// The pre-resolved scene state `prepare` builds once per scene: the
/// render-target surface an app would reuse, plus the `Cmd` list holding
/// Skia-native resources (fonts, images, shaders) resolved once.
struct SkiaPrepared {
    surface: Surface,
    cmds: Vec<Cmd>,
}

impl SkiaCpu {
    /// Adapter key.
    pub const NAME: &'static str = "skia-cpu";

    /// Creates the adapter.
    #[must_use]
    pub fn new() -> Self {
        Self {
            info: EngineInfo {
                name: Self::NAME,
                engine_crate: "skia-safe",
                crate_version: env!("DEP_SKIA_SAFE_VERSION"),
                source_rev: option_env!("DEP_SKIA_SAFE_SOURCE_REV").map(String::from),
                output_format:
                    "RGBAF16 premultiplied raster surface (linear Display P3, CICP 12/8; \
                     encoded sRGB for a scene whose root composites encoded)"
                        .into(),
                precision: "Skia blends in f32 premultiplied; output is f16 (≈11-bit mantissa)",
                route: "cpu-raster",
                color_note: "scene colours converted working-space→linear-P3 f32 unclamped; \
                             readback f16→f32",
                encode_scope: "replays pre-resolved `Canvas` draw calls — on a raster surface \
                               the calls rasterize as they record",
            },
            prepared: None,
            size: (0, 0),
            counters: Counters::default(),
            completed: crate::ObservedCompletion::default(),
        }
    }
}

impl Default for SkiaCpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine for SkiaCpu {
    fn info(&self) -> &EngineInfo {
        &self.info
    }

    fn gpu_timing_unavailable(&self) -> Option<&'static str> {
        Some(crate::CPU_RASTERIZER)
    }

    fn supported(&self) -> BTreeSet<Feature> {
        skia_features().into_iter().collect()
    }

    fn prepare(&mut self, input: &EncodeInput<'_>) -> Result<(), BenchError> {
        convert::check_features(Self::NAME, input.scene, &skia_features(), skia_missing_api)?;
        self.counters = Counters::default();
        let (w, h) = (input.scene.width, input.scene.height);
        let info = ImageInfo::new(
            (
                i32::try_from(w).expect("surface dims fit i32"),
                i32::try_from(h).expect("surface dims fit i32"),
            ),
            ColorType::RGBAF16,
            AlphaType::Premul,
            surface_cs(Self::NAME, input.scene)?,
        );
        let surface = surfaces::raster(&info, None, None)
            .ok_or_else(|| BenchError::Gpu("skia raster surface".into()))?;
        self.size = (w, h);
        self.prepared = Some(SkiaPrepared {
            surface,
            cmds: build_cmds(input.scene, input.blobs, Self::NAME, &mut self.counters)?,
        });
        Ok(())
    }

    fn encode(&mut self, input: &EncodeInput<'_>) -> Result<(), BenchError> {
        let prepared = self
            .prepared
            .as_mut()
            .ok_or_else(|| BenchError::Engine("skia-cpu: encode before prepare".into()))?;
        replay_scrolled(
            prepared.surface.canvas(),
            &prepared.cmds,
            input.frame_transform(),
        );
        Ok(())
    }

    fn submit(&mut self, _frame: u64, readback: bool) -> Result<Submit, BenchError> {
        let render_at = Instant::now();
        let prepared = self
            .prepared
            .as_mut()
            .ok_or_else(|| BenchError::Engine("skia-cpu: submit before prepare".into()))?;
        // Rasterization happened inside `encode`'s canvas calls on the
        // raster surface; the submit itself only snapshots and reads.
        self.completed.record(render_at);
        let render_seconds = render_at.elapsed().as_secs_f64();
        let readback_at = Instant::now();
        let image = if readback {
            Some(read_surface(
                &mut prepared.surface,
                Self::NAME,
                self.size.0,
                self.size.1,
            )?)
        } else {
            None
        };
        Ok(Submit {
            image,
            gpu: Vec::new(),
            phases: Vec::new(),
            composition: None,
            gpu_wait_seconds: 0.0,
            render_seconds: Some(render_seconds),
            readback_seconds: readback.then(|| readback_at.elapsed().as_secs_f64()),
        })
    }

    fn completion_signal(&self) -> crate::CompletionSignal {
        crate::CompletionSignal::Measured(
            "the host instant submit began: raster canvas calls run synchronously in encode, so the \
             frame's raster work has ended by then",
        )
    }

    fn completion(&mut self) -> Result<Option<crate::Completion>, BenchError> {
        self.completed.take(Self::NAME)
    }

    fn wait_idle(&mut self) -> Result<(), BenchError> {
        // Raster canvas commands are synchronous.
        Ok(())
    }

    fn counters(&self) -> Counters {
        self.counters.clone()
    }

    fn device(&self) -> DeviceInfo {
        DeviceInfo {
            adapter: Some("Skia raster surface".into()),
            backend: Some("cpu".into()),
            cpu: crate::cpu_model(),
            thermal_celsius: crate::thermal_celsius(),
            ..DeviceInfo::default()
        }
    }

    fn memory(&self) -> AdapterMemory {
        AdapterMemory {
            engine: Reading::unavailable("Skia raster does not expose engine memory"),
            wgpu_allocator: Reading::unavailable("Skia raster has no wgpu allocator"),
            skia_budgeted: Reading::unavailable("Skia raster has no budgeted GPU resources"),
            vk_memory_budget: Reading::unavailable("Skia raster has no Vulkan device"),
            metal_allocated_bytes: Reading::unavailable("Skia raster has no Metal device"),
        }
    }
}

/// `skia-vulkan`: Ganesh Vulkan adapter (Linux and Android only).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub struct SkiaVk {
    info: EngineInfo,
    dctx: skia_safe::gpu::DirectContext,
    _bctx: skia_safe::gpu::vk::BackendContext<'static>,
    vk_instance: &'static ash::Instance,
    vk_physical_device: ash::vk::PhysicalDevice,
    /// The semaphores each frame's completion goes through; `None` when
    /// the driver cannot export a semaphore as a sync file, and the
    /// adapter then reports no completion.
    completion: Option<CompletionSemaphores>,
    /// Prepared scene state: the Ganesh surface and resolved `Cmd` list.
    prepared: Option<SkiaPrepared>,
    size: (u32, u32),
    counters: Counters,
    device_name: String,
}

/// The adapter fields Vulkan and Skia handle types do not format.
#[cfg(any(target_os = "linux", target_os = "android"))]
impl std::fmt::Debug for SkiaVk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkiaVk")
            .field("info", &self.info)
            .field("size", &self.size)
            .field("counters", &self.counters)
            .field("device_name", &self.device_name)
            .finish_non_exhaustive()
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl SkiaVk {
    /// Adapter key.
    pub const NAME: &'static str = "skia-vulkan";

    /// Creates the adapter, initializing a headless Vulkan device and a
    /// Ganesh [`DirectContext`][skia_safe::gpu::DirectContext].
    ///
    /// The `ash` entry/instance/device and the Skia get-proc resolver are
    /// leaked to `'static` so the [`BackendContext`]'s borrowed `GetProc`
    /// never dangles; the adapter lives for the whole process.
    ///
    /// # Errors
    /// [`BenchError::Gpu`] on any Vulkan or Skia failure.
    ///
    /// # Panics
    /// On internal setup invariants asserted with `expect`.
    pub fn new() -> Result<Self, BenchError> {
        use ash::vk::{self, Handle};
        use std::ffi::CStr;

        fn gerr(e: impl std::fmt::Display) -> BenchError {
            BenchError::Gpu(format!("vulkan: {e}"))
        }

        // SAFETY: loads the platform Vulkan loader; a missing driver is
        // reported as an error, never an invalid entry.
        let entry: &'static ash::Entry =
            Box::leak(Box::new(unsafe { ash::Entry::load() }.map_err(gerr)?));
        // SAFETY: `entry` is the live loader obtained above.
        let api = unsafe { entry.try_enumerate_instance_version() }
            .map_err(gerr)?
            .unwrap_or(vk::API_VERSION_1_1);
        let app_info = vk::ApplicationInfo::default().api_version(api);
        let instance_ci = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: entry is a live loader; the instance is leaked and outlives
        // every user of it.
        let instance: &'static ash::Instance = Box::leak(Box::new(
            unsafe { entry.create_instance(&instance_ci, None) }.map_err(gerr)?,
        ));
        // SAFETY: `instance` is the live instance leaked above.
        let pds = unsafe { instance.enumerate_physical_devices() }.map_err(gerr)?;
        let pd = *pds.first().ok_or_else(|| gerr("no physical device"))?;
        // SAFETY: `instance` and `pd` are the live handles from above.
        let qpos = unsafe { instance.get_physical_device_queue_family_properties(pd) }
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or_else(|| gerr("no graphics queue"))?;
        let qfam = u32::try_from(qpos).expect("queue family index fits u32");
        let prios = [1.0f32];
        let qcis = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qfam)
            .queue_priorities(&prios)];
        let sync_fd = sync_fd_exportable(instance, pd, api)?;
        let extensions = [ash::khr::external_semaphore_fd::NAME.as_ptr()];
        let enabled: &[*const std::ffi::c_char] = if sync_fd { &extensions } else { &[] };
        let dci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&qcis)
            .enabled_extension_names(enabled);
        // SAFETY: `pd`/`qfam` are valid; the device is leaked and outlives
        // every user of it.
        let device: &'static ash::Device = Box::leak(Box::new(
            unsafe { instance.create_device(pd, &dci, None) }.map_err(gerr)?,
        ));
        // SAFETY: queue 0 of the graphics family the device was created for.
        let queue = unsafe { device.get_device_queue(qfam, 0) };
        // SAFETY: `instance` and `pd` are the live handles from above.
        let props = unsafe { instance.get_physical_device_properties(pd) };
        // SAFETY: `device_name` is the fixed NUL-terminated array Vulkan
        // guarantees inside `props`, which outlives the borrow.
        let device_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        let resolver: &'static _ = Box::leak(Box::new(move |of: skia_safe::gpu::vk::GetProcOf| {
            // SAFETY: `inst`/`dev` are raw handles Skia derived from the
            // leaked `BackendContext` handles; a lookup miss maps to a
            // null function pointer, never a bad one.
            unsafe {
                match of {
                    skia_safe::gpu::vk::GetProcOf::Instance(inst, name) => entry
                        .get_instance_proc_addr(vk::Instance::from_raw(inst as u64), name)
                        .map_or(std::ptr::null(), |fp| fp as *const _),
                    skia_safe::gpu::vk::GetProcOf::Device(dev, name) => instance
                        .get_device_proc_addr(vk::Device::from_raw(dev as u64), name)
                        .map_or(std::ptr::null(), |fp| fp as *const _),
                }
            }
        }));

        // SAFETY: instance/device/queue and `resolver` are leaked `'static`,
        // satisfying BackendContext's "handles must outlive it" contract.
        let bctx = unsafe {
            skia_safe::gpu::vk::BackendContext::new_builder(
                instance.handle().as_raw() as skia_safe::gpu::vk::Instance,
                pd.as_raw() as skia_safe::gpu::vk::PhysicalDevice,
                device.handle().as_raw() as skia_safe::gpu::vk::Device,
                (queue.as_raw() as skia_safe::gpu::vk::Queue, qfam as usize),
                resolver,
                None,
            )
            .build()
        };
        let dctx = skia_safe::gpu::ganesh::vk::direct_contexts::make_vulkan(&bctx, None)
            .ok_or_else(|| gerr("skia make_vulkan returned None"))?;
        Ok(Self {
            info: EngineInfo {
                name: Self::NAME,
                engine_crate: "skia-safe",
                crate_version: env!("DEP_SKIA_SAFE_VERSION"),
                source_rev: option_env!("DEP_SKIA_SAFE_SOURCE_REV").map(String::from),
                output_format:
                    "Ganesh Vulkan render target, RGBAF16 premultiplied (linear Display P3; \
                     encoded sRGB for a scene whose root composites encoded)"
                        .into(),
                precision: "Skia blends in f32 premultiplied; output is f16 (≈11-bit mantissa)",
                route: "vulkan",
                color_note: "scene colours converted working-space→linear-P3 f32 unclamped; \
                             readback f16→f32",
                encode_scope: "replays pre-resolved `Canvas` draw calls — Ganesh records them \
                               into the deferred display list `submit` flushes",
            },
            dctx,
            _bctx: bctx,
            vk_instance: instance,
            vk_physical_device: pd,
            completion: sync_fd.then(|| CompletionSemaphores::new(instance, device)),
            prepared: None,
            size: (0, 0),
            counters: Counters::default(),
            device_name,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Engine for SkiaVk {
    fn info(&self) -> &EngineInfo {
        &self.info
    }

    fn gpu_timing_unavailable(&self) -> Option<&'static str> {
        Some("This Skia Ganesh Vulkan version does not implement GPU timing statistics")
    }

    fn completion_signal(&self) -> crate::CompletionSignal {
        if self.completion.is_some() {
            crate::CompletionSignal::Measured(
                "the kernel's signal timestamp (CLOCK_MONOTONIC) of the sync file exported from a \
                 binary semaphore Ganesh signals once the frame's flush has executed \
                 (FlushInfo::set_signal_semaphores): the driver's own fence time, read after the run \
                 drains. The semaphore is created and exported outside the timed submit, which only \
                 attaches it to the flush. A sync file exported already signaled carries no time; \
                 that frame's instant is then the export's return, an upper bound",
            )
        } else {
            crate::CompletionSignal::Unavailable(
                "this Vulkan driver cannot export a semaphore as a sync file \
                 (VK_KHR_external_semaphore_fd, SYNC_FD), the only host-observable form of the binary \
                 semaphore Ganesh signals",
            )
        }
    }

    fn finish_gpu(&mut self) -> Result<Vec<crate::GpuSample>, BenchError> {
        self.wait_idle()?;
        Ok(Vec::new())
    }

    fn wait_idle(&mut self) -> Result<(), BenchError> {
        if !self.dctx.submit(skia_safe::gpu::SyncCpu::Yes) {
            return Err(BenchError::Gpu("Skia Vulkan GPU completion failed".into()));
        }
        Ok(())
    }

    fn supported(&self) -> BTreeSet<Feature> {
        skia_features().into_iter().collect()
    }

    fn prepare(&mut self, input: &EncodeInput<'_>) -> Result<(), BenchError> {
        convert::check_features(Self::NAME, input.scene, &skia_features(), skia_missing_api)?;
        self.counters = Counters::default();
        let (w, h) = (input.scene.width, input.scene.height);
        let info = ImageInfo::new(
            (
                i32::try_from(w).expect("surface dims fit i32"),
                i32::try_from(h).expect("surface dims fit i32"),
            ),
            ColorType::RGBAF16,
            AlphaType::Premul,
            surface_cs(Self::NAME, input.scene)?,
        );
        let surface = skia_safe::gpu::ganesh::surface_ganesh::render_target(
            &mut self.dctx,
            skia_safe::gpu::Budgeted::Yes,
            &info,
            None,
            skia_safe::gpu::SurfaceOrigin::TopLeft,
            None,
            false,
            false,
        )
        .ok_or_else(|| BenchError::Gpu("skia vulkan render target".into()))?;
        self.size = (w, h);
        self.prepared = Some(SkiaPrepared {
            surface,
            cmds: build_cmds(input.scene, input.blobs, Self::NAME, &mut self.counters)?,
        });
        if let Some(semaphores) = &mut self.completion {
            // The first frame's semaphore, created outside the timed loop;
            // each completion step creates the next frame's.
            semaphores.prepare()?;
        }
        Ok(())
    }

    fn encode(&mut self, input: &EncodeInput<'_>) -> Result<(), BenchError> {
        let prepared = self
            .prepared
            .as_mut()
            .ok_or_else(|| BenchError::Engine("skia-vulkan: encode before prepare".into()))?;
        replay_scrolled(
            prepared.surface.canvas(),
            &prepared.cmds,
            input.frame_transform(),
        );
        Ok(())
    }

    fn submit(&mut self, _frame: u64, readback: bool) -> Result<Submit, BenchError> {
        if self.prepared.is_none() {
            return Err(BenchError::Engine(
                "skia-vulkan: submit before prepare".into(),
            ));
        }
        let render_at = Instant::now();
        if let Some(semaphores) = &mut self.completion {
            semaphores.flush_signaling(&mut self.dctx)?;
        } else {
            self.dctx.flush(None);
            if !self.dctx.submit(skia_safe::gpu::SyncCpu::No) {
                return Err(BenchError::Gpu("Skia Vulkan submission failed".into()));
            }
        }
        let render_seconds = render_at.elapsed().as_secs_f64();
        let readback_at = Instant::now();
        let image = if readback {
            Some(read_surface(
                &mut self.prepared.as_mut().expect("checked").surface,
                Self::NAME,
                self.size.0,
                self.size.1,
            )?)
        } else {
            None
        };
        Ok(Submit {
            image,
            gpu: Vec::new(),
            phases: Vec::new(),
            composition: None,
            gpu_wait_seconds: 0.0,
            render_seconds: Some(render_seconds),
            readback_seconds: readback.then(|| readback_at.elapsed().as_secs_f64()),
        })
    }

    fn completion(&mut self) -> Result<Option<crate::Completion>, BenchError> {
        self.completion
            .as_mut()
            .map(CompletionSemaphores::export_submitted)
            .transpose()
    }

    fn counters(&self) -> Counters {
        self.counters.clone()
    }

    fn device(&self) -> DeviceInfo {
        DeviceInfo {
            adapter: Some(self.device_name.clone()),
            backend: Some("vulkan".into()),
            cpu: crate::cpu_model(),
            thermal_celsius: crate::thermal_celsius(),
            ..DeviceInfo::default()
        }
    }

    fn memory(&self) -> AdapterMemory {
        AdapterMemory {
            engine: Reading::unavailable("Skia Ganesh does not expose engine memory"),
            wgpu_allocator: Reading::unavailable("Skia Vulkan does not use the wgpu allocator"),
            skia_budgeted: skia_budget("ganesh", self.dctx.resource_cache_usage().resource_bytes),
            vk_memory_budget: ash_vk_memory_budget(
                self.vk_instance,
                self.vk_physical_device,
                &self.device_name,
            ),
            metal_allocated_bytes: Reading::unavailable("Skia Vulkan uses Vulkan, not Metal"),
        }
    }
}

/// Whether `pd` can export a binary semaphore as a sync file, which needs
/// Vulkan 1.1 on both sides and `VK_KHR_external_semaphore_fd`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn sync_fd_exportable(
    instance: &ash::Instance,
    pd: ash::vk::PhysicalDevice,
    api: u32,
) -> Result<bool, BenchError> {
    use ash::vk;
    // SAFETY: `instance` and `pd` are live handles.
    let props = unsafe { instance.get_physical_device_properties(pd) };
    if api < vk::API_VERSION_1_1 || props.api_version < vk::API_VERSION_1_1 {
        return Ok(false);
    }
    // SAFETY: `instance` and `pd` are live handles.
    let extensions = unsafe { instance.enumerate_device_extension_properties(pd) }
        .map_err(|e| BenchError::Gpu(format!("vulkan: device extensions: {e}")))?;
    if !extensions
        .iter()
        .any(|e| e.extension_name_as_c_str() == Ok(ash::khr::external_semaphore_fd::NAME))
    {
        return Ok(false);
    }
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    let mut external = vk::ExternalSemaphoreProperties::default();
    // SAFETY: the instance and the device are Vulkan 1.1, checked above.
    unsafe { instance.get_physical_device_external_semaphore_properties(pd, &info, &mut external) };
    Ok(external
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE))
}

/// The binary semaphores the Skia Vulkan completion signal goes through.
///
/// Only attaching a semaphore to Ganesh's flush happens inside the timed
/// submit ([`Self::flush_signaling`]). Creating it ([`Self::prepare`] for
/// the first frame, [`Self::export_submitted`] for each next one) and
/// exporting it as a sync file ([`Self::export_submitted`]) run in the
/// frame loop's completion step, after the frame's timed intervals.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct CompletionSemaphores {
    device: &'static ash::Device,
    export: ash::khr::external_semaphore_fd::Device,
    /// The semaphore the next submit's flush signals, with Skia's handle
    /// for it.
    next: Option<(ash::vk::Semaphore, skia_safe::gpu::BackendSemaphore)>,
    /// The semaphore the last submit's flush signals, awaiting export.
    /// `Some` only while `next` is `None`.
    submitted: Option<ash::vk::Semaphore>,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl CompletionSemaphores {
    fn new(instance: &ash::Instance, device: &'static ash::Device) -> Self {
        Self {
            device,
            export: ash::khr::external_semaphore_fd::Device::new(instance, device),
            next: None,
            submitted: None,
        }
    }

    fn error(e: impl std::fmt::Display) -> BenchError {
        BenchError::Gpu(format!("skia-vulkan completion: {e}"))
    }

    /// Readies the first frame's semaphore. A frame submitted without a
    /// completion step (a single readback render) is drained first and its
    /// semaphore destroyed.
    ///
    /// # Errors
    /// [`BenchError::Gpu`] when Vulkan fails.
    fn prepare(&mut self) -> Result<(), BenchError> {
        if let Some(semaphore) = self.submitted.take() {
            self.drain_and_destroy(semaphore)?;
        }
        self.arm()
    }

    /// Creates the semaphore the next submit's flush signals, unless one
    /// is ready.
    fn arm(&mut self) -> Result<(), BenchError> {
        use ash::vk::{self, Handle};

        if self.next.is_some() {
            return Ok(());
        }
        let mut export_info = vk::ExportSemaphoreCreateInfo::default()
            .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        let create = vk::SemaphoreCreateInfo::default().push_next(&mut export_info);
        // SAFETY: `device` is the live, leaked device Skia renders on.
        let semaphore =
            unsafe { self.device.create_semaphore(&create, None) }.map_err(Self::error)?;
        // SAFETY: `semaphore` stays alive until this type destroys it, after
        // every Skia operation on it has completed.
        let backend = unsafe {
            skia_safe::gpu::backend_semaphores::make_vk(
                semaphore.as_raw() as skia_safe::gpu::vk::Semaphore
            )
        };
        self.next = Some((semaphore, backend));
        Ok(())
    }

    /// Flushes and submits Ganesh's pending work with the ready semaphore
    /// for it to signal. It adds no submission and waits for nothing.
    ///
    /// # Errors
    /// [`BenchError::Gpu`] when no semaphore is ready (the previous
    /// frame's completion step did not run) or Skia does not submit it.
    fn flush_signaling(
        &mut self,
        dctx: &mut skia_safe::gpu::DirectContext,
    ) -> Result<(), BenchError> {
        let (semaphore, mut backend) = self.next.take().ok_or_else(|| {
            Self::error(
                "submit without a ready semaphore: the previous frame's completion step did not run",
            )
        })?;
        let mut info = skia_safe::gpu::FlushInfo::default();
        // SAFETY: `backend` outlives the flush below, its only consumer.
        unsafe { info.set_signal_semaphores(std::slice::from_mut(&mut backend)) };
        let submitted = dctx.flush(&info) == skia_safe::gpu::SemaphoresSubmitted::Yes
            && dctx.submit(skia_safe::gpu::SyncCpu::No);
        if !submitted {
            return Err(self.discard(
                semaphore,
                Self::error("Skia did not submit the frame with its signal semaphore"),
            ));
        }
        self.submitted = Some(semaphore);
        Ok(())
    }

    /// The completion step: readies the next frame's semaphore, then
    /// exports the submitted frame's as a sync file whose kernel signal
    /// timestamp is the frame's completion.
    ///
    /// # Errors
    /// [`BenchError::Gpu`] when no frame awaits export or Vulkan fails; the
    /// submitted semaphore is destroyed once the device has drained.
    fn export_submitted(&mut self) -> Result<crate::Completion, BenchError> {
        use ash::vk;

        let semaphore = self
            .submitted
            .take()
            .ok_or_else(|| Self::error("completion requested without a submitted frame"))?;
        if let Err(error) = self.arm() {
            return Err(self.discard(semaphore, error));
        }
        let get = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(semaphore)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        // SAFETY: the semaphore was created exportable as SYNC_FD and its
        // signal operation was submitted by the last flush.
        let fd = match unsafe { self.export.get_semaphore_fd(&get) } {
            Ok(fd) => fd,
            Err(e) => return Err(self.discard(semaphore, Self::error(e))),
        };
        let exported = Instant::now();
        let device = self.device;
        let destroy = move || {
            // SAFETY: runs once, after every operation on `semaphore`
            // completed.
            unsafe { device.destroy_semaphore(semaphore, None) };
        };
        if fd == -1 {
            // The signal had already happened, so the driver exported no
            // fence and the semaphore has no pending operation.
            destroy();
            return Ok(crate::Completion::Finished(exported));
        }
        // SAFETY: a non-negative fd from vkGetSemaphoreFdKHR is a sync file
        // the caller owns.
        let file = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        Ok(crate::Completion::InFlight(Box::new(move || {
            let signaled = sync_file::signaled_at(&file);
            drop(file);
            destroy();
            signaled
        })))
    }

    /// Waits for the device to finish all submitted work, then destroys
    /// `semaphore`. A wait that fails for any reason but device loss may
    /// leave work pending that references the semaphore, which is then
    /// leaked rather than destroyed while in use.
    ///
    /// # Errors
    /// [`BenchError::Gpu`] when the wait fails.
    fn drain_and_destroy(&self, semaphore: ash::vk::Semaphore) -> Result<(), BenchError> {
        // SAFETY: the device is live, and the adapter's thread is the only
        // one submitting to its queue.
        let drained = unsafe { self.device.device_wait_idle() };
        if matches!(drained, Ok(()) | Err(ash::vk::Result::ERROR_DEVICE_LOST)) {
            // SAFETY: no pending operation references the semaphore: the
            // device drained, or was lost, which completes all its work.
            unsafe { self.device.destroy_semaphore(semaphore, None) };
        }
        drained.map_err(|e| Self::error(format!("draining the device to destroy a semaphore: {e}")))
    }

    /// Destroys `semaphore` after a failure and returns `error`, extended
    /// by the drain's own failure.
    fn discard(&self, semaphore: ash::vk::Semaphore, error: BenchError) -> BenchError {
        match self.drain_and_destroy(semaphore) {
            Ok(()) => error,
            Err(drain) => BenchError::Gpu(format!("{error}; {drain}")),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Drop for CompletionSemaphores {
    fn drop(&mut self) {
        if let Some((semaphore, _)) = self.next.take() {
            // SAFETY: no flush ever received this semaphore.
            unsafe { self.device.destroy_semaphore(semaphore, None) };
        }
        if let Some(semaphore) = self.submitted.take()
            && let Err(e) = self.drain_and_destroy(semaphore)
        {
            tracing::warn!("skia-vulkan: the last submitted completion semaphore leaks: {e}");
        }
    }
}

/// The signal time a Linux sync file's fences record (`linux/sync_file.h`).
#[cfg(any(target_os = "linux", target_os = "android"))]
mod sync_file {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    use crate::BenchError;

    /// `struct sync_fence_info`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FenceInfo {
        obj_name: [u8; 32],
        driver_name: [u8; 32],
        status: i32,
        flags: u32,
        timestamp_ns: u64,
    }

    /// `struct sync_file_info`.
    #[repr(C)]
    struct FileInfo {
        name: [u8; 32],
        status: i32,
        flags: u32,
        num_fences: u32,
        pad: u32,
        sync_fence_info: u64,
    }

    /// `SYNC_IOC_FILE_INFO`.
    const FILE_INFO: libc::Ioctl = libc::_IOWR::<FileInfo>(SYNC_IOC_MAGIC, 4);

    /// `SYNC_IOC_MAGIC`, the character `'>'`.
    const SYNC_IOC_MAGIC: u32 = 0x3E;

    const UNSIGNALED: FenceInfo = FenceInfo {
        obj_name: [0; 32],
        driver_name: [0; 32],
        status: 0,
        flags: 0,
        timestamp_ns: 0,
    };

    fn file_info(file: &OwnedFd, fences: &mut [FenceInfo]) -> Result<FileInfo, BenchError> {
        let mut info = FileInfo {
            name: [0; 32],
            status: 0,
            flags: 0,
            num_fences: u32::try_from(fences.len()).expect("fence count fits u32"),
            pad: 0,
            sync_fence_info: fences.as_mut_ptr() as u64,
        };
        // SAFETY: `info` is a valid `sync_file_info` whose array pointer
        // holds `num_fences` entries; the kernel writes only those.
        if unsafe { libc::ioctl(file.as_raw_fd(), FILE_INFO, &raw mut info) } != 0 {
            return Err(BenchError::Engine(format!(
                "sync file info: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(info)
    }

    /// The instant the last of `file`'s fences signaled.
    ///
    /// # Errors
    /// The sync file cannot be read, is unsignaled or failed, or records a
    /// signal time later than now.
    pub fn signaled_at(file: &OwnedFd) -> Result<Instant, BenchError> {
        let count = file_info(file, &mut [])?.num_fences as usize;
        let mut fences = vec![UNSIGNALED; count];
        let info = file_info(file, &mut fences)?;
        if info.status != 1 || fences.is_empty() || fences.iter().any(|f| f.status != 1) {
            return Err(BenchError::Engine(format!(
                "the frame's sync file is not signaled after the drain (status {})",
                info.status
            )));
        }
        let signaled_ns = fences
            .iter()
            .map(|f| f.timestamp_ns)
            .max()
            .expect("fences is non-empty");
        // Instant reads CLOCK_MONOTONIC on Linux, the clock the kernel
        // stamps fences with; one reading of each anchors the two.
        let now = Instant::now();
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid out-pointer.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) } != 0 {
            return Err(BenchError::Engine(format!(
                "clock_gettime: {}",
                std::io::Error::last_os_error()
            )));
        }
        let now_ns = u64::try_from(ts.tv_sec).expect("monotonic seconds are non-negative")
            * 1_000_000_000
            + u64::try_from(ts.tv_nsec).expect("nanoseconds are non-negative");
        let ago = now_ns.checked_sub(signaled_ns).ok_or_else(|| {
            BenchError::Engine(format!(
                "the sync file signaled at {signaled_ns} ns, after now ({now_ns} ns)"
            ))
        })?;
        now.checked_sub(Duration::from_nanos(ago)).ok_or_else(|| {
            BenchError::Engine(format!(
                "the sync file's signal time ({ago} ns ago) predates the host clock's origin"
            ))
        })
    }
}

/// `skia-metal`: Skia Graphite on Metal, Apple platforms only.
#[cfg(all(feature = "skia-metal", target_vendor = "apple"))]
mod graphite_metal {
    // `MTLCreateSystemDefaultDevice` resolves the default device through
    // CoreGraphics; objc2-metal documents linking the framework directly
    // when `objc2-core-graphics` is not a dependency.
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {}

    use std::collections::BTreeSet;
    use std::ffi::c_void;
    use std::time::Instant;

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_metal::{MTLCommandBuffer, MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice};
    use skia_safe::gpu::graphite::{self, mtl as gmtl};
    use skia_safe::gpu::{Mipmapped, graphite::surfaces};
    use skia_safe::wrapper::PointerWrapper;
    use skia_safe::{AlphaType, ColorType, ImageInfo};

    use cherenkov_oracle::F32Image;
    use cherenkov_scene::Feature;

    use super::{
        SkiaPrepared, build_cmds, p3_cs, replay_scrolled, skia_features, skia_missing_api,
        surface_cs,
    };
    use crate::convert;
    use crate::memory::{AdapterMemory, Reading, skia_budget};
    use crate::{
        BenchError, Counters, DeviceInfo, EncodeInput, Engine, EngineInfo, GpuSample, Submit,
    };

    /// Skia Graphite on Metal: an offscreen `RGBAF16` linear-P3 render
    /// target on the system device. This Graphite Metal backend does not expose GPU timing.
    pub struct SkiaMtl {
        info: EngineInfo,
        device: Retained<ProtocolObject<dyn MTLDevice>>,
        /// The queue Graphite submits on, retained for the lifetime of the
        /// backend context; each frame's completion marker is committed on
        /// it after Graphite's submission.
        queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
        _bctx: gmtl::BackendContext,
        ctx: graphite::Context,
        recorder: graphite::Recorder,
        /// Prepared scene state: the render target and the resolved
        /// `Cmd` list.
        prepared: Option<SkiaPrepared>,
        /// The `Recording` `encode` snapped; `submit` inserts it.
        recording: Option<graphite::Recording>,
        size: (u32, u32),
        counters: Counters,
        /// Whether a submitted frame awaits [`Engine::completion`].
        awaiting_completion: bool,
    }

    impl std::fmt::Debug for SkiaMtl {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("SkiaMtl")
                .field("info", &self.info)
                .field("size", &self.size)
                .field("counters", &self.counters)
                .finish_non_exhaustive()
        }
    }

    impl SkiaMtl {
        /// Adapter key.
        pub const NAME: &'static str = "skia-metal";

        /// Creates the adapter: the system default Metal device, its
        /// command queue, and a Graphite context + recorder on them.
        ///
        /// # Errors
        /// [`BenchError::Gpu`] on any Metal or Skia failure.
        pub fn new() -> Result<Self, BenchError> {
            fn gerr(msg: &str) -> BenchError {
                BenchError::Gpu(format!("skia-metal: {msg}"))
            }
            let device = MTLCreateSystemDefaultDevice()
                .ok_or_else(|| gerr("MTLCreateSystemDefaultDevice returned nil"))?;
            let queue = device
                .newCommandQueue()
                .ok_or_else(|| gerr("newCommandQueue returned nil"))?;
            // SAFETY: `device` and `queue` are live objects retained by
            // `self`, which outlives the context.
            let bctx = unsafe {
                gmtl::BackendContext::new(
                    Retained::as_ptr(&device).cast::<c_void>().cast_mut(),
                    Retained::as_ptr(&queue).cast::<c_void>().cast_mut(),
                )
            };
            let mut ctx = gmtl::context_factory::make_metal(&bctx, None)
                .ok_or_else(|| gerr("make_metal returned None"))?;
            let recorder = ctx
                .make_recorder(None)
                .ok_or_else(|| gerr("make_recorder returned None"))?;
            Ok(Self {
                info: EngineInfo {
                    name: Self::NAME,
                    engine_crate: "skia-safe",
                    crate_version: env!("DEP_SKIA_SAFE_VERSION"),
                    source_rev: option_env!("DEP_SKIA_SAFE_SOURCE_REV").map(String::from),
                    output_format: "Graphite Metal render target, RGBAF16 premultiplied \
                                    (linear Display P3; encoded sRGB for a scene whose root \
                                    composites encoded)"
                        .into(),
                    precision: "Skia blends in f32 premultiplied; output is f16 (≈11-bit mantissa)",
                    route: "metal (graphite)",
                    color_note: "scene colours converted working-space→linear-P3 f32 unclamped; \
                                 readback f16→f32",
                    encode_scope: "records the pre-resolved `Canvas` draw calls into the \
                                   Graphite `Recorder` and `snap()`s them into a `Recording` \
                                   — `submit` inserts it on the shared Metal queue",
                },
                device,
                queue,
                _bctx: bctx,
                ctx,
                recorder,
                prepared: None,
                recording: None,
                size: (0, 0),
                counters: Counters::default(),
                awaiting_completion: false,
            })
        }

        /// Commits an empty command buffer on Graphite's queue, after the
        /// frame's submission, whose completed handler stamps the frame's
        /// completion. It records no GPU work and nothing waits on it; the
        /// frame loop calls it outside the timed submit.
        ///
        /// # Errors
        /// [`BenchError::Gpu`] when the queue cannot create the buffer.
        fn commit_completion_marker(&self) -> Result<crate::Completion, BenchError> {
            let marker = self.queue.commandBuffer().ok_or_else(|| {
                BenchError::Gpu(
                    "skia-metal: commandBuffer returned nil for the completion marker".into(),
                )
            })?;
            let (send, completion) = crate::Completion::deferred_callback();
            let handler = block2::RcBlock::new(
                move |_: std::ptr::NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                    // A dropped receiver means the run already failed; the
                    // frame loop reports a missing instant itself.
                    let _ = send.send(Instant::now());
                },
            );
            // SAFETY: `handler` is a live block; Metal copies it before
            // `addCompletedHandler:` returns, so dropping ours is sound.
            unsafe { marker.addCompletedHandler(block2::RcBlock::as_ptr(&handler)) };
            marker.commit();
            Ok(completion)
        }

        /// Reads the render target as premultiplied `f16` linear-P3
        /// pixels and decodes to the suite `f32` working image.
        ///
        /// # Errors
        /// [`BenchError::Gpu`] when the synchronous Graphite readback
        /// fails.
        #[expect(clippy::cast_possible_wrap, reason = "render target dims fit i32")]
        fn read_target(&mut self) -> Result<F32Image, BenchError> {
            let (w, h) = self.size;
            let info = ImageInfo::new(
                (w as i32, h as i32),
                ColorType::RGBAF16,
                AlphaType::Premul,
                p3_cs(Self::NAME)?,
            );
            let mut buf = vec![0u8; w as usize * h as usize * 8];
            if !self.ctx.read_pixels(
                &mut self
                    .prepared
                    .as_mut()
                    .expect("submit checked prepared")
                    .surface,
                &info,
                &mut buf,
                w as usize * 8,
                (0, 0),
            ) {
                return Err(BenchError::Gpu("skia-metal: read_pixels failed".into()));
            }
            let pixels = buf
                .as_chunks::<8>()
                .0
                .iter()
                .map(|q| {
                    [
                        convert::f16_to_f32(u16::from_le_bytes([q[0], q[1]])),
                        convert::f16_to_f32(u16::from_le_bytes([q[2], q[3]])),
                        convert::f16_to_f32(u16::from_le_bytes([q[4], q[5]])),
                        convert::f16_to_f32(u16::from_le_bytes([q[6], q[7]])),
                    ]
                })
                .collect();
            Ok(F32Image {
                width: w,
                height: h,
                pixels,
            })
        }
    }

    impl Engine for SkiaMtl {
        fn info(&self) -> &EngineInfo {
            &self.info
        }

        fn supported(&self) -> BTreeSet<Feature> {
            skia_features().into_iter().collect()
        }

        #[expect(clippy::cast_possible_wrap, reason = "render target dims fit i32")]
        fn prepare(&mut self, input: &EncodeInput<'_>) -> Result<(), BenchError> {
            convert::check_features(Self::NAME, input.scene, &skia_features(), skia_missing_api)?;
            self.counters = Counters::default();
            let (w, h) = (input.scene.width, input.scene.height);
            let info = ImageInfo::new(
                (w as i32, h as i32),
                ColorType::RGBAF16,
                AlphaType::Premul,
                surface_cs(Self::NAME, input.scene)?,
            );
            let surface = surfaces::render_target(
                &mut self.recorder,
                &info,
                Mipmapped::No,
                None,
                Some("cherenkov-bench"),
            )
            .ok_or_else(|| BenchError::Gpu("skia-metal render target".into()))?;
            self.size = (w, h);
            self.prepared = Some(SkiaPrepared {
                surface,
                cmds: build_cmds(input.scene, input.blobs, Self::NAME, &mut self.counters)?,
            });
            Ok(())
        }

        /// Records the frame: the `Canvas` draw calls accumulate in the
        /// `Recorder` and `snap()` finalizes them into a `Recording` —
        /// Graphite's own recording API, and nothing else.
        fn encode(&mut self, input: &EncodeInput<'_>) -> Result<(), BenchError> {
            let prepared = self
                .prepared
                .as_mut()
                .ok_or_else(|| BenchError::Engine("skia-metal: encode before prepare".into()))?;
            replay_scrolled(
                prepared.surface.canvas(),
                &prepared.cmds,
                input.frame_transform(),
            );
            self.recording = Some(
                self.recorder
                    .snap()
                    .ok_or_else(|| BenchError::Gpu("skia-metal: snap returned None".into()))?,
            );
            Ok(())
        }

        fn submit(&mut self, _frame: u64, readback: bool) -> Result<Submit, BenchError> {
            if self.prepared.is_none() {
                return Err(BenchError::Engine(
                    "skia-metal: submit before prepare".into(),
                ));
            }
            let mut recording = self
                .recording
                .take()
                .ok_or_else(|| BenchError::Engine("skia-metal: submit before encode".into()))?;
            let render_at = Instant::now();
            if !matches!(
                self.ctx
                    .insert_recording(&graphite::InsertRecordingInfo::new(&mut recording)),
                graphite::InsertStatus::Success
            ) {
                return Err(BenchError::Gpu(
                    "skia-metal: insert_recording failed".into(),
                ));
            }
            if !self.ctx.submit(None) {
                return Err(BenchError::Gpu("skia-metal: submit failed".into()));
            }
            let render_seconds = render_at.elapsed().as_secs_f64();
            let readback_at = Instant::now();
            let image = if readback {
                Some(self.read_target()?)
            } else {
                None
            };
            self.awaiting_completion = true;
            Ok(Submit {
                image,
                gpu: Vec::new(),
                phases: Vec::new(),
                composition: None,
                gpu_wait_seconds: 0.0,
                render_seconds: Some(render_seconds),
                readback_seconds: readback.then(|| readback_at.elapsed().as_secs_f64()),
            })
        }

        fn gpu_timing_unavailable(&self) -> Option<&'static str> {
            Some("This Skia Graphite Metal version does not implement GPU timing statistics")
        }

        fn completion_signal(&self) -> crate::CompletionSignal {
            crate::CompletionSignal::Measured(
                "the instant Metal ran the completed handler of an empty command buffer the adapter \
                 commits on Graphite's queue after each submit, outside the timed submit \
                 (skia-safe exposes no Graphite finished proc); Metal completes a queue's command \
                 buffers in commit order, so the instant bounds the frame's completion from above \
                 by the handler's dispatch latency, at the cost of one empty commit per frame",
            )
        }

        fn completion(&mut self) -> Result<Option<crate::Completion>, BenchError> {
            if !std::mem::take(&mut self.awaiting_completion) {
                return Err(BenchError::Engine(
                    "skia-metal: completion requested without a submitted frame".into(),
                ));
            }
            // Nothing has been committed on the queue since the frame's
            // submit returned, so the marker follows the frame's last
            // command buffer.
            self.commit_completion_marker().map(Some)
        }

        fn finish_gpu(&mut self) -> Result<Vec<GpuSample>, BenchError> {
            self.wait_idle()?;
            Ok(Vec::new())
        }

        fn wait_idle(&mut self) -> Result<(), BenchError> {
            if !self.ctx.submit_and_wait() {
                return Err(BenchError::Gpu("skia-metal: completion wait failed".into()));
            }
            Ok(())
        }

        fn counters(&self) -> Counters {
            self.counters.clone()
        }

        fn device(&self) -> DeviceInfo {
            DeviceInfo {
                adapter: Some(self.device.name().to_string()),
                backend: Some("metal".into()),
                target_format: Some("RGBA16Float".into()),
                cpu: crate::cpu_model(),
                thermal_celsius: crate::thermal_celsius(),
                ..DeviceInfo::default()
            }
        }

        fn memory(&self) -> AdapterMemory {
            let native: &skia_bindings::skgpu_graphite_Context = PointerWrapper::inner(&self.ctx);
            let budgeted_bytes = {
                // SAFETY: the context is alive and currentBudgetedBytes is a const getter.
                unsafe { native.currentBudgetedBytes() }
            };
            AdapterMemory {
                engine: Reading::unavailable("Skia Graphite does not expose engine memory"),
                wgpu_allocator: Reading::unavailable("Skia Graphite does not use wgpu"),
                skia_budgeted: skia_budget("graphite", budgeted_bytes),
                vk_memory_budget: Reading::unavailable("Skia Graphite uses Metal, not Vulkan"),
                metal_allocated_bytes: Reading::Measured(self.device.currentAllocatedSize() as u64),
            }
        }
    }
}

#[cfg(all(feature = "skia-metal", target_vendor = "apple"))]
pub use graphite_metal::SkiaMtl;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_effects_prepare_without_changing_group_space() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scenes/perf/effects");
        let scene = Scene::load(&dir).expect("generated effects scene");
        let (mut scene, _) = crate::transform::at_native(&scene, 480, 960);
        let blobs = crate::convert::load_blobs(&scene, &dir).expect("scene resources");
        let mut engine = SkiaCpu::new();
        let input = EncodeInput {
            scene: &scene,
            blobs: &blobs,
            scroll_offset: None,
            drift: None,
        };
        engine.prepare(&input).expect("native effects prepare");
        engine.encode(&input).expect("native effects encode");
        assert!(engine.submit(0, true).expect("rasterize").image.is_some());

        // An opacity layer really composites into its parent's space;
        // it cannot be treated as the neutral native-scale wrapper.
        scene.root.opacity = 0.5;
        assert!(matches!(
            engine.prepare(&EncodeInput {
                scene: &scene,
                blobs: &blobs,
                scroll_offset: None,
                drift: None,
            }),
            Err(BenchError::Unsupported { .. })
        ));
    }
}
