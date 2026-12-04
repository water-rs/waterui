//! Foreground-independent `COLRv1` glyph paint-graph decoding and recording.
//!
//! `COLRv1` glyphs store outlines, transform stacks, clips, composite modes,
//! gradient geometry, and CPAL palette indices in font units (y-up). Decoding
//! produces a cached [`Node`] tree independent of any run's foreground paint;
//! backends then replay it into a [`StaticRecorder`](crate::StaticRecorder) or
//! scene representation under `translate(x, y) * scale_non_uniform(size/upem, -size/upem)`.

use kurbo::{Affine, BezPath, Point, Rect, Shape as _};
use skrifa::raw::types::{BoundingBox, F2Dot14};
use skrifa::{
    GlyphId, MetadataProvider as _,
    color::{Brush as ColrBrush, ColorPainter, ColorStop},
    instance::LocationRef,
    outline::{DrawSettings, OutlinePen},
};
use thiserror::Error;

use crate::color::{Color, Srgb, WorkingColor};
use crate::paint::{
    ColorStop as RecordColorStop, Extend, Interpolation, LinearGradient, Paint, RadialGradient,
    SweepGradient, TransformedPaint,
};
use crate::record::{Draw as _, StaticRecorder};
use crate::style::{BlendMode, Group};

/// Errors produced while decoding a `COLRv1` glyph.
#[derive(Debug, Clone, Error)]
pub enum ColrError {
    /// Table read or outline extraction failed.
    #[error("{0}")]
    Font(String),
    /// An outline referenced by the paint graph has no outline data.
    #[error("glyph {0} has no outline")]
    NoOutline(u32),
    /// The glyph has no `COLRv1` entry.
    #[error("glyph {0} has no COLRv1 entry")]
    NoColorGlyph(u32),
    /// The paint graph uses a composite mode without a Cherenkov [`BlendMode`].
    #[error("unsupported COLR composite mode: {0}")]
    UnsupportedCompositeMode(String),
}

/// A stop colour: a resolved sRGB palette entry or the run's foreground colour.
#[derive(Clone, Copy, Debug)]
pub enum StopColor {
    /// A resolved CPAL palette entry in straight sRGB, with the stop's `alpha` applied.
    Color(Color<Srgb>),
    /// The run's foreground colour with this COLR `alpha` multiplied in.
    Foreground {
        /// The COLR stop alpha multiplier.
        alpha: f32,
    },
}

/// One gradient stop before foreground resolution.
#[derive(Clone, Copy, Debug)]
pub struct GradStop {
    /// The stop offset.
    pub offset: f32,
    /// The stop colour.
    pub color: StopColor,
}

/// Gradient geometry, in brush-local font units.
#[derive(Clone, Copy, Debug)]
pub enum GradientKind {
    /// Linear gradient from `start` to `end` (the COLR `p2` rotation hint is unused).
    Linear {
        /// Start point.
        start: Point,
        /// End point.
        end: Point,
    },
    /// Two-point radial gradient.
    Radial {
        /// Start circle center.
        start_center: Point,
        /// Start circle radius.
        start_radius: f64,
        /// End circle center.
        end_center: Point,
        /// End circle radius.
        end_radius: f64,
    },
    /// Conic sweep gradient (radians).
    Sweep {
        /// Sweep center.
        center: Point,
        /// Start angle in radians.
        start_angle: f64,
        /// End angle in radians.
        end_angle: f64,
    },
}

/// An unresolved gradient in font units whose stops may reference foreground.
#[derive(Clone, Debug)]
pub struct Gradient {
    /// The gradient geometry.
    pub kind: GradientKind,
    /// The gradient stops.
    pub stops: Vec<GradStop>,
    /// The spread/extend mode.
    pub extend: Extend,
    /// The brush transform (paint coordinates → font space).
    pub tf: Affine,
}

