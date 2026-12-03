//! Stage declarations: the shader functions a filter is made of.
//!
//! A stage is a snippet for the shared shader composer (`cherenkov-shader`):
//! WGSL source defining one function named `apply`.
//!
//! - A [`ColorStage`] maps a colour to a colour:
//!   `fn apply(color: vec4<f32>, params: Params, space: WorkingSpace) -> vec4<f32>`.
//! - A [`SpatialStage`] samples its input around a coordinate:
//!   `fn apply(input: texture_2d<f32>, input_point_sampler: sampler, uv: vec2<f32>, …) -> vec4<f32>`.
//!   The sampler's name declares its filter mode: `input_point_sampler` when
//!   the stage only fetches exact texels, `input_sampler` when it may bind a
//!   filtering sampler.
//!
//! `params` and `space` are optional, as are a spatial stage's `shape` and
//! `aux0`, `aux1`, … images. Colours are premultiplied, in the stage's
//! [`OperatingSpace`]. The members of the snippet's `Params` struct are fed,
//! in declaration order, by the stage's [`ParamSource`]s.

use crate::OperatingSpace;
use crate::filter::Filter;

/// Where one member of a snippet's `Params` struct takes its value from.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum ParamSource {
    /// The filter parameters starting at this index of the flattened
    /// [`Filter::Params`](crate::Filter::Params): one for an `f32` member, and
    /// `N` consecutive ones for a `vecN<f32>` member.
    Param(usize),
    /// A length member, sourced like [`Param`](Self::Param) but in points:
    /// the value the member receives is the parameter scaled by the frame's
    /// `EffectInput::length_scale` — the host's display scale — so a radius
    /// or offset declared in points lands on the shader in device pixels.
    Length(usize),
    /// One coefficient of a 6-float affine frame `[a, b, c, d, e, f]`
    /// (`x' = a·x + c·y + e`, `y' = b·x + d·y + f`) starting at `base` in the
    /// flattened [`Filter::Params`](crate::Filter::Params). The executor
    /// left-composes `EffectInput::transform` onto the 6-float affine
    /// (`transform · frame`) before the shader sees it, carrying a frame
    /// declared in layer-local coordinates into the filter's input pixels.
    Frame {
        /// Starting index of the six affine coefficients `[a, b, c, d, e, f]`.
        base: usize,
        /// Which coefficient (`0..6`) this shader parameter reads.
        component: u8,
    },
    /// A constant. The composer specializes it into the shader, so it costs
    /// no uniform space. Its length is the member's component count.
    Constant(&'static [f32]),
}

/// Which representation of the filtered content's shape a spatial stage
/// reads through the snippet's `shape` argument.
///
/// The shape is the coverage of the filter's input — its alpha — whichever
/// stage of the chain reads it, so a stage after a blur still sees the
/// content's outline rather than the blurred one. Both representations have
/// the input's size and are read with `textureLoad`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ShapeInput {
    /// The signed distance, in pixels, to the contour where the input's
    /// alpha is one half: negative inside, in the red channel. An input
    /// with nothing covered is farther than any distance the field holds
    /// everywhere.
    Sdf,
    /// The input's coverage, in the alpha channel: the filter's input
    /// itself.
    Mask,
}

/// What an auxiliary image argument (`aux0`, `aux1`, …) of a spatial stage
/// binds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AuxSource {
    /// Image `n` of the filter's own [`Filter::visit_images`](crate::Filter::visit_images):
    /// CPU data uploaded at its native precision, or a GPU texture bound in
    /// place.
    Image(usize),
    /// Image `n` of the filter's own [`Filter::visit_images`](crate::Filter::visit_images),
    /// which must be a caller-provided GPU texture — CPU data does not
    /// satisfy it. The texture is bound at its native format, which must
    /// sample as `texture_2d<f32>`.
    Texture(usize),
    /// The input of the immediately preceding stage, which must be a spatial
    /// stage of the same filter. A two-pass filter uses this to read the
    /// image its first pass started from (bloom compositing its glow onto the
    /// original, for example).
    PreviousStageInput,
}

