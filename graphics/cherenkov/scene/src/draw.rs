use serde::{Deserialize, Serialize};

use crate::{Color, ColorSpace, ResourceHash, SceneError, Shape};
use kurbo::{Affine, Point, Rect};

/// How a fill decides coverage: the winding rule or parity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FillRule {
    /// The default non-zero winding rule.
    #[default]
    NonZero,
    /// The even-odd parity rule.
    EvenOdd,
}

/// How source pixels combine with the destination.
///
/// The first 16 variants are the separable and non-separable blend modes of
/// W3C Compositing and Blending Level 1 (all composed source-over). The
/// remaining variants are the other Porter-Duff compositing operators and
/// plus-lighter, needed to express every `COLRv1` `PaintComposite` mode.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum BlendMode {
    /// Plain source-over compositing.
    #[default]
    Normal,
    /// Separable modes.
    Multiply,
    /// Screen.
    Screen,
    /// Overlay.
    Overlay,
    /// Darken.
    Darken,
    /// Lighten.
    Lighten,
    /// Colour dodge.
    ColorDodge,
    /// Colour burn.
    ColorBurn,
    /// Hard light.
    HardLight,
    /// Soft light.
    SoftLight,
    /// Difference.
    Difference,
    /// Exclusion.
    Exclusion,
    /// Non-separable (colour-component) modes.
    Hue,
    /// Saturation.
    Saturation,
    /// Colour.
    Color,
    /// Luminosity.
    Luminosity,
    /// Porter-Duff compositing operators and plus-lighter (`COLRv1`
    /// `PaintComposite` modes).
    /// Both source and destination are cleared.
    Clear,
    /// The source replaces the destination.
    Src,
    /// The destination replaces the source (source discarded).
    Dst,
    /// The destination is placed over the source.
    DestOver,
    /// The parts of the source that overlap the destination.
    SrcIn,
    /// The parts of the destination that overlap the source.
    DestIn,
    /// The parts of the source outside the destination.
    SrcOut,
    /// The parts of the destination outside the source.
    DestOut,
    /// The parts of the source overlapping the destination replace it.
    SrcAtop,
    /// The parts of the destination overlapping the source replace it.
    DestAtop,
    /// The non-overlapping regions of source and destination.
    Xor,
    /// Source and destination are summed without clamping (`COLRv1`'s `Plus`
    /// mode — unlike the CSS `plus-darker`, the sum is not clamped).
    PlusLighter,
}

impl BlendMode {
    /// Every blend/composite mode, for adapters claiming them all.
    pub const ALL: [Self; 28] = [
        Self::Normal,
        Self::Multiply,
        Self::Screen,
        Self::Overlay,
        Self::Darken,
        Self::Lighten,
        Self::ColorDodge,
        Self::ColorBurn,
        Self::HardLight,
        Self::SoftLight,
        Self::Difference,
        Self::Exclusion,
        Self::Hue,
        Self::Saturation,
        Self::Color,
        Self::Luminosity,
        Self::Clear,
        Self::Src,
        Self::Dst,
        Self::DestOver,
        Self::SrcIn,
        Self::DestIn,
        Self::SrcOut,
        Self::DestOut,
        Self::SrcAtop,
        Self::DestAtop,
        Self::Xor,
        Self::PlusLighter,
    ];
}

/// The space a [`crate::Group`] blends and its members composite in.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum BlendSpace {
    /// Premultiplied linear working-space values.
    #[default]
    Linear,
    /// sRGB-encoded values, for web compatibility.
    SrgbEncoded,
}

/// Edge behaviour of a gradient or image pattern outside its domain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Extend {
    /// Clamp to the edge colour (pad).
    #[default]
    Pad,
    /// Repeat the gradient period.
    Repeat,
    /// Mirror the gradient period.
    Reflect,
    /// Transparent outside the domain.
    None,
}

/// Texture sampling quality.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sampling {
    /// Nearest-neighbour sampling.
    Nearest,
    /// Bilinear interpolation.
    #[default]
    Bilinear,
}

/// A colour stop of a gradient.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradientStop {
    /// Position along the gradient domain, normally `0.0..=1.0`.
    pub offset: f32,
    /// The stop colour; stops may mix colour spaces.
    pub color: Color,
}

/// A linear gradient from `start` to `end`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinearGradient {
    /// Line start (the `t = 0` point).
    pub start: Point,
    /// Line end (the `t = 1` point).
    pub end: Point,
    /// Colour stops, sorted by offset.
    pub stops: Vec<GradientStop>,
    /// Behaviour outside `[start, end]`.
    pub extend: Extend,
    /// The space stops are interpolated in.
    pub interpolation: ColorSpace,
}