/// A `COLRv1` brush before foreground resolution.
#[derive(Clone, Debug)]
pub enum Brush {
    /// A resolved palette solid colour in straight sRGB, with COLR `alpha` applied.
    Color(Color<Srgb>),
    /// The run's own paint (`palette_index == 0xFFFF`) at this COLR `alpha`.
    Foreground {
        /// The COLR alpha multiplier.
        alpha: f32,
    },
    /// The run's foreground colour as a solid paint at this COLR `alpha`
    /// (a `Solid` brush whose palette index is out of range).
    ForegroundColor {
        /// The COLR alpha multiplier.
        alpha: f32,
    },
    /// A gradient whose stops may reference the foreground colour.
    Gradient(Gradient),
}

/// A node of the decoded `COLRv1` paint tree, in font units (y-up).
#[derive(Clone, Debug)]
pub enum Node {
    /// Fill `shape` (transform-applied font space) with `brush`. `None` fills
    /// the enclosing clip region.
    Fill {
        /// The shape, or `None` for the enclosing clip region.
        shape: Option<BezPath>,
        /// The brush.
        brush: Brush,
    },
    /// Clip and/or composite `children` under `blend`.
    Group {
        /// Optional clip path in font units.
        clip: Option<BezPath>,
        /// The Porter-Duff or separable blend mode.
        blend: BlendMode,
        /// Child paint nodes.
        children: Vec<Self>,
    },
}

/// Map a `skrifa` COLR extend mode to Cherenkov's [`Extend`].
///
/// Per the OpenType COLR specification (`PaintLinearGradient` / `ColorLine`),
/// an unrecognized extend value defaults to `EXTEND_PAD`.
#[must_use]
pub const fn map_extend(e: skrifa::color::Extend) -> Extend {
    match e {
        skrifa::color::Extend::Repeat => Extend::Repeat,
        skrifa::color::Extend::Reflect => Extend::Reflect,
        _ => Extend::Pad,
    }
}

/// Read palette 0 from a font's `CPAL` table, returning empty when absent.
#[must_use]
pub fn palette(font: &skrifa::FontRef<'_>) -> Vec<skrifa::color::Color> {
    font.color_palettes()
        .get(0)
        .map_or_default(|p| p.colors().to_vec())
}

/// Decode a single `COLRv1` glyph into a foreground-independent [`Node`] tree.
///
/// # Errors
/// Returns [`ColrError::NoColorGlyph`] when `glyph_id` has no `COLR` entry, or
/// a font/composite error if traversal fails.
pub fn decode_glyph(
    font: &skrifa::FontRef<'_>,
    palette: &[skrifa::color::Color],
    glyph_id: u32,
    coords: &[F2Dot14],
) -> Result<Vec<Node>, ColrError> {
    let gid = GlyphId::new(glyph_id);
    let color_glyph = font
        .color_glyphs()
        .get(gid)
        .ok_or(ColrError::NoColorGlyph(glyph_id))?;
    let mut painter = ColrPainter {
        font,
        coords,
        palette,
        tf: vec![Affine::IDENTITY],
        containers: Vec::new(),
        top: Vec::new(),
        err: None,
    };
    color_glyph
        .paint(LocationRef::new(coords), &mut painter)
        .map_err(|e| ColrError::Font(format!("{e}")))?;
    if let Some(e) = painter.err {
        return Err(e);
    }
    Ok(painter.top)
}

/// Record a decoded [`Node`] slice into a font-space [`StaticRecorder`] using
/// `foreground` as the run's foreground paint.
pub fn record_nodes(nodes: &[Node], foreground: &Paint, c: &mut StaticRecorder) {
    let fg_color = match foreground {
        Paint::Solid(c) => *c,
        _ => WorkingColor::BLACK,
    };
    for node in nodes {
        match node {
            Node::Fill { shape, brush } => {
                let path = shape.clone().unwrap_or_else(canvas_path);
                if let Brush::Foreground { alpha } = *brush
                    && alpha < 1.0
                    && opacity_needs_group(foreground)
                {
                    c.clip(path, |c| {
                        c.group(
                            Group {
                                opacity: alpha,
                                blend: BlendMode::Normal,
                                blend_space: None,
                                filter: None,
                            },
                            |c| {
                                c.fill(canvas_path(), foreground.clone());
                            },
                        );
                    });
                } else {
                    c.fill(path, resolve_brush(brush, foreground, fg_color));
                }
            }
            Node::Group {
                clip,
                blend,
                children,
            } => {
                let group = Group {
                    opacity: 1.0,
                    blend: *blend,
                    blend_space: None,
                    filter: None,
                };
                let body = |c: &mut StaticRecorder| record_nodes(children, foreground, c);
                if let Some(clip) = clip {
                    c.clip(clip.clone(), |c| c.group(group, body));
                } else {
                    c.group(group, body);
                }
            }
        }
    }
}