/// A colour stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorStage {
    /// The snippet name, used in diagnostics and generated identifiers.
    pub name: &'static str,
    /// The WGSL source of the snippet (its `f32` variant).
    pub source: &'static str,
    /// One source per member of the snippet's `Params` struct, in order.
    pub params: &'static [ParamSource],
    /// The colour space the stage operates in.
    pub space: OperatingSpace,
}

/// A spatial stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialStage {
    /// The snippet name, used in diagnostics and generated identifiers.
    pub name: &'static str,
    /// The WGSL source of the snippet (its `f32` variant).
    pub source: &'static str,
    /// Optional half-precision colour variant; parameters and coordinates stay f32.
    pub source_f16: Option<&'static str>,
    /// One source per member of the snippet's `Params` struct, in order.
    pub params: &'static [ParamSource],
    /// The colour space the stage operates in.
    pub space: OperatingSpace,
    /// The clip-shape representation the snippet's `shape` argument reads;
    /// `None` exactly when the snippet takes no `shape`.
    pub shape: Option<ShapeInput>,
    /// What each auxiliary image argument binds, `aux0` first.
    pub aux: &'static [AuxSource],
}

/// A stage reported by a filter, with the offsets that place its indices.
///
/// The offsets position the stage's [`ParamSource::Param`] and
/// [`AuxSource::Image`]/[`AuxSource::Texture`] indices within the flattened
/// parameters and images of the filter being collected.
#[derive(Debug)]
pub struct Placed<S: 'static> {
    /// The stage declaration.
    pub stage: &'static S,
    /// Added to every [`ParamSource::Param`] index.
    pub param_base: usize,
    /// Added to every [`AuxSource::Image`] and [`AuxSource::Texture`] index.
    pub image_base: usize,
}

impl<S: 'static> Placed<S> {
    /// A stage of the filter being collected itself, at offset zero.
    #[must_use]
    pub const fn new(stage: &'static S) -> Self {
        Self {
            stage,
            param_base: 0,
            image_base: 0,
        }
    }

    /// The same stage, shifted by further offsets.
    #[must_use]
    pub const fn shifted(self, params: usize, images: usize) -> Self {
        Self {
            stage: self.stage,
            param_base: self.param_base + params,
            image_base: self.image_base + images,
        }
    }
}

impl<S: 'static> Clone for Placed<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: 'static> Copy for Placed<S> {}

/// Sink for the stages reported by [`Filter::collect_stages`](crate::Filter::collect_stages).
pub trait StageCollector {
    /// Records a colour stage.
    fn color(&mut self, stage: Placed<ColorStage>);

    /// Records a spatial stage.
    fn spatial(&mut self, stage: Placed<SpatialStage>);
}

/// Visits every parameter index `filter`'s stages declare a
/// [`ParamSource::Length`].
///
/// The indices are into the flattened [`Filter::Params`](crate::Filter::Params):
/// the values an executor scales from points into device pixels before any
/// consumer reads them. An index several stages share — a two-pass blur's
/// halves reading one radius — is visited once per declaration.
pub fn visit_lengths<F: Filter>(filter: &F, visit: impl FnMut(usize)) {
    struct Lengths<V>(V);

    impl<V: FnMut(usize)> Lengths<V> {
        fn collect(&mut self, params: &[ParamSource], param_base: usize) {
            for source in params {
                if let ParamSource::Length(offset) = source {
                    (self.0)(param_base + offset);
                }
            }
        }
    }

    impl<V: FnMut(usize)> StageCollector for Lengths<V> {
        fn color(&mut self, stage: Placed<ColorStage>) {
            self.collect(stage.stage.params, stage.param_base);
        }

        fn spatial(&mut self, stage: Placed<SpatialStage>) {
            self.collect(stage.stage.params, stage.param_base);
        }
    }

    filter.collect_stages(&mut Lengths(visit));
}