/// A two-point ("focal") radial gradient: the interpolated circle moves from
/// `(center0, r0)` at `t = 0` to `(center1, r1)` at `t = 1`.
///
/// The parameter at a point is the largest `t` whose interpolated circle
/// passes through it with a non-negative radius `r0 + t·(r1 - r0)`; a point
/// with no such `t` is transparent. With `r0 > r1` the gradient runs inward.
/// Identical circles (`|center1 - center0|² < 1e-12` and `|r1 - r0| < 1e-12`)
/// are the limit `t = -∞` on and inside the circle and `t = +∞` outside: a
/// hard edge under [`Extend::Pad`], transparent under [`Extend::None`], and
/// an invalid paint under [`Extend::Repeat`] and [`Extend::Reflect`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RadialGradient {
    /// Centre of the start circle.
    pub center0: Point,
    /// Radius of the start circle (may be `0` for a focal point).
    pub r0: f64,
    /// Centre of the end circle.
    pub center1: Point,
    /// Radius of the end circle.
    pub r1: f64,
    /// Colour stops, sorted by offset.
    pub stops: Vec<GradientStop>,
    /// Behaviour outside the domain.
    pub extend: Extend,
    /// The space stops are interpolated in.
    pub interpolation: ColorSpace,
}

impl RadialGradient {
    /// Whether the start and end circles are identical: `dc·dc < 1e-12` and
    /// `|dr| < 1e-12`. Such a gradient is a hard edge at `r0` and has no
    /// repeat or reflect form.
    #[must_use]
    pub fn has_identical_circles(&self) -> bool {
        let (dcx, dcy) = (
            self.center1.x - self.center0.x,
            self.center1.y - self.center0.y,
        );
        dcy.mul_add(dcy, dcx * dcx) < 1e-12 && (self.r1 - self.r0).abs() < 1e-12
    }
}

/// A sweep (conical) gradient rotating around `center` from `start_angle` to
/// `end_angle` in radians (clockwise, matching screen coordinates).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SweepGradient {
    /// Centre of rotation.
    pub center: Point,
    /// Angle where `t = 0`, radians.
    pub start_angle: f64,
    /// Angle where `t = 1`, radians.
    pub end_angle: f64,
    /// Colour stops, sorted by offset.
    pub stops: Vec<GradientStop>,
    /// Behaviour outside the angular domain.
    pub extend: Extend,
    /// The space stops are interpolated in.
    pub interpolation: ColorSpace,
}

/// Primaries and transfer of an image resource.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum ImageColorSpace {
    /// sRGB primaries and transfer function.
    #[default]
    Srgb,
    /// Display P3 primaries with the sRGB transfer function.
    DisplayP3,
    /// Linear-light sRGB primaries.
    LinearSrgb,
    /// Linear-light Display P3 — the suite's working space.
    LinearP3,
}

/// The block-compressed RGBA encodings accepted by image resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageCompression {
    /// ASTC LDR, 4×4 texels per 16-byte block.
    Astc4x4,
    /// BC7, 4×4 texels per 16-byte block.
    Bc7,
    /// ETC2 RGB plus EAC alpha, 4×4 texels per 16-byte block.
    Etc2Rgba,
}

impl ImageCompression {
    /// Encoded byte length, or `None` when dimensions exceed the address space.
    #[must_use]
    pub const fn byte_len(self, width: u32, height: u32) -> Option<usize> {
        let (block_width, block_height, block_bytes) = match self {
            Self::Astc4x4 | Self::Bc7 | Self::Etc2Rgba => (4, 4, 16),
        };
        let Some(blocks) = (width as usize)
            .div_ceil(block_width)
            .checked_mul((height as usize).div_ceil(block_height))
        else {
            return None;
        };
        blocks.checked_mul(block_bytes)
    }
}

/// How an image resource's bytes decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "encoding", rename_all = "kebab-case")]
pub enum ImageEncoding {
    /// An 8-bit PNG with the sRGB transfer curve in `color_space`'s
    /// primaries (`Srgb` or `DisplayP3`).
    Png {
        /// The encoded primaries.
        #[serde(default)]
        color_space: ImageColorSpace,
    },
    /// Raw little-endian IEEE half floats, `width * height * 4` channels,
    /// straight alpha, linear light in `color_space`'s primaries
    /// (`LinearSrgb` or `LinearP3`).
    Rgba16F {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// The encoded primaries.
        color_space: ImageColorSpace,
    },
    /// Raw 4×4 compressed blocks in row-major block order.
    BlockCompressed {
        /// Compression encoding.
        format: ImageCompression,
        /// Logical width, excluding partial-block padding.
        width: u32,
        /// Logical height, excluding partial-block padding.
        height: u32,
        /// Encoded transfer function and primaries.
        color_space: ImageColorSpace,
        /// RGB is multiplied by alpha in the encoded space.
        premultiplied: bool,
    },
}

