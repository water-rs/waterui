//! CPU-side instance data matching `shader.wgsl` byte for byte.

use bytemuck::{Pod, Zeroable};
use cherenkov::lowering::rounded_box::RoundedBox;

/// Fill a shape.
pub const KIND_FILL: u32 = 0;
/// Stroke via `coverage(outer) - coverage(inner)`.
pub const KIND_STROKE_OFFSET: u32 = 1;
/// Stroke via `coverage(d - hw) - coverage(d + hw)`.
pub const KIND_STROKE_DIST: u32 = 2;
/// A Gaussian-blurred rounded box.
pub const KIND_SHADOW: u32 = 3;
/// Coverage sampled from the glyph atlas.
pub const KIND_GLYPH: u32 = 4;
/// A device-space run of fully covered columns from a path strip.
pub const KIND_SPAN: u32 = 5;
/// An atlas cell with an explicit full-coverage horizontal interval.
/// Solid paint leaves `meta[2]` available for its two u16 column offsets.
pub const KIND_REGION: u32 = 6;
/// An opaque ellipse interior appended after a coverage-order pass's
/// painter ranges and drawn only by the opaque phase at the tier's
/// vertex count. `meta[3]`'s low bits hold the tier code (1: 16 sides,
/// 2: 32); `meta[2]` holds the painter instance index the
/// polygon stands for, so its depth tag lands four ulps above it.
pub const KIND_POLYGON: u32 = 7;
/// An analytic convex polygon (3 to 8 device-space vertices packed in
/// `shape` and `inner`, vertex count in `uv[0]`, positive signed area).
pub const KIND_CONVEX: u32 = 8;
/// An analytic stroked polyline (2 to 8 device-space vertices packed in
/// `shape` and `inner`, device half-width in `params[0]`, miter limit in
/// `uv[0]`, packed vertex/cap/join/closed flags in `uv[1]`).
pub const KIND_POLYLINE: u32 = 9;

/// A single colour.
pub const PAINT_SOLID: u32 = 0;
/// A linear gradient.
pub const PAINT_LINEAR: u32 = 1;
/// A two-point radial gradient.
pub const PAINT_RADIAL: u32 = 2;
/// A composite: sample the bound scratch texture at the device pixel.
pub const PAINT_TEXTURE: u32 = 3;
/// A sweep (conic) gradient.
pub const PAINT_SWEEP: u32 = 4;
/// An image sampled manually from the bound image texture.
pub const PAINT_IMAGE: u32 = 5;
/// Paint coordinates are mapped by the two stop-buffer entries immediately
/// preceding `first_stop`; lower bits keep the underlying paint kind.
pub const PAINT_TRANSFORMED: u32 = 1 << 16;
/// Bilinear mesh patches in the shared paint buffer.
pub const PAINT_MESH: u32 = 6;
/// A backdrop member composite with a per-member effect: bilinear sample
/// of the bound capture, then the effect from `meta[3]`'s low bits.
pub const PAINT_BACKDROP: u32 = 7;

/// A projective composite (#84): drawn only by the projective pipeline,
/// which samples the layer's local image through the inverse homography
/// in the three stop rows at `first_stop`.
pub const PAINT_PROJECTIVE: u32 = 8;
/// A premultiplied colour already stored in the pass's target space.
/// Internal to pass clears: it is written verbatim by the unblended
/// replacement pipeline, never converted or composited.
pub const PAINT_TARGET_PREMULTIPLIED: u32 = 9;

/// Effect kinds packed into `meta[3]`'s low byte of a `PAINT_BACKDROP`
/// instance (`param stop count << 8`, flags still `<< 24`).
pub const EFFECT_COLOR: u32 = 1;
/// [`EFFECT_COLOR`]'s sibling: displace the sample along the edge normal.
pub const EFFECT_REFRACTION: u32 = 2;
/// A registered backdrop effect shader.
pub const EFFECT_SHADER: u32 = 3;
/// A rim highlight additive on the sample inside the clip edge.
pub const EFFECT_RIM: u32 = 4;
/// No effect on a reduced-scale capture: the plain bilinear sample at
/// `p · s`, which a texel read cannot express.
pub const EFFECT_SAMPLE: u32 = 5;
/// A blur-level ramp over the clip's signed distance: the trilinear
/// `backdrop_sample_level` at `interior + (edge − interior)·t`.
pub const EFFECT_LEVEL: u32 = 6;
/// A registered content effect shader sampling an isolated layer scratch.
pub const EFFECT_CONTENT: u32 = 7;
/// Smooth colour weights; low 16 bits still identify the mesh paint kind.
pub const PAINT_MESH_SMOOTH: u32 = 1 << 17;

