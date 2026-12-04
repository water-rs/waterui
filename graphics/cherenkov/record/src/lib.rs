//! The render-target-neutral recording layer of the Cherenkov 2D engine:
//! the drawing verbs ([`Draw`]), the recorders that accept them, the
//! [`DisplayList`] they produce, and the colour, shape, paint, style and
//! glyph types the commands carry.
//!
//! Nothing here knows an engine, a surface, a GPU or a shaper: a render
//! target that draws recorded content another way consumes a
//! [`DisplayList`] through its [`view`](DisplayList::view) and applies
//! [`SlotUpdate`]s as they arrive.
//!
//! - [`Picture::record`] records constants on any thread into an
//!   immutable, shareable [`Picture`].
//! - A live recorder — [`Recorder`], built by the installing target —
//!   accepts nami signals anywhere a value is accepted. A signal's later
//!   changes become [`SlotUpdate`]s that regenerate only the commands
//!   referencing it, and a change carrying an [`Animation`] animates the
//!   operand instead.
//! - A target drains [`Content::take_change`] for the [`ContentChange`] to
//!   apply: first the whole [`Picture`], then the changed slots.
//! - [`Recorder::region`] marks a part of a live recording that later
//!   records again, leaves or moves in place ([`Region`]); the target
//!   receives the changed commands as an [`Edit`], and every other slot
//!   keeps its subscription and any animation running on it.
//! - [`Content::record_layered`] opens a recording that may declare
//!   backdrop materials ([`material`]), which never enter a display list:
//!   the recording comes back split at each one for its host to realize.
#![expect(
    clippy::exhaustive_enums,
    reason = "publish = false: no semver surface until #2687 makes the crate publishable"
)]

pub mod animation;
pub mod backdrop;
pub mod color;
#[cfg(feature = "colr")]
pub mod colr;
pub mod content_effect;
pub mod display_list;
pub mod error;
pub mod frame;
pub mod glyph;
pub mod image;
pub mod material;
pub mod ops;
pub mod paint;
pub mod projective;
pub mod record;
pub mod region;
pub mod resource;
pub mod shape;
pub mod size;
pub mod style;
pub mod surface;
pub mod target;
pub mod text;
pub mod tree;
mod union_cap;
pub mod wgsl;

pub use kurbo;
/// Monotonic presentation clock: std on native, browser performance clock on wasm.
pub use web_time::Instant;

pub use crate::animation::{
    Animatable, Animation, AnimationTrack, CubicBezier, Curve, Decay, Easing, KeyframeAnimation,
    Keyframes, Lanes, Repeat, Spring, Timing, curve_value, decay_step, spring_step,
};
pub use crate::backdrop::{
    BackdropEffect, BackdropOuter, BackdropOuterError, BackdropSample, BackdropShaderEffect,
    BackdropShaderSource, BackdropSpec, BackdropUnion, BackdropUnionError, CaptureLevels,
    CaptureLevelsError, CapturePyramid, CaptureScale, CaptureScaleError, ColorMatrix, LevelRamp,
    LevelRampError, RecordingScale, RecordingScaleError, Refraction, Rim,
};
pub use crate::color::{
    Color, ColorSpace, DisplayP3, DynColor, LinearDisplayP3, LinearSrgb, Rec2020, Srgb,
    WorkingColor,
};
pub use crate::content_effect::{ContentShaderEffect, ContentShaderSource};
pub use crate::display_list::{
    Command, Dirty, DisplayList, DisplayListView, Edit, Operand, OperandKind, OperandRef, Operands,
    Picture, ScopeError, Slot, SlotUpdate, Splice, blends_within, translucent_within,
};
pub use crate::error::ResourceError;
pub use crate::frame::FrameRate;
pub use crate::glyph::{FontId, Glyph, GlyphRun, GlyphStyle};
pub use crate::image::{
    Astc4x4, Bc7, Etc2Rgba, Format, ImageColorSpace, ImageData, ImageFormat, ImageUpload, Rgba8,
    Rgba16F,
};
pub use crate::material::{
    BackdropMaterial, CaptureClass, ContainerRecipe, ContentShader, GroupMember, LayeredContent,
    MaterialCapture, MaterialEffect, MaterialGrouping, MaterialRegistry, MaterialRun,
    MaterialScope, MaterialShader, OuterExtent, OuterExtentError, UnionSmoothing,
    UnionSmoothingError,
};
pub use crate::ops::{
    AnimationOrigin, AnimationStart, Axis, BackdropId, ChangeSet, ContentOp, Install, KeyframeProp,
    LayerId, LayerKeyframes, LayerOp, Op, Prop, Retarget, SurfaceId, TrackOrigin, TrackStart,
};
pub use crate::paint::{
    ColorStop, Extend, ImageId, ImagePattern, Interpolation, LinearGradient,
    MeshColorInterpolation, MeshGradient, MeshGradientError, Paint, RadialGradient, Sampling,
    ShaderId, ShaderPaint, SweepGradient, TransformedPaint,
};
pub use crate::projective::{Projective, ProjectiveError};
pub use crate::record::{
    Animating, Binding, Content, ContentChange, ContentSpare, Draw, Fixed, Live, LiveOwner,
    Recorder, SampleFlag, SharedLive, StaticRecorder,
};
pub use crate::region::Region;
pub use crate::resource::{
    BackdropShaderId, ContentShaderId, ImageLimits, ImageStorage, ResourceId,
};
pub use crate::shape::{
    ContinuousRect, EvenOdd, FillRule, PATH_TOLERANCE, PathRef, Semantic, Shape, ShapeData,
};
pub use crate::size::LayoutSize;
pub use crate::style::{BlendMode, BlendSpace, FilterId, FilterSpace, Group, Shadow};
pub use crate::surface::{Layer, LayerContent, LayerEdit, LayerOwner, Shared, Transaction};
pub use crate::target::{BackdropSampling, GpuInstalls, ProjectiveLayers, Queue, Target};
pub use crate::text::TextLayoutId;
pub use crate::tree::{
    LayerAnimations, LayerNode, Realize, RunningTracks, SurfaceTree, TransformComponents,
    snap_animating,
};
pub use kurbo::Stroke;