impl Default for ImageEncoding {
    fn default() -> Self {
        Self::Png {
            color_space: ImageColorSpace::Srgb,
        }
    }
}

impl ImageEncoding {
    /// `true` for the default encoding (8-bit sRGB PNG).
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Rejects an encoding/colour-space combination that cannot decode.
    ///
    /// # Errors
    /// [`SceneError::InvalidImageEncoding`] on an incompatible pair or a
    /// zero dimension.
    pub const fn validate(&self) -> Result<(), SceneError> {
        match *self {
            Self::Png {
                color_space: ImageColorSpace::Srgb | ImageColorSpace::DisplayP3,
            } => Ok(()),
            Self::Rgba16F {
                width,
                height,
                color_space: ImageColorSpace::LinearSrgb | ImageColorSpace::LinearP3,
            } if width > 0 && height > 0 => Ok(()),
            Self::BlockCompressed {
                format,
                width,
                height,
                ..
            } if width > 0 && height > 0 && format.byte_len(width, height).is_some() => Ok(()),
            _ => Err(SceneError::InvalidImageEncoding(*self)),
        }
    }
}

/// An image pattern paint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImagePaint {
    /// BLAKE3 hash of the image blob in `resources/`.
    pub image: ResourceHash,
    /// How the blob's bytes decode (default: 8-bit sRGB PNG).
    #[serde(default, skip_serializing_if = "ImageEncoding::is_default")]
    pub encoding: ImageEncoding,
    /// Maps pattern space into the paint's user space.
    pub transform: Affine,
    /// Horizontal edge behaviour.
    pub extend_x: Extend,
    /// Vertical edge behaviour.
    pub extend_y: Extend,
    /// Sampling quality.
    pub sampling: Sampling,
}

/// The weights used to interpolate mesh vertex colours in premultiplied
/// linear Display P3. Geometry and patch ownership are unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MeshColorInterpolation {
    /// Bilinear colour weights, matching the existing mesh contract.
    #[default]
    Linear,
    /// Apply `t*t*(3-2*t)` independently to each patch coordinate before
    /// interpolating colours. Endpoint derivatives are zero.
    Smoothstep,
}

impl MeshColorInterpolation {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde skip_serializing_if requires a borrowed value"
    )]
    const fn is_linear(&self) -> bool {
        matches!(self, Self::Linear)
    }
}

/// A mesh gradient's fields before its grid is validated: the form it
/// deserializes from, so that captured scenes cannot bypass the invariants.
#[derive(Deserialize)]
struct MeshGradientData {
    columns: u32,
    rows: u32,
    points: Vec<Point>,
    colors: Vec<Color>,
    #[serde(default, skip_serializing_if = "MeshColorInterpolation::is_linear")]
    interpolation: MeshColorInterpolation,
}

/// Why a mesh gradient's grid is malformed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MeshGradientError {
    /// Grid dimensions overflow addressable storage.
    #[error("mesh grid exceeds addressable storage")]
    GridOverflow,
    /// The grid has no patch.
    #[error("a mesh gradient needs at least one patch, got {columns} x {rows}")]
    Empty {
        /// Patches per row.
        columns: u32,
        /// Patches per column.
        rows: u32,
    },
    /// A per-vertex list does not hold one entry per grid vertex.
    #[error("a mesh gradient needs one {list} per grid vertex: {vertices} vertices, {len} entries")]
    VertexCount {
        /// Which list: points or colours.
        list: &'static str,
        /// Vertices in the grid.
        vertices: usize,
        /// Entries in the list.
        len: usize,
    },
}

impl<'de> Deserialize<'de> for MeshGradient {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let MeshGradientData {
            columns,
            rows,
            points,
            colors,
            interpolation,
        } = MeshGradientData::deserialize(deserializer)?;
        Self::new(columns, rows, points, colors)
            .map(|mesh| mesh.interpolation(interpolation))
            .map_err(serde::de::Error::custom)
    }
}

/// A mesh gradient: a grid of `columns` × `rows` patches whose corner points
/// carry colours, interpolated across each patch.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MeshGradient {
    columns: u32,
    rows: u32,
    points: Vec<Point>,
    colors: Vec<Color>,
    #[serde(default, skip_serializing_if = "MeshColorInterpolation::is_linear")]
    interpolation: MeshColorInterpolation,
}