/// Resolve an opacity multiplier onto an arbitrary [`Paint`], if it supports
/// folding alpha into its colours or gradient stops.
pub fn apply_paint_opacity(paint: &mut Paint, alpha: f32) {
    let stops = match paint {
        Paint::Solid(c) => {
            *c = WorkingColor::new([
                c.components[0],
                c.components[1],
                c.components[2],
                c.components[3] * alpha,
            ]);
            return;
        }
        Paint::Linear(g) => Some(&mut g.stops),
        Paint::Radial(g) => Some(&mut g.stops),
        Paint::Sweep(g) => Some(&mut g.stops),
        Paint::Transformed(mapped) => {
            apply_paint_opacity(std::sync::Arc::make_mut(&mut mapped.paint), alpha);
            return;
        }
        // Image, mesh and shader paints carry no uniform alpha multiplier.
        Paint::Image(_) | Paint::Mesh(_) | Paint::Shader(_) => None,
    };
    if let Some(stops) = stops {
        for stop in stops.iter_mut() {
            let [r, g, b, a] = stop.color.components;
            stop.color = WorkingColor::new([r, g, b, a * alpha]);
        }
    }
}

/// A canvas-covering rect in font space: `fill` brushes cover whatever
/// clips enclose them, and the enclosing passes bound them to the surface.
fn canvas_path() -> BezPath {
    Rect::new(-1.0e6, -1.0e6, 1.0e6, 1.0e6).to_path(1e-9)
}

struct BezPen(BezPath);

impl OutlinePen for BezPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to((f64::from(x), f64::from(y)));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to((f64::from(x), f64::from(y)));
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.0
            .quad_to((f64::from(cx), f64::from(cy)), (f64::from(x), f64::from(y)));
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.curve_to(
            (f64::from(cx0), f64::from(cy0)),
            (f64::from(cx1), f64::from(cy1)),
            (f64::from(x), f64::from(y)),
        );
    }
    fn close(&mut self) {
        self.0.close_path();
    }
}

fn composite_to_blend(mode: skrifa::color::CompositeMode) -> Result<BlendMode, ColrError> {
    use skrifa::color::CompositeMode as Cm;
    Ok(match mode {
        Cm::Clear => BlendMode::Clear,
        Cm::Src => BlendMode::Src,
        Cm::Dest => BlendMode::Dst,
        Cm::SrcOver => BlendMode::Normal,
        Cm::DestOver => BlendMode::DestOver,
        Cm::SrcIn => BlendMode::SrcIn,
        Cm::DestIn => BlendMode::DestIn,
        Cm::SrcOut => BlendMode::SrcOut,
        Cm::DestOut => BlendMode::DestOut,
        Cm::SrcAtop => BlendMode::SrcAtop,
        Cm::DestAtop => BlendMode::DestAtop,
        Cm::Xor => BlendMode::Xor,
        // COLR Plus (Porter-Duff lighter) corresponds to CSS `plus-lighter`, not `Lighten`.
        Cm::Plus => BlendMode::PlusLighter,
        Cm::Screen => BlendMode::Screen,
        Cm::Overlay => BlendMode::Overlay,
        Cm::Darken => BlendMode::Darken,
        Cm::Lighten => BlendMode::Lighten,
        Cm::ColorDodge => BlendMode::ColorDodge,
        Cm::ColorBurn => BlendMode::ColorBurn,
        Cm::HardLight => BlendMode::HardLight,
        Cm::SoftLight => BlendMode::SoftLight,
        Cm::Difference => BlendMode::Difference,
        Cm::Exclusion => BlendMode::Exclusion,
        Cm::Multiply => BlendMode::Multiply,
        Cm::HslHue => BlendMode::Hue,
        Cm::HslSaturation => BlendMode::Saturation,
        Cm::HslColor => BlendMode::Color,
        Cm::HslLuminosity => BlendMode::Luminosity,
        other => return Err(ColrError::UnsupportedCompositeMode(format!("{other:?}"))),
    })
}