/// Clamp the edge colours.
pub const EXTEND_PAD: u32 = 0;
/// Repeat the range.
pub const EXTEND_REPEAT: u32 = 1;
/// Repeat the range mirrored.
pub const EXTEND_REFLECT: u32 = 2;
/// Transparent outside the range.
pub const EXTEND_NONE: u32 = 3;

/// Stops stored in the working space.
pub const INTERP_WORKING: u32 = 0;
/// Stops stored sRGB-encoded.
pub const INTERP_SRGB: u32 = 1;

/// The instance's clip fields are live.
pub const FLAG_HAS_CLIP: u32 = 1;
/// The stroke has an inner edge.
pub const FLAG_HAS_INNER: u32 = 2;
/// The clip carries a coverage mask sampled from the atlas.
pub const FLAG_HAS_MASK: u32 = 4;
/// The clip mask is sampled from the bound mask texture instead of the
/// atlas.
pub const FLAG_MASK_TEXTURE: u32 = 8;
/// A `PAINT_TEXTURE` source stores sRGB-encoded premultiplied pixels
/// (the pass's declared [`cherenkov::BlendSpace::SrgbEncoded`] space)
/// rather than linear ones; without it the texture is linear.
pub const FLAG_TEX_SRGB: u32 = 0x10;
/// A `PAINT_TEXTURE` composite blends in the source texture's space:
/// the destination converts into it, the result converts back. Set when
/// the isolated plane's storage space differs from the pass's.
pub const FLAG_BLEND_SRC: u32 = 0x20;
/// A `PAINT_BACKDROP` member draws against its group's union field: the
/// instance's clip carries the ancestors only, `uv.xy` bitcast holds the
/// record run's base `vec4` index and the member's index, and `params.x`
/// its `outer` extent. The ownership-weighted field replaces the
/// member's clip coverage for the composite.
pub const FLAG_UNION: u32 = 0x40;
/// A projective draw owns one half-open picture-texel cell.
pub const FLAG_PICTURE_TILE: u32 = 0x80;

/// Projected-area threshold in device px² above which a solid ellipse's
/// opaque interior is promoted from the inscribed octagon to a
/// 16-sided polygon; [`ELLIPSE_TIER32_MIN_AREA`] selects 32 sides above
/// it.
///
/// A regular n-gon inscribed in an ellipse misses
/// `1 − n·sin(2π/n)/(2π)` of its area — 9.97%, 2.55% and 0.64% at 8, 16
/// and 32 sides — and that crescent of fragments is replayed through
/// the boundary coverage solve instead of the one-instruction opaque
/// shader. With a boundary fragment costing roughly a few appended
/// vertices, the vertex-versus-fragment estimate places the 16-side
/// break-even near a few hundred device px² and the 32-side one near a
/// few thousand; the appended instance's CPU cost in `lower` (~250 Ir
/// on the Callgrind gate) shifts the joint estimate further up. These
/// initial values sit above it; final values come from device
/// measurements (#2540). Change them only here.
pub const ELLIPSE_TIER16_MIN_AREA: f64 = 4096.0;
/// See [`ELLIPSE_TIER16_MIN_AREA`].
pub const ELLIPSE_TIER32_MIN_AREA: f64 = 32768.0;

/// Bit offset of a composite's [`blend_code`] in `meta[3]` of a
/// `PAINT_TEXTURE` or `PAINT_PROJECTIVE` instance (eight bits wide; the
/// WGSL reads `(meta_.w >> 16u) & 0xffu`).
pub const BLEND_CODE_SHIFT: u32 = 16;

/// The [`blend_code`] a `PAINT_TEXTURE` or `PAINT_PROJECTIVE` instance's
/// `meta[3]` carries.
pub const fn composite_blend_code(meta: u32) -> u32 {
    (meta >> BLEND_CODE_SHIFT) & 0xff
}