impl MeshGradient {
    /// Creates a mesh gradient. `points` and `colors` list the
    /// `(columns + 1) × (rows + 1)` grid vertices row by row.
    ///
    /// # Errors
    ///
    /// Returns [`MeshGradientError`] when the grid is empty, its vertex
    /// count overflows addressable storage, or either list does not hold
    /// one entry per vertex.
    pub fn new(
        columns: u32,
        rows: u32,
        points: Vec<Point>,
        colors: Vec<Color>,
    ) -> Result<Self, MeshGradientError> {
        if columns == 0 || rows == 0 {
            return Err(MeshGradientError::Empty { columns, rows });
        }
        let vertices = usize::try_from(columns)
            .ok()
            .and_then(|n| n.checked_add(1))
            .zip(usize::try_from(rows).ok().and_then(|n| n.checked_add(1)))
            .and_then(|(columns, rows)| columns.checked_mul(rows))
            .ok_or(MeshGradientError::GridOverflow)?;
        for (list, len) in [("point", points.len()), ("colour", colors.len())] {
            if len != vertices {
                return Err(MeshGradientError::VertexCount {
                    list,
                    vertices,
                    len,
                });
            }
        }
        Ok(Self {
            columns,
            rows,
            points,
            colors,
            interpolation: MeshColorInterpolation::Linear,
        })
    }

    /// Selects the colour weights without changing the mesh geometry.
    #[must_use]
    pub const fn interpolation(mut self, mode: MeshColorInterpolation) -> Self {
        self.interpolation = mode;
        self
    }

    /// The selected colour interpolation mode.
    #[must_use]
    pub const fn interpolation_mode(&self) -> MeshColorInterpolation {
        self.interpolation
    }

    /// Patches per row.
    #[must_use]
    pub const fn columns(&self) -> u32 {
        self.columns
    }

    /// Patches per column.
    #[must_use]
    pub const fn rows(&self) -> u32 {
        self.rows
    }

    /// Grid vertices, row by row.
    #[must_use]
    pub fn points(&self) -> &[Point] {
        &self.points
    }

    /// Vertex colours, row by row.
    #[must_use]
    pub fn colors(&self) -> &[Color] {
        &self.colors
    }
}

/// A paint: what covers the inside of a shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Paint {
    /// Maps paint coordinates into shape space without transforming geometry.
    Transformed {
        /// The underlying paint.
        paint: Box<Self>,
        /// Paint-to-shape transform, finite and invertible.
        transform: Affine,
    },
    /// A solid colour.
    Solid(Color),
    /// A linear gradient.
    Linear(LinearGradient),
    /// A two-point radial gradient.
    Radial(RadialGradient),
    /// A sweep gradient.
    Sweep(SweepGradient),
    /// Bilinear patches with premultiplied working-space vertex colours.
    Mesh(MeshGradient),
    /// An image pattern.
    Image(ImagePaint),
    /// A user WGSL shader.
    Shader(ShaderPaint),
}

/// A shader paint: a WGSL fragment `main` composed after the engine's paint
/// prelude (`cherenkov::wgsl::paint_module`), returning premultiplied linear
/// Display P3.
///
/// It is only a fill's own paint. The shader covers the filled shape's
/// bounding box in its user space: its `uv` input runs over `[0, 1]²`
/// across it, its `uniforms.time` is `0` and its `params` hold
/// [`ShaderPaint::params`] packed four per `vec4`, zero-filled. A shader
/// whose output depends on `position` or `uniforms.resolution` depends on
/// the texture an engine renders it into, which the scene does not fix.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShaderPaint {
    /// The fragment source, without the prelude.
    pub source: String,
    /// The `params` values, at most [`ShaderPaint::MAX_PARAMS`].
    pub params: Vec<f64>,
}

impl ShaderPaint {
    /// The number of floats the prelude's `params` array holds.
    pub const MAX_PARAMS: usize = 64;
}

impl From<Color> for Paint {
    fn from(color: Color) -> Self {
        Self::Solid(color)
    }
}

/// A stroke style: width, joins, caps and dashes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrokeStyle {
    /// Stroke width in user-space pixels.
    pub width: f64,
    /// Segment joins.
    pub join: kurbo::Join,
    /// Miter limit for miter joins.
    pub miter_limit: f64,
    /// Cap for the start of open subpaths.
    pub start_cap: kurbo::Cap,
    /// Cap for the end of open subpaths.
    pub end_cap: kurbo::Cap,
    /// Alternating on/off dash lengths (empty = solid).
    pub dash_pattern: Vec<f64>,
    /// Offset of the first dash.
    pub dash_offset: f64,
}