fn paints_nothing(brush: &ColrBrush<'_>) -> bool {
    let ColrBrush::RadialGradient { c0, r0, c1, r1, .. } = *brush else {
        return false;
    };
    RadialGradient::two_point(
        (f64::from(c0.x), f64::from(c0.y)),
        f64::from(r0),
        (f64::from(c1.x), f64::from(c1.y)),
        f64::from(r1),
    )
    .has_identical_circles()
}

fn to_affine(t: skrifa::color::Transform) -> Affine {
    Affine::new([
        f64::from(t.xx),
        f64::from(t.yx),
        f64::from(t.xy),
        f64::from(t.yy),
        f64::from(t.dx),
        f64::from(t.dy),
    ])
}

struct ColrPainter<'a> {
    font: &'a skrifa::FontRef<'a>,
    coords: &'a [F2Dot14],
    palette: &'a [skrifa::color::Color],
    tf: Vec<Affine>,
    containers: Vec<(Option<BezPath>, BlendMode, Vec<Node>)>,
    top: Vec<Node>,
    err: Option<ColrError>,
}

impl ColrPainter<'_> {
    fn cur(&self) -> Affine {
        *self.tf.last().unwrap_or(&Affine::IDENTITY)
    }

    fn stop_color(&self, index: u16, alpha: f32) -> StopColor {
        if index == 0xFFFF || usize::from(index) >= self.palette.len() {
            return StopColor::Foreground { alpha };
        }
        let c = self.palette[usize::from(index)];
        StopColor::Color(Color::new([
            f32::from(c.red) / 255.0,
            f32::from(c.green) / 255.0,
            f32::from(c.blue) / 255.0,
            (f32::from(c.alpha) / 255.0) * alpha,
        ]))
    }

    fn stops(&self, stops: &[ColorStop]) -> Vec<GradStop> {
        stops
            .iter()
            .map(|s| GradStop {
                offset: s.offset,
                color: self.stop_color(s.palette_index, s.alpha),
            })
            .collect()
    }

    fn decode_brush(&self, brush: &ColrBrush<'_>, tf: Affine) -> Brush {
        match brush {
            ColrBrush::Solid {
                palette_index,
                alpha,
            } => {
                if *palette_index == 0xFFFF {
                    Brush::Foreground { alpha: *alpha }
                } else {
                    match self.stop_color(*palette_index, *alpha) {
                        StopColor::Color(c) => Brush::Color(c),
                        StopColor::Foreground { alpha } => Brush::ForegroundColor { alpha },
                    }
                }
            }
            ColrBrush::LinearGradient {
                p0,
                p1,
                color_stops,
                extend,
                ..
            } => Brush::Gradient(Gradient {
                kind: GradientKind::Linear {
                    start: Point::new(f64::from(p0.x), f64::from(p0.y)),
                    end: Point::new(f64::from(p1.x), f64::from(p1.y)),
                },
                stops: self.stops(color_stops),
                extend: map_extend(*extend),
                tf,
            }),
            ColrBrush::RadialGradient {
                c0,
                r0,
                c1,
                r1,
                color_stops,
                extend,
            } => Brush::Gradient(Gradient {
                kind: GradientKind::Radial {
                    start_center: Point::new(f64::from(c0.x), f64::from(c0.y)),
                    start_radius: f64::from(*r0),
                    end_center: Point::new(f64::from(c1.x), f64::from(c1.y)),
                    end_radius: f64::from(*r1),
                },
                stops: self.stops(color_stops),
                extend: map_extend(*extend),
                tf,
            }),
            ColrBrush::SweepGradient {
                c0,
                start_angle,
                end_angle,
                color_stops,
                extend,
            } => Brush::Gradient(Gradient {
                kind: GradientKind::Sweep {
                    center: Point::new(f64::from(c0.x), f64::from(c0.y)),
                    // skrifa provides angles in degrees, interpreted clockwise
                    // in y-up font space; SweepGradient computes angles in
                    // screen/device space (flipped y -> clockwise positive).
                    start_angle: f64::from(*start_angle).to_radians(),
                    end_angle: f64::from(*end_angle).to_radians(),
                },
                stops: self.stops(color_stops),
                extend: map_extend(*extend),
                tf,
            }),
        }
    }

    fn glyph_outline(&self, id: GlyphId) -> Result<BezPath, ColrError> {
        let outline = self
            .font
            .outline_glyphs()
            .get(id)
            .ok_or_else(|| ColrError::NoOutline(id.to_u32()))?;
        let mut pen = BezPen(BezPath::new());
        outline
            .draw(
                DrawSettings::unhinted(skrifa::instance::Size::unscaled(), self.coords),
                &mut pen,
            )
            .map_err(|e| ColrError::Font(e.to_string()))?;
        Ok(pen.0)
    }

    fn finish_container(&mut self) {
        let Some((clip, blend, prev)) = self.containers.pop() else {
            return;
        };
        let children = std::mem::replace(&mut self.top, prev);
        self.top.push(Node::Group {
            clip,
            blend,
            children,
        });
    }
}