/// The identity 2D affine `[a, b, c, d, e, f]` (`x' = x`, `y' = y`).
pub const IDENTITY_AFFINE: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// Left-composes two 2D affines `[a, b, c, d, e, f]` (`lhs · rhs`), applying
/// `rhs` first and then `lhs`.
#[must_use]
#[cfg_attr(
    feature = "std",
    expect(
        clippy::suboptimal_flops,
        reason = "filtrate-core supports no_std where f32::mul_add is unavailable"
    )
)]
pub const fn compose_affine(lhs: [f32; 6], rhs: [f32; 6]) -> [f32; 6] {
    [
        lhs[0] * rhs[0] + lhs[2] * rhs[1],
        lhs[1] * rhs[0] + lhs[3] * rhs[1],
        lhs[0] * rhs[2] + lhs[2] * rhs[3],
        lhs[1] * rhs[2] + lhs[3] * rhs[3],
        lhs[0] * rhs[4] + lhs[2] * rhs[5] + lhs[4],
        lhs[1] * rhs[4] + lhs[3] * rhs[5] + lhs[5],
    ]
}

/// Visits the starting flattened-parameter index of every 6-float affine frame
/// (`ParamSource::Frame`) declared by `filter`'s stages.
///
/// The indices are into the flattened [`Filter::Params`](crate::Filter::Params):
/// the six consecutive values `[base..base + 6]` an executor left-composes
/// with the frame's `EffectInput::transform` before any consumer reads them.
/// A frame declared across six scalar members or shared by multiple stages may
/// be visited multiple times; callers should sort and deduplicate the bases.
pub fn visit_frames<F: Filter>(filter: &F, visit: impl FnMut(usize)) {
    struct Frames<V>(V);

    impl<V: FnMut(usize)> Frames<V> {
        fn collect(&mut self, params: &[ParamSource], param_base: usize) {
            for source in params {
                if let ParamSource::Frame { base, component: 0 } = source {
                    (self.0)(param_base + base);
                }
            }
        }
    }

    impl<V: FnMut(usize)> StageCollector for Frames<V> {
        fn color(&mut self, stage: Placed<ColorStage>) {
            self.collect(stage.stage.params, stage.param_base);
        }

        fn spatial(&mut self, stage: Placed<SpatialStage>) {
            self.collect(stage.stage.params, stage.param_base);
        }
    }

    filter.collect_stages(&mut Frames(visit));
}

/// One link of a filter chain, as a backend sees it: the concrete filter,
/// erased so it can be downcast, and the offsets that place its parameter
/// and image indices in the flattened chain.
#[derive(Clone, Copy)]
pub struct FilterLink<'a> {
    filter: &'a dyn core::any::Any,
    /// The index of this link's first value in the chain's flattened params.
    pub param_base: usize,
    /// The index of this link's first image in the chain's flattened images.
    pub image_base: usize,
}

impl<'a> FilterLink<'a> {
    /// A link at offset zero: the filter's own parameters and images.
    #[must_use]
    pub const fn new<F: Filter>(filter: &'a F) -> Self {
        Self {
            filter,
            param_base: 0,
            image_base: 0,
        }
    }

    /// The same link, shifted by further offsets.
    #[must_use]
    pub const fn shifted(self, params: usize, images: usize) -> Self {
        Self {
            filter: self.filter,
            param_base: self.param_base + params,
            image_base: self.image_base + images,
        }
    }

    /// The link as `&F` when this link is a filter of that type.
    #[must_use]
    pub fn downcast_ref<F: Filter>(&self) -> Option<&'a F> {
        self.filter.downcast_ref()
    }
}

impl core::fmt::Debug for FilterLink<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FilterLink")
            .field("param_base", &self.param_base)
            .field("image_base", &self.image_base)
            .finish_non_exhaustive()
    }
}

/// Sink for the links reported by [`Filter::visit_links`](crate::Filter::visit_links).
pub trait LinkVisitor {
    /// Records one link of the chain, in application order.
    fn link(&mut self, link: FilterLink<'_>);
}
