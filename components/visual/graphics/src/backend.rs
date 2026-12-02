//! The contract a backend implements to realize this crate's leaves.
//!
//! Nothing here is for application code. A backend — Apple, Hydrolysis, or
//! one in its own repository — realizes the canvas, shader-paint, GPU and
//! filter leaves as native views, registers the resources their recordings
//! name with its render target, and records or runs them through the engine.
//! This module holds every type that work names, together with the engine
//! vocabulary the contract's signatures are spelled in, so a backend links
//! the same copies the framework records with.

/// The recorder vocabulary [`CanvasView`] and [`ShaderPaintScene`] record
/// into: `Recorder`, `Draw`, `Content`, `Paint`, the shapes, the colour
/// types, the resource ids and the `kurbo` geometry.
pub use cherenkov_record as draw;

/// The engine [`SceneBackend`] and [`ShaderBackend`] are implemented for:
/// `Engine`, `Surface` and the frame and error types a host that owns an
/// engine drives.
#[cfg(feature = "cherenkov")]
pub use cherenkov;

/// The GPU engine backend a host builds its `Engine` on: `Gpu`, its
/// configuration and the device interop.
#[cfg(feature = "gpu")]
pub use cherenkov_gpu;

/// The CPU raster engine backend, for hosts that render without a GPU.
#[cfg(feature = "cpu")]
pub use cherenkov_cpu;

/// The filter library a [`FilteredView`]'s effect is described and run in:
/// the stage, kind and parameter types a backend lowers into its own
/// primitives, and the `Effect` contexts it executes.
#[cfg(feature = "effects")]
pub use filtrate;

pub use crate::canvas::accessibility::CanvasAccessibilityElement;
pub use crate::canvas::view::{CanvasSession, CanvasView};
pub use crate::scene::host::{
    NextFrame, SceneFrame, SceneInvalidator, SceneUpdate, canvas_stretch_axis,
    invalidate_on_change, resolve_canvas_proposal,
};
#[cfg(feature = "cherenkov")]
pub use crate::scene::resources::SceneCaps;
pub use crate::scene::resources::{
    Handle, HeldResources, PlainId, RecordingResources, Registered, ResourceHandle, SceneBackend,
    SceneResources, ShaderBackend,
};
#[cfg(feature = "text")]
pub use crate::scene::resources::{RegisteredText, TextBackend, TextRegistration, TextRequest};
pub use crate::scene::source::{
    FontSource, Format, ImageColorSpace, ImageData, ImageFormat, ResourceError, Rgba8, Rgba16F,
    ShaderLanguage, ShaderSource,
};
#[cfg(any(feature = "gpu", feature = "cpu"))]
pub use crate::shader_paint::{ShaderPaintScene, ShaderPaintSession};

#[cfg(all(feature = "cpu", feature = "effects"))]
pub use crate::effects::filter_view::CpuEffectError;
#[cfg(feature = "gpu")]
pub use crate::effects::filter_view::ErasedEffect;
#[cfg(feature = "effects")]
pub use crate::effects::filter_view::{
    AnyEffect, FilterDescription, FilterSignal, FilteredView, OutputSize, ParamGuards, Reactive,
};
#[cfg(feature = "gpu")]
pub use crate::gpu::leaf::GpuContentLeaf;