/// The shader's blend-mode code for a [`cherenkov::BlendMode`]; `0` keeps the
/// fixed-function source-over composite. Matches `blend_mode` in the WGSL.
pub const fn blend_code(mode: cherenkov::BlendMode) -> u32 {
    match mode {
        cherenkov::BlendMode::Normal => 0,
        cherenkov::BlendMode::Multiply => 1,
        cherenkov::BlendMode::Screen => 2,
        cherenkov::BlendMode::Overlay => 3,
        cherenkov::BlendMode::Darken => 4,
        cherenkov::BlendMode::Lighten => 5,
        cherenkov::BlendMode::ColorDodge => 6,
        cherenkov::BlendMode::ColorBurn => 7,
        cherenkov::BlendMode::HardLight => 8,
        cherenkov::BlendMode::SoftLight => 9,
        cherenkov::BlendMode::Difference => 10,
        cherenkov::BlendMode::Exclusion => 11,
        cherenkov::BlendMode::Hue => 12,
        cherenkov::BlendMode::Saturation => 13,
        cherenkov::BlendMode::Color => 14,
        cherenkov::BlendMode::Luminosity => 15,
        cherenkov::BlendMode::Clear => 16,
        cherenkov::BlendMode::Src => 17,
        cherenkov::BlendMode::Dst => 18,
        cherenkov::BlendMode::DestOver => 19,
        cherenkov::BlendMode::SrcIn => 20,
        cherenkov::BlendMode::DestIn => 21,
        cherenkov::BlendMode::SrcOut => 22,
        cherenkov::BlendMode::DestOut => 23,
        cherenkov::BlendMode::SrcAtop => 24,
        cherenkov::BlendMode::DestAtop => 25,
        cherenkov::BlendMode::Xor => 26,
        cherenkov::BlendMode::PlusLighter => 27,
    }
}

/// A rounded box centred at the origin, mirroring the WGSL `Shape`.
///
/// `radii` are the corner radii along x in the order top-left, top-right,
/// bottom-right, bottom-left; the radius along y is `radius * aspect`.
/// `exponent` is the Lamé exponent of the corner curve: 2.0 for a circular
/// or elliptical corner, larger for a continuous corner.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable, PartialEq)]
pub struct Shape {
    /// Half extents of the box.
    pub half: [f32; 2],
    /// Corner radius aspect (y radius / x radius).
    pub aspect: f32,
    /// Lamé exponent of the corner curve; 0.0 means "none".
    pub exponent: f32,
    /// Corner radii along x: top-left, top-right, bottom-right, bottom-left.
    pub radii: [f32; 4],
}

impl Shape {
    /// A sharp box of half extents `half`.
    pub const fn rect(half: [f32; 2]) -> Self {
        Self {
            half,
            aspect: 1.0,
            exponent: 2.0,
            radii: [0.0; 4],
        }
    }
}

impl From<RoundedBox> for Shape {
    fn from(b: RoundedBox) -> Self {
        Self {
            half: b.half,
            aspect: b.aspect,
            exponent: b.exponent,
            radii: b.radii,
        }
    }
}

/// One instanced quad, mirroring the WGSL `Instance`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Instance {
    /// Local-to-device affine in `[0..6]`. A `PAINT_BACKDROP` span's bounds are
    /// device space; its affine is the member layer's transform.
    /// `[6]` bitcast holds the `Stop` base index for the 2-stop clip record when
    /// `FLAG_HAS_CLIP | FLAG_HAS_MASK` is set; `[7]` bitcast holds the `Stop`
    /// index for the 1-stop `(grad, grad2)` record when `has_grad_stop(paint)`
    /// is true.
    pub affine: [f32; 8],
    /// Quad rectangle `(x0, y0, x1, y1)`, local space except `KIND_GLYPH`
    /// `KIND_SPAN` and `KIND_REGION`, where it is a device-space rectangle.
    pub bounds: [f32; 4],
    /// The shape being drawn.
    pub shape: Shape,
    /// The inner shape of an offset stroke.
    pub inner: Shape,
    /// Straight-alpha working-space colour; `PAINT_TARGET_PREMULTIPLIED`:
    /// premultiplied target-space colour. `PAINT_BACKDROP`: x the
    /// member's recording scale (device pixels per logical pixel), yz the
    /// device origin of the backdrop copy when the member composites in
    /// the space the pass does not store (`FLAG_BLEND_SRC`); its alpha
    /// stays 0, so a member span is never an opaque span.
    pub color: [f32; 4],
    /// Glyph/cell: atlas cell origin in texels. zw: mask atlas cell origin.
    pub uv: [f32; 4],
    /// x: stroke half width or shadow sigma. y: opacity. zw: mask device
    /// origin.
    pub params: [f32; 4],
    /// `[kind, paint, first_stop, count | interp<<16 | extend<<20 | flags<<24]`.
    /// For `PAINT_IMAGE`: `extend_x | extend_y<<4 | sampling<<8 | flags<<24`
    /// (`sampling`: 0 nearest, 1 bilinear). For a blended `PAINT_TEXTURE`
    /// composite: `blend_code<<16 | flags<<24` (the low 16 bits are free
    /// there). For `PAINT_BACKDROP`: `effect_kind | stop_count<<8 |
    /// flags<<24`.
    /// For `KIND_REGION`, `first_stop` holds the full-column interval instead.
    /// For `KIND_POLYGON`, `first_stop` holds the source painter instance index.
    pub meta: [u32; 4],
}

