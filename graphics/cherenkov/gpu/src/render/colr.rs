//! `COLRv1` glyph caching and recording for the GPU backend.
//!
//! Decodes each glyph's paint graph with [`cherenkov::colr`] and records it as
//! a font-space [`Picture`] (font units, y-up), cached per
//! `(glyph, coords, paint)` so GPU lowering replays it under
//! `translate(x, y) * scale_non_uniform(size/upem, -size/upem)`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use cherenkov::colr::{ColrError, decode_glyph, palette, record_nodes};
use cherenkov::{Paint, Picture, RenderError, WorkingColor};
use kurbo::Point;
use skrifa::raw::types::F2Dot14;

use crate::names;
use crate::render::glyph::{FontData, PendingRaster};

fn colr_error(err: ColrError) -> RenderError {
    match err {
        ColrError::NoColorGlyph(_) | ColrError::UnsupportedCompositeMode(_) => {
            RenderError::Unsupported(names::COLOR_FONT)
        }
        ColrError::NoOutline(id) => RenderError::Font(format!("glyph {id} has no outline")),
        ColrError::Font(msg) => RenderError::Font(msg),
    }
}

/// Hashes a paint by value — every field's bits, never a
/// `format!("{paint:?}")` allocation on the per-glyph-per-frame path.
fn hash_paint(hasher: &mut impl Hasher, paint: &Paint) {
    fn bits(h: &mut impl Hasher, v: f64) {
        h.write_u64(v.to_bits());
    }
    fn point(h: &mut impl Hasher, p: Point) {
        bits(h, p.x);
        bits(h, p.y);
    }
    fn color(h: &mut impl Hasher, c: WorkingColor) {
        for v in c.components {
            bits(h, f64::from(v));
        }
    }
    fn stops(h: &mut impl Hasher, stops: &[cherenkov::ColorStop]) {
        h.write_usize(stops.len());
        for s in stops {
            bits(h, f64::from(s.offset));
            color(h, s.color);
        }
    }
    std::mem::discriminant(paint).hash(hasher);
    match paint {
        Paint::Transformed(mapped) => {
            for coefficient in mapped.transform.as_coeffs() {
                bits(hasher, coefficient);
            }
            hash_paint(hasher, &mapped.paint);
        }
        Paint::Solid(c) => color(hasher, *c),
        Paint::Linear(g) => {
            point(hasher, g.start);
            point(hasher, g.end);
            stops(hasher, &g.stops);
            g.extend.hash(hasher);
            g.interpolation.hash(hasher);
        }
        Paint::Radial(g) => {
            point(hasher, g.start_center);
            bits(hasher, g.start_radius);
            point(hasher, g.end_center);
            bits(hasher, g.end_radius);
            stops(hasher, &g.stops);
            g.extend.hash(hasher);
            g.interpolation.hash(hasher);
        }
        Paint::Sweep(g) => {
            point(hasher, g.center);
            bits(hasher, g.start_angle);
            bits(hasher, g.end_angle);
            stops(hasher, &g.stops);
            g.extend.hash(hasher);
            g.interpolation.hash(hasher);
        }
        Paint::Mesh(g) => {
            g.interpolation_mode().hash(hasher);
            g.columns().hash(hasher);
            g.rows().hash(hasher);
            for p in g.points() {
                point(hasher, *p);
            }
            for c in g.colors() {
                color(hasher, *c);
            }
        }
        Paint::Image(p) => {
            p.image.hash(hasher);
            for c in p.transform.as_coeffs() {
                bits(hasher, c);
            }
            p.extend_x.hash(hasher);
            p.extend_y.hash(hasher);
            p.sampling.hash(hasher);
        }
        Paint::Shader(s) => {
            s.shader.hash(hasher);
            hasher.write_usize(s.uniforms.len());
            for v in &s.uniforms {
                bits(hasher, f64::from(*v));
            }
        }
    }
}