impl ColorPainter for ColrPainter<'_> {
    fn push_transform(&mut self, transform: skrifa::color::Transform) {
        self.tf.push(self.cur() * to_affine(transform));
    }

    fn pop_transform(&mut self) {
        if self.tf.len() > 1 {
            self.tf.pop();
        }
    }

    fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
        if self.err.is_some() {
            return;
        }
        let path = match self.glyph_outline(glyph_id) {
            Ok(p) => self.cur() * p,
            Err(e) => {
                self.err = Some(e);
                return;
            }
        };
        self.containers
            .push((Some(path), BlendMode::Normal, std::mem::take(&mut self.top)));
    }

    fn push_clip_box(&mut self, clip_box: BoundingBox<f32>) {
        let rect = Rect::new(
            f64::from(clip_box.x_min),
            f64::from(clip_box.y_min),
            f64::from(clip_box.x_max),
            f64::from(clip_box.y_max),
        );
        let path = self.cur() * rect.to_path(1e-9);
        self.containers
            .push((Some(path), BlendMode::Normal, std::mem::take(&mut self.top)));
    }

    fn pop_clip(&mut self) {
        self.finish_container();
    }

    fn fill(&mut self, brush: ColrBrush<'_>) {
        if self.err.is_some() || paints_nothing(&brush) {
            return;
        }
        let decoded = self.decode_brush(&brush, self.cur());
        self.top.push(Node::Fill {
            shape: None,
            brush: decoded,
        });
    }

    fn fill_glyph(
        &mut self,
        glyph_id: GlyphId,
        brush_transform: Option<skrifa::color::Transform>,
        brush: ColrBrush<'_>,
    ) {
        if self.err.is_some() || paints_nothing(&brush) {
            return;
        }
        let path = match self.glyph_outline(glyph_id) {
            Ok(p) => self.cur() * p,
            Err(e) => {
                self.err = Some(e);
                return;
            }
        };
        let bt = brush_transform.map_or(Affine::IDENTITY, to_affine);
        let decoded = self.decode_brush(&brush, self.cur() * bt);
        self.top.push(Node::Fill {
            shape: Some(path),
            brush: decoded,
        });
    }

    fn push_layer(&mut self, composite_mode: skrifa::color::CompositeMode) {
        if self.err.is_some() {
            return;
        }
        let blend = match composite_to_blend(composite_mode) {
            Ok(b) => b,
            Err(e) => {
                self.err = Some(e);
                return;
            }
        };
        self.containers
            .push((None, blend, std::mem::take(&mut self.top)));
    }

    fn pop_layer(&mut self) {
        self.finish_container();
    }

    fn pop_layer_with_mode(&mut self, composite_mode: skrifa::color::CompositeMode) {
        if self.err.is_some() {
            self.finish_container();
            return;
        }
        let blend = match composite_to_blend(composite_mode) {
            Ok(b) => b,
            Err(e) => {
                self.err = Some(e);
                self.finish_container();
                return;
            }
        };
        let Some((clip, _, prev)) = self.containers.pop() else {
            return;
        };
        let children = std::mem::replace(&mut self.top, prev);
        self.top.push(Node::Group {
            clip,
            blend,
            children,
        });
    }
}