impl Instance {
    /// An instance of `kind` with no paint resources.
    pub const fn new(kind: u32) -> Self {
        Self {
            affine: [0.0; 8],
            bounds: [0.0; 4],
            shape: Shape::rect([0.0; 2]),
            inner: Shape::rect([0.0; 2]),
            color: [0.0; 4],
            uv: [0.0; 4],
            params: [0.0, 1.0, 0.0, 0.0],
            meta: [kind, PAINT_SOLID, 0, 0],
        }
    }

    /// Sets the six local-to-device affine coefficients while preserving
    /// the clip/grad stop indices stored in `affine[6..8]`.
    #[inline]
    pub const fn set_affine_coeffs(&mut self, coeffs: [f32; 8]) {
        self.affine[0] = coeffs[0];
        self.affine[1] = coeffs[1];
        self.affine[2] = coeffs[2];
        self.affine[3] = coeffs[3];
        self.affine[4] = coeffs[4];
        self.affine[5] = coeffs[5];
    }

    /// Stores the `Stop` base index for the 2-stop clip record (`clip_inv`, `clip`).
    #[inline]
    pub const fn set_clip_stop(&mut self, stop: u32) {
        self.affine[6] = f32::from_bits(stop);
    }

    /// Reads the `Stop` base index for the 2-stop clip record.
    #[inline]
    pub const fn clip_stop(&self) -> u32 {
        self.affine[6].to_bits()
    }

    /// Stores the `Stop` index for the 1-stop `(grad, grad2)` record.
    #[inline]
    pub const fn set_grad_stop(&mut self, stop: u32) {
        self.affine[7] = f32::from_bits(stop);
    }

    /// Reads the `Stop` index for the 1-stop `(grad, grad2)` record.
    #[inline]
    pub const fn grad_stop(&self) -> u32 {
        self.affine[7].to_bits()
    }
}

/// Whether `paint` (`meta[1]`) reads `(grad, grad2)` from `stops[grad_stop]`.
#[inline]
pub const fn has_grad_stop(paint: u32) -> bool {
    matches!(
        paint & 0xffff,
        PAINT_LINEAR
            | PAINT_RADIAL
            | PAINT_TEXTURE
            | PAINT_SWEEP
            | PAINT_IMAGE
            | PAINT_BACKDROP
            | PAINT_PROJECTIVE
    )
}

/// Packs `(clip_inv, clip)` into two `Stop` records at the end of `stops`
/// and returns the base index.
#[inline]
pub fn push_clip_stops(stops: &mut Vec<Stop>, clip_inv: [f32; 8], clip: Shape) -> u32 {
    let idx = u32::try_from(stops.len()).expect("stop count fits u32");
    stops.push(Stop {
        color: [clip_inv[0], clip_inv[1], clip_inv[2], clip_inv[3]],
        offset: clip_inv[4],
        pad: [clip_inv[5], 0.0, 0.0],
    });
    stops.push(Stop {
        color: [clip.half[0], clip.half[1], clip.aspect, clip.exponent],
        offset: clip.radii[0],
        pad: [clip.radii[1], clip.radii[2], clip.radii[3]],
    });
    idx
}