/// The font-space [`Picture`] for one COLR glyph, built or fetched from the
/// font's cache. `foreground` is the run's paint — it is baked into the
/// picture, so the cache key hashes it together with the coords.
///
/// `font` is the worker's snapshot of `Renderer::fonts[font_id]`: cache
/// hits read it, a built picture is inserted into it and queued in
/// `pending` so the render thread can commit it to the real font.
pub fn glyph_picture(
    font: &FontData,
    font_id: u64,
    glyph_id: u32,
    coords: &[i16],
    foreground: &Paint,
    pending: &mut Vec<PendingRaster>,
) -> Result<Picture, RenderError> {
    let mut hasher = DefaultHasher::new();
    coords.hash(&mut hasher);
    let coords_hash = hasher.finish();
    let mut hasher = DefaultHasher::new();
    hash_paint(&mut hasher, foreground);
    let paint_hash = hasher.finish();
    let key = (glyph_id, coords_hash, paint_hash);
    let cached = font.colr.borrow().get(&key).cloned();
    if let Some(p) = cached {
        return Ok(p);
    }

    let font_ref = skrifa::FontRef::from_index(&font.data, font.index)
        .map_err(|e| RenderError::Font(format!("{e}")))?;
    let location: Vec<F2Dot14> = coords.iter().map(|c| F2Dot14::from_bits(*c)).collect();
    let pal = palette(&font_ref);
    let nodes = decode_glyph(&font_ref, &pal, glyph_id, &location).map_err(colr_error)?;
    let picture = Picture::record(|c| record_nodes(&nodes, foreground, c));
    font.colr.borrow_mut().insert(key, picture.clone());
    pending.push(PendingRaster::Colr {
        font: font_id,
        key,
        picture: picture.clone(),
    });
    Ok(picture)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cherenkov::{Extend, Interpolation, LinearGradient, Sampling};
    use kurbo::Affine;

    fn h(paint: &Paint) -> u64 {
        let mut hasher = DefaultHasher::new();
        hash_paint(&mut hasher, paint);
        hasher.finish()
    }

    /// An unrecognised COLR `Extend` defaults to `Extend::Pad` per the COLR spec.
    #[test]
    fn unrecognized_extend_defaults_to_pad() {
        use skrifa::color::Extend as SkrifaExtend;
        assert_eq!(cherenkov::colr::map_extend(SkrifaExtend::Pad), Extend::Pad);
        assert_eq!(
            cherenkov::colr::map_extend(SkrifaExtend::Repeat),
            Extend::Repeat
        );
        assert_eq!(
            cherenkov::colr::map_extend(SkrifaExtend::Reflect),
            Extend::Reflect
        );
        assert_eq!(
            cherenkov::colr::map_extend(SkrifaExtend::new(7)),
            Extend::Pad
        );
    }

    /// The paint hash covers every field that distinguishes paints — the
    /// cache key it feeds must not merge two different foregrounds.
    #[test]
    fn the_paint_hash_covers_every_field() {
        let red = Paint::Solid(WorkingColor::new([1.0, 0.0, 0.0, 1.0]));
        let red_again = Paint::Solid(WorkingColor::new([1.0, 0.0, 0.0, 1.0]));
        let blue = Paint::Solid(WorkingColor::new([0.0, 0.0, 1.0, 1.0]));
        assert_eq!(h(&red), h(&red_again), "equal paints hash equal");
        assert_ne!(h(&red), h(&blue));

        let base = LinearGradient::new((0.0, 0.0), (10.0, 0.0))
            .stop(0.0, WorkingColor::new([1.0, 0.0, 0.0, 1.0]))
            .stop(1.0, WorkingColor::new([0.0, 0.0, 1.0, 1.0]));
        assert_ne!(h(&red), h(&Paint::from(base.clone())), "variants differ");
        assert_ne!(
            h(&Paint::from(base.clone())),
            h(&Paint::from(
                LinearGradient::new((0.0, 0.0), (20.0, 0.0))
                    .stop(0.0, WorkingColor::new([1.0, 0.0, 0.0, 1.0]))
                    .stop(1.0, WorkingColor::new([0.0, 0.0, 1.0, 1.0]))
            )),
            "gradient endpoints"
        );
        assert_ne!(
            h(&Paint::from(base.clone())),
            h(&Paint::from(
                base.clone()
                    .stop(0.5, WorkingColor::new([0.0, 1.0, 0.0, 1.0]))
            )),
            "stop list"
        );
        assert_ne!(
            h(&Paint::from(base.clone().extend(Extend::Repeat))),
            h(&Paint::from(base.clone())),
            "extend"
        );
        assert_ne!(
            h(&Paint::from(
                base.clone().interpolation(Interpolation::SrgbEncoded)
            )),
            h(&Paint::from(base)),
            "interpolation"
        );

        let image = |id, sampling| {
            Paint::Image(cherenkov::ImagePattern {
                image: cherenkov::ImageId::new(id),
                transform: Affine::IDENTITY,
                extend_x: Extend::Pad,
                extend_y: Extend::Pad,
                sampling,
            })
        };
        assert_ne!(
            h(&image(1, Sampling::Linear)),
            h(&image(2, Sampling::Linear))
        );
        assert_ne!(
            h(&image(1, Sampling::Linear)),
            h(&image(1, Sampling::Nearest))
        );
    }
}

#[cfg(test)]
mod mesh_interpolation_key_tests {
    use super::*;
    #[test]
    fn foreground_mesh_mode_is_part_of_color_glyph_identity() {
        use std::hash::Hasher;
        let linear = cherenkov::MeshGradient::new(
            1,
            1,
            vec![
                kurbo::Point::ZERO,
                kurbo::Point::new(1., 0.),
                kurbo::Point::new(0., 1.),
                kurbo::Point::new(1., 1.),
            ],
            vec![cherenkov::WorkingColor::WHITE; 4],
        )
        .expect("one patch, four vertices");
        let smooth = linear
            .clone()
            .interpolation(cherenkov::MeshColorInterpolation::Smoothstep);
        let mut a = std::collections::hash_map::DefaultHasher::new();
        let mut b = std::collections::hash_map::DefaultHasher::new();
        hash_paint(&mut a, &Paint::Mesh(linear));
        hash_paint(&mut b, &Paint::Mesh(smooth));
        assert_ne!(a.finish(), b.finish());
    }
}