fn opacity_needs_group(paint: &Paint) -> bool {
    match paint {
        Paint::Transformed(mapped) => opacity_needs_group(&mapped.paint),
        Paint::Image(_) | Paint::Mesh(_) | Paint::Shader(_) => true,
        _ => false,
    }
}

fn resolve_stop_color(stop: &StopColor, fg_color: WorkingColor) -> WorkingColor {
    match stop {
        StopColor::Color(c) => c.to_working(),
        StopColor::Foreground { alpha } => {
            let [r, g, b, a] = fg_color.components;
            WorkingColor::new([r, g, b, a * alpha])
        }
    }
}

fn resolve_brush(brush: &Brush, foreground: &Paint, fg_color: WorkingColor) -> Paint {
    match brush {
        Brush::Color(c) => Paint::Solid(c.to_working()),
        Brush::Foreground { alpha } => {
            let mut paint = foreground.clone();
            apply_paint_opacity(&mut paint, *alpha);
            paint
        }
        Brush::ForegroundColor { alpha } => {
            let [r, g, b, a] = fg_color.components;
            Paint::Solid(WorkingColor::new([r, g, b, a * alpha]))
        }
        Brush::Gradient(g) => {
            let stops: Vec<RecordColorStop> = g
                .stops
                .iter()
                .map(|s| RecordColorStop {
                    offset: s.offset,
                    color: resolve_stop_color(&s.color, fg_color),
                })
                .collect();
            let base = match g.kind {
                GradientKind::Linear { start, end } => Paint::Linear(LinearGradient {
                    start,
                    end,
                    stops,
                    extend: g.extend,
                    interpolation: Interpolation::SrgbEncoded,
                }),
                GradientKind::Radial {
                    start_center,
                    start_radius,
                    end_center,
                    end_radius,
                } => Paint::Radial(RadialGradient {
                    start_center,
                    start_radius,
                    end_center,
                    end_radius,
                    stops,
                    extend: g.extend,
                    interpolation: Interpolation::SrgbEncoded,
                }),
                GradientKind::Sweep {
                    center,
                    start_angle,
                    end_angle,
                } => Paint::Sweep(SweepGradient {
                    center,
                    start_angle,
                    end_angle,
                    stops,
                    extend: g.extend,
                    interpolation: Interpolation::SrgbEncoded,
                }),
            };
            if g.tf == Affine::IDENTITY {
                base
            } else {
                Paint::Transformed(TransformedPaint::new(base, g.tf))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrecognized_extend_defaults_to_pad_per_colr_spec() {
        use skrifa::color::Extend as SkrifaExtend;
        assert_eq!(map_extend(SkrifaExtend::Pad), Extend::Pad);
        assert_eq!(map_extend(SkrifaExtend::Repeat), Extend::Repeat);
        assert_eq!(map_extend(SkrifaExtend::Reflect), Extend::Reflect);
        assert_eq!(map_extend(SkrifaExtend::new(7)), Extend::Pad);
    }

    #[test]
    fn colr_radial_with_identical_circles_paints_nothing() {
        use skrifa::color::Extend as ColrExtend;
        let stops = [
            ColorStop {
                offset: 0.0,
                palette_index: 0xFFFF,
                alpha: 1.0,
            },
            ColorStop {
                offset: 1.0,
                palette_index: 0xFFFF,
                alpha: 0.5,
            },
        ];
        let radial = |r1: f32, extend| ColrBrush::RadialGradient {
            c0: skrifa::raw::types::Point::new(10.0, 10.0),
            r0: 4.0,
            c1: skrifa::raw::types::Point::new(10.0, 10.0),
            r1,
            color_stops: &stops,
            extend,
        };
        for extend in [ColrExtend::Pad, ColrExtend::Repeat, ColrExtend::Reflect] {
            assert!(paints_nothing(&radial(4.0, extend)), "{extend:?}");
            assert!(!paints_nothing(&radial(8.0, extend)), "{extend:?}");
        }
    }
}