impl Default for StrokeStyle {
    fn default() -> Self {
        Self {
            width: 1.0,
            join: kurbo::Join::Miter,
            miter_limit: 4.0,
            start_cap: kurbo::Cap::Butt,
            end_cap: kurbo::Cap::Butt,
            dash_pattern: Vec::new(),
            dash_offset: 0.0,
        }
    }
}

impl From<&StrokeStyle> for kurbo::Stroke {
    fn from(s: &StrokeStyle) -> Self {
        Self::new(s.width)
            .with_join(s.join)
            .with_miter_limit(s.miter_limit)
            .with_caps(kurbo::Cap::Butt)
            .with_start_cap(s.start_cap)
            .with_end_cap(s.end_cap)
            .with_dashes(s.dash_offset, s.dash_pattern.clone())
    }
}

/// One positioned glyph of a [`GlyphRun`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Glyph {
    /// The glyph id in the font.
    pub id: u32,
    /// Pen-relative x position.
    pub x: f32,
    /// Pen-relative y position.
    pub y: f32,
    /// Per-glyph transform about its origin, applied after the font-size
    /// scale and before the glyph position (for example an upright glyph
    /// in vertical CJK text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<kurbo::Affine>,
}

/// A normalized variation coordinate of a variable font.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormalizedCoord {
    /// The four-character axis tag, e.g. `"wght"`.
    pub tag: String,
    /// The normalized axis value.
    pub value: f32,
}

/// A shaped run of glyphs in one font and style.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlyphRun {
    /// BLAKE3 hash of the font blob in `resources/`.
    pub font: ResourceHash,
    /// Font index within a TrueType/OpenType collection (`0` for single fonts).
    pub font_index: u32,
    /// Font size in pixels.
    pub size: f32,
    /// Normalized variation coordinates.
    pub normalized_coords: Vec<NormalizedCoord>,
    /// Positioned glyphs (pen-relative).
    pub glyphs: Vec<Glyph>,
    /// Stroke outlines in run units; absent means filled glyphs. Enclosing
    /// transforms apply after expansion, exactly as for stroked paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke: Option<StrokeStyle>,
    /// The paint used for all glyphs in the run.
    pub paint: Paint,
}

/// A draw command: one item in a layer's ordered item list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Draw {
    /// Fill a shape.
    Fill {
        /// The shape.
        shape: Shape,
        /// The fill rule.
        rule: FillRule,
        /// The paint.
        paint: Paint,
    },
    /// Stroke a shape's outline.
    Stroke {
        /// The shape.
        shape: Shape,
        /// The stroke style.
        stroke: StrokeStyle,
        /// The paint.
        paint: Paint,
    },
    /// A drop shadow: the shape's coverage blurred and offset, in `color`.
    Shadow {
        /// The shape producing the shadow.
        shape: Shape,
        /// Gaussian blur standard deviation in pixels.
        blur_sigma: f64,
        /// Spread radius in shape-local units before the blur.
        #[serde(default)]
        spread: f64,
        /// Shadow offset in pixels.
        offset: [f64; 2],
        /// Shadow colour.
        color: Color,
    },
    /// A shaped glyph run.
    Glyphs(GlyphRun),
    /// An image drawn into a destination rectangle.
    Image {
        /// BLAKE3 hash of the image blob in `resources/`.
        image: ResourceHash,
        /// How the blob's bytes decode (default: 8-bit sRGB PNG).
        #[serde(default, skip_serializing_if = "ImageEncoding::is_default")]
        encoding: ImageEncoding,
        /// Destination rectangle in user space.
        dst: Rect,
        /// Sampling quality.
        sampling: Sampling,
    },
}

#[cfg(test)]
mod mesh_overflow_tests {
    #[test]
    fn overflowing_grid_is_rejected_before_vertex_access() {
        let error = super::MeshGradient::new(u32::MAX, u32::MAX, vec![], vec![])
            .expect_err("unaddressable grid");
        assert_eq!(error, super::MeshGradientError::GridOverflow);
    }

    #[test]
    fn a_malformed_grid_is_an_error() {
        assert_eq!(
            super::MeshGradient::new(0, 1, vec![], vec![]),
            Err(super::MeshGradientError::Empty {
                columns: 0,
                rows: 1
            })
        );
        assert_eq!(
            super::MeshGradient::new(1, 1, vec![], vec![]),
            Err(super::MeshGradientError::VertexCount {
                list: "point",
                vertices: 4,
                len: 0
            })
        );
    }
}