/// Unpacks `(clip_inv, clip)` from two `Stop` records starting at `idx`.
#[inline]
pub const fn read_clip_stops(stops: &[Stop], idx: u32) -> ([f32; 8], Shape) {
    let base = idx as usize;
    let s0 = stops[base];
    let s1 = stops[base + 1];
    let clip_inv = [
        s0.color[0],
        s0.color[1],
        s0.color[2],
        s0.color[3],
        s0.offset,
        s0.pad[0],
        s0.pad[1],
        s0.pad[2],
    ];
    let clip = Shape {
        half: [s1.color[0], s1.color[1]],
        aspect: s1.color[2],
        exponent: s1.color[3],
        radii: [s1.offset, s1.pad[0], s1.pad[1], s1.pad[2]],
    };
    (clip_inv, clip)
}

/// Packs `(grad, grad2)` into one `Stop` record at the end of `stops`
/// and returns its index.
#[inline]
pub fn push_grad_stop(stops: &mut Vec<Stop>, grad: [f32; 4], grad2: [f32; 4]) -> u32 {
    let idx = u32::try_from(stops.len()).expect("stop count fits u32");
    stops.push(Stop {
        color: grad,
        offset: grad2[0],
        pad: [grad2[1], grad2[2], grad2[3]],
    });
    idx
}

/// Unpacks `(grad, grad2)` from one `Stop` record at `idx`.
#[inline]
pub const fn read_grad_stop(stops: &[Stop], idx: u32) -> ([f32; 4], [f32; 4]) {
    let s = stops[idx as usize];
    (s.color, [s.offset, s.pad[0], s.pad[1], s.pad[2]])
}

/// Compact 32-byte solid unscaled glyph quad mirroring `glyph_fast.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable, PartialEq)]
pub struct CompactGlyph {
    /// Device-space top-left origin plus optional bilinear subpixel shift
    /// `(x0 + fx, y0 + fy)` where `x0, y0` are exact integers and
    /// `fx, fy in [0, 255/256]` (`0.0` for discrete 4×4 subpixel-binned runs).
    pub pos: [f32; 2],
    /// Packed atlas texel origin: `x | (y << 16)`.
    pub atlas_xy: u32,
    /// Packed atlas cell extent: `w | (h << 16)`.
    pub atlas_wh: u32,
    /// Straight working-space colour.
    pub color: [f32; 4],
}

/// One gradient stop, mirroring the WGSL `Stop`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable, PartialEq)]
pub struct Stop {
    /// Straight-alpha colour in the interpolation space.
    pub color: [f32; 4],
    /// Position along the gradient, 0 to 1.
    pub offset: f32,
    /// Padding.
    pub pad: [f32; 3],
}

/// Per-pass constants, mirroring the WGSL `Globals`; one entry per pass
/// at a 256-byte stride behind a dynamic uniform offset.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Globals {
    /// Target size in pixels (the pass's region).
    pub size: [f32; 2],
    /// Device-space origin of the target region.
    pub origin: [f32; 2],
    /// The space the pass's target stores: `0` linear, `1` sRGB-encoded.
    pub space: u32,
    /// Padding to the uniform alignment.
    pub pad: u32,
    /// Device-space origin of the physical attachment grid.
    pub attachment_origin: [f32; 2],
}

/// Converts a kurbo affine into the shader's `[a, b, c, d, e, f, 0, 0]`.
#[expect(clippy::cast_possible_truncation, reason = "instance data is f32")]
pub const fn affine(transform: kurbo::Affine) -> [f32; 8] {
    let [c0, c1, c2, c3, c4, c5] = transform.as_coeffs();
    [
        c0 as f32, c1 as f32, c2 as f32, c3 as f32, c4 as f32, c5 as f32, 0.0, 0.0,
    ]
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use super::*;

    #[test]
    fn layouts_match_the_shader() {
        assert_eq!(size_of::<Instance>(), 176);
        assert_eq!(size_of::<CompactGlyph>(), 32);
        assert_eq!(size_of::<Shape>(), 32);
        assert_eq!(size_of::<Stop>(), 32);
        assert_eq!(size_of::<Globals>(), 32);
        assert_eq!(
            super::super::bindings::ENGINE_GROUP0[0].min_size,
            size_of::<Globals>() as u64
        );
    }
}
