//! GPU-aware runtime trait for filter effects.
//!
//! `Effect` is the runtime counterpart to `Filter`. While `Filter` describes
//! a filter as pure data (shader fragments, parameters, stage layout),
//! `Effect` describes how a filter pipeline actually runs on a wgpu device:
//! it owns GPU resources between [`Effect::setup`] and the next teardown,
//! reads input textures, and writes output textures.
//!
//! Most callers do not implement `Effect` directly; they implement [`Filter`](crate::Filter)
//! and run it with the reference [`Executor`](crate::Executor).
//! `Effect` is the seam used by GPU host code to dispatch a runtime-typed
//! filter without knowing its concrete shape.
//!
//! # Color and alpha contract
//!
//! - **Premultiplied alpha, end to end.** Input textures, intermediates,
//!   and outputs carry premultiplied alpha, and every stage receives and
//!   returns premultiplied colour.
//! - **Working-space values.** Texel values are premultiplied colours in the
//!   linear working space (linear Display P3), exactly as sampled: no
//!   implicit transfer function is applied. Stages that operate in sRGB are
//!   converted around by the executor.
//! - **f16 materialization.** Intermediates are `Rgba16Float`, so values
//!   round to f16 at every materialization point and extended values survive.

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;

use crate::pipeline_cache::PipelineCache;
// `std::time::Instant::now` panics on wasm32-unknown-unknown; web-time is a
// drop-in backed by `performance.now()` there and by std everywhere else.
#[cfg(not(target_family = "wasm"))]
use std::time::{Duration, Instant};
#[cfg(target_family = "wasm")]
use web_time::{Duration, Instant};

/// Error produced while compiling an effect's GPU pipeline during setup.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EffectSetupError {
    /// The filter reported no stages.
    #[error("the filter reported no stages")]
    EmptyGraph,
    /// A stage's declaration disagrees with its snippet or with the filter.
    #[error("stage `{stage}`: {reason}")]
    StageMismatch {
        /// The stage's snippet name.
        stage: &'static str,
        /// What disagrees.
        reason: String,
    },
    /// The filter's auxiliary images disagree with its declaration: an image
    /// is visited out of range or twice, never visited, or has neither CPU
    /// texels nor a texture.
    #[error("auxiliary images: {0}")]
    AuxImages(String),
    /// A stage's snippet breaks the composer's snippet contract.
    #[error("{0}")]
    Snippet(String),
    /// The composer could not compose the chain.
    #[error("{0}")]
    Compose(String),
    /// A pass's module failed validation after its entry point was added.
    #[error("pass {pass} failed validation: {message}")]
    PassValidation {
        /// The pass index.
        pass: usize,
        /// The validator's diagnostic.
        message: String,
    },
    /// Pipeline creation hit a wgpu validation error. The message carries
    /// the full wgpu diagnostic.
    #[error("pass {pass} pipeline validation failed: {message}")]
    PipelineValidation {
        /// The pass index.
        pass: usize,
        /// The full wgpu validation diagnostic.
        message: String,
    },
    /// A pipeline building the shape's signed distance field hit a wgpu
    /// validation error.
    #[error("shape field {pass} pipeline validation failed: {message}")]
    ShapeFieldValidation {
        /// The field pass: `seed`, `step` or `resolve`.
        pass: &'static str,
        /// The full wgpu validation diagnostic.
        message: String,
    },
    /// The device cannot render to the `Rgba16Float` intermediates.
    #[error("the device cannot render to Rgba16Float intermediates: {message}")]
    IntermediateFormatUnsupported {
        /// The wgpu diagnostic.
        message: String,
    },
    /// The effect samples its input through a filtering sampler — the
    /// executor's first pass, or a [`ShaderEffect`](crate::ShaderEffect)
    /// that reads `input_sampler` — but the device cannot filter the input
    /// format.
    #[error(
        "input format {format:?} is not filterable, but the effect samples its input with a filtering sampler"
    )]
    InputNotFilterable {
        /// The input format.
        format: wgpu::TextureFormat,
    },
}

/// Error produced while encoding one effect frame.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EffectRenderError {
    /// Setup failed earlier; the error is sticky and rendering fails fast.
    #[error("effect setup failed: {0}")]
    SetupFailed(#[from] EffectSetupError),
    /// Render ran before a successful setup.
    #[error("the effect was not set up")]
    NotSetUp,
    /// The input or output texture format differs from the formats the
    /// pipeline was compiled against during setup.
    #[error(
        "render texture formats (input {input:?}, output {output:?}) do not match setup formats \
         (input {setup_input:?}, output {setup_output:?})"
    )]
    FormatMismatch {
        /// Input format seen at render time.
        input: wgpu::TextureFormat,
        /// Output format seen at render time.
        output: wgpu::TextureFormat,
        /// Input format the pipeline was compiled for.
        setup_input: wgpu::TextureFormat,
        /// Output format the pipeline was compiled for.
        setup_output: wgpu::TextureFormat,
    },
    /// The output texture does not have the effect's declared size.
    #[error(
        "input is {input:?} and the effect declares output {expected:?}, but output is {output:?}"
    )]
    SizeMismatch {
        /// The input's width and height.
        input: (u32, u32),
        /// The size declared by [`Effect::output_size`].
        expected: (u32, u32),
        /// The output's width and height.
        output: (u32, u32),
    },
}

/// Result returned by filter setup.
pub type EffectSetupResult = Result<(), EffectSetupError>;

/// Result returned by one filter render pass. `Ok(true)` indicates an
/// animation is still active and the host should request another frame.
pub type EffectRenderResult = Result<bool, EffectRenderError>;

/// Thread-safe callback used by an effect to wake an on-demand renderer.
pub type EffectRedrawCallback = Arc<dyn Fn() + Send + Sync>;

/// Deterministic timeline information for one effect input frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EffectFrameTiming {
    presentation_time: Duration,
    delta: Duration,
    sequence: u64,
    discontinuity: bool,
}

impl EffectFrameTiming {
    /// Creates timing for one input frame.
    #[must_use]
    pub const fn new(presentation_time: Duration, delta: Duration, sequence: u64) -> Self {
        Self {
            presentation_time,
            delta,
            sequence,
            discontinuity: false,
        }
    }

    /// Marks whether this frame begins a discontinuous timeline segment.
    #[must_use]
    pub const fn with_discontinuity(mut self, discontinuity: bool) -> Self {
        self.discontinuity = discontinuity;
        self
    }

    /// Returns the timestamp on the host-selected timeline.
    #[must_use]
    pub const fn presentation_time(self) -> Duration {
        self.presentation_time
    }

    /// Returns elapsed timeline time since the preceding frame.
    #[must_use]
    pub const fn delta(self) -> Duration {
        self.delta
    }

    /// Returns the monotonically increasing frame sequence number.
    #[must_use]
    pub const fn sequence(self) -> u64 {
        self.sequence
    }

    /// Returns whether this frame begins a discontinuous segment.
    #[must_use]
    pub const fn is_discontinuity(self) -> bool {
        self.discontinuity
    }
}

/// Per-host wall-clock adapter for ordinary interactive view effects.
///
/// Media pipelines should supply their own presentation timestamps through
/// [`EffectFrameTiming`] instead. This clock exists so UI hosts own wall-clock
/// policy explicitly rather than effects reading `Instant::now()` internally.
#[derive(Debug)]
pub struct EffectFrameClock {
    origin: Instant,
    previous: Instant,
    sequence: u64,
}

impl EffectFrameClock {
    /// Starts a host-owned frame clock.
    #[must_use]
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            origin: now,
            previous: now,
            sequence: 0,
        }
    }

    /// Samples the next frame timing.
    #[must_use]
    pub fn tick(&mut self) -> EffectFrameTiming {
        let now = Instant::now();
        let timing = EffectFrameTiming::new(
            now.saturating_duration_since(self.origin),
            now.saturating_duration_since(self.previous),
            self.sequence,
        );
        self.previous = now;
        self.sequence = self.sequence.saturating_add(1);
        timing
    }
}

impl Default for EffectFrameClock {
    fn default() -> Self {
        Self::new()
    }
}

/// GPU resources provided to the effect during setup.
pub struct EffectContext<'a> {
    /// The wgpu device for creating GPU resources.
    pub device: &'a wgpu::Device,
    /// The wgpu queue for submitting commands.
    pub queue: &'a wgpu::Queue,
    /// The texture format of the input (captured view).
    pub input_format: wgpu::TextureFormat,
    /// The texture format of the output.
    pub output_format: wgpu::TextureFormat,
    /// The pipelines shared between effects on `device`. The consumer keeps
    /// one cache per device for as long as it keeps the device.
    pub pipelines: &'a PipelineCache,
}

impl fmt::Debug for EffectContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EffectContext")
            .field("input_format", &self.input_format)
            .field("output_format", &self.output_format)
            .finish_non_exhaustive()
    }
}

/// The accessors [`EffectInput`] and [`EffectOutput`] share: the device
/// and queue, the texture, and what the texture itself says about its
/// format and size. Neither carries a view; an effect binds its textures
/// through [`TextureViews`].
macro_rules! texture_accessors {
    ($ty:ident) => {
        impl<'a> $ty<'a> {
            /// The wgpu device.
            #[must_use]
            pub const fn device(&self) -> &'a wgpu::Device {
                self.device
            }

            /// The wgpu queue.
            #[must_use]
            pub const fn queue(&self) -> &'a wgpu::Queue {
                self.queue
            }

            /// The texture.
            #[must_use]
            pub const fn texture(&self) -> &'a wgpu::Texture {
                self.texture
            }

            /// The texture's format.
            #[must_use]
            pub fn format(&self) -> wgpu::TextureFormat {
                self.texture.format()
            }

            /// The texture's width and height in pixels.
            #[must_use]
            pub fn size(&self) -> (u32, u32) {
                (self.texture.width(), self.texture.height())
            }
        }

        impl fmt::Debug for $ty<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($ty))
                    .field("format", &self.format())
                    .field("size", &self.size())
                    .finish_non_exhaustive()
            }
        }
    };
}

/// The texture an effect reads for one frame.
pub struct EffectInput<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    texture: &'a wgpu::Texture,
    timing: EffectFrameTiming,
    /// The display scale the input texture renders at — device pixels per
    /// point. Parameters a stage declares as lengths
    /// ([`ParamSource::Length`](filtrate_core::ParamSource::Length)) arrive
    /// at the shader multiplied by it: a blur radius or offset declared in
    /// points lands in device pixels.
    length_scale: f32,
    /// The 2D affine `[a, b, c, d, e, f]` mapping the filtered layer's local
    /// coordinate space into input texture pixels. Identity for device-space
    /// filters; set by hosts running a filter in its layer's local frame so
    /// [`ParamSource::Frame`](filtrate_core::ParamSource::Frame) parameters
    /// compose with it before reaching the shader.
    transform: [f32; 6],
}

impl<'a> EffectInput<'a> {
    /// Reads `texture` this frame, at `timing`, with `length_scale`
    /// device pixels per point for the parameters a stage declares as
    /// lengths.
    #[must_use]
    pub const fn new(
        device: &'a wgpu::Device,
        queue: &'a wgpu::Queue,
        texture: &'a wgpu::Texture,
        timing: EffectFrameTiming,
        length_scale: f32,
    ) -> Self {
        Self {
            device,
            queue,
            texture,
            timing,
            length_scale,
            transform: filtrate_core::IDENTITY_AFFINE,
        }
    }

    /// Sets the 2D affine `[a, b, c, d, e, f]` mapping the filtered layer's
    /// local coordinate space into input texture pixels.
    #[must_use]
    pub const fn with_transform(mut self, transform: [f32; 6]) -> Self {
        self.transform = transform;
        self
    }

    /// The deterministic host-selected timing of this frame.
    #[must_use]
    pub const fn timing(&self) -> EffectFrameTiming {
        self.timing
    }

    /// The display scale the input texture renders at — device pixels
    /// per point.
    #[must_use]
    pub const fn length_scale(&self) -> f32 {
        self.length_scale
    }

    /// The 2D affine `[a, b, c, d, e, f]` mapping the filtered layer's local
    /// coordinate space into input texture pixels.
    #[must_use]
    pub const fn transform(&self) -> [f32; 6] {
        self.transform
    }
}

texture_accessors!(EffectInput);

/// The texture an effect writes for one frame.
pub struct EffectOutput<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    texture: &'a wgpu::Texture,
}

impl<'a> EffectOutput<'a> {
    /// Writes `texture` this frame.
    #[must_use]
    pub const fn new(
        device: &'a wgpu::Device,
        queue: &'a wgpu::Queue,
        texture: &'a wgpu::Texture,
    ) -> Self {
        Self {
            device,
            queue,
            texture,
        }
    }
}

texture_accessors!(EffectOutput);

/// Default views of the textures an effect is handed, kept while the host
/// keeps handing them.
///
/// [`EffectInput`] and [`EffectOutput`] carry textures, not views. A host
/// renders through the same textures frame after frame, so an effect that
/// binds them through this cache creates a view only for a texture it was
/// not handed in the previous frame, and drops the view of a texture that
/// went a whole frame unused.
#[derive(Debug, Default)]
pub struct TextureViews {
    entries: Vec<CachedView>,
}

#[derive(Debug)]
struct CachedView {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    last_used: u64,
}

impl TextureViews {
    /// An empty cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// The default view of `texture` for the frame `sequence` (the
    /// [`EffectFrameTiming::sequence`] of the frame being encoded).
    pub fn view(&mut self, texture: &wgpu::Texture, sequence: u64) -> wgpu::TextureView {
        self.entries
            .retain(|cached| cached.last_used.saturating_add(1) >= sequence);
        if let Some(cached) = self
            .entries
            .iter_mut()
            .find(|cached| cached.texture == *texture)
        {
            cached.last_used = sequence;
            return cached.view.clone();
        }
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.entries.push(CachedView {
            texture: texture.clone(),
            view: view.clone(),
            last_used: sequence,
        });
        view
    }
}

/// Device-resident bytes an effect retains between frames, reported by
/// [`Effect::retained_memory`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetainedMemory {
    /// Render targets the effect retains between frames, such as a
    /// chain's intermediates.
    pub targets: u64,
    /// Textures the effect uploaded itself from CPU-side images.
    /// Textures bound from the host's own textures (`Image::Bound`) are
    /// the host's and are excluded.
    pub images: u64,
}

/// Trait for GPU effects.
///
/// Implement this trait to create custom GPU filters that process captured
/// view textures. The effect receives input and output textures with their
/// dimensions.
///
/// # Async Setup
///
/// The `setup` method returns a future, allowing async initialization.
/// For sync effects, return `async {}` after doing sync work.
/// The future is awaited on the same render thread that created it.
///
/// # Animation Support
///
/// The `render` method returns an [`EffectRenderResult`]. Return `Ok(true)`
/// while animation is in progress, `Ok(false)` for a completed frame, and
/// `Err(...)` for an explicit render failure.
pub trait Effect: 'static {
    /// Declares the output's pixel dimensions for an input of this size.
    ///
    /// Hosts query this before allocating their output texture, including
    /// after reactive state changes. The declaration must stay stable between
    /// that query and encoding the frame, and both dimensions must be nonzero.
    /// It controls texture resolution, not the layout of the captured view.
    /// The default preserves the input dimensions.
    fn output_size(&self, input_width: u32, input_height: u32) -> (u32, u32) {
        (input_width, input_height)
    }

    /// Installs the host callback used when external effect state becomes dirty.
    ///
    /// Effects without externally driven state can keep the default no-op
    /// implementation. Stateful effects install the callback before [`Self::setup`].
    fn set_redraw_callback(&mut self, _callback: EffectRedrawCallback) {}

    /// Called once when GPU resources are ready.
    ///
    /// Use this to create pipelines, bind groups, samplers, and other
    /// GPU resources that persist across frames.
    ///
    /// # Errors
    ///
    /// Returns an explicit setup error when the effect cannot build the
    /// required GPU pipeline for the current device or texture formats.
    fn setup(&mut self, ctx: &EffectContext) -> impl Future<Output = EffectSetupResult>;

    /// Encodes one frame of effect work into the provided command encoder.
    ///
    /// Read from `input.texture`/`input.view` and write to
    /// `output.texture`/`output.view`.
    ///
    /// Returns `Ok(true)` if another frame is needed (animation in progress).
    ///
    /// # Errors
    ///
    /// Returns an explicit render error when the compiled effect graph is
    /// incomplete or required GPU resources are missing.
    fn encode_render(
        &mut self,
        input: &EffectInput,
        output: &EffectOutput,
        encoder: &mut wgpu::CommandEncoder,
    ) -> EffectRenderResult;

    /// Called each frame to apply the effect and submit its encoded GPU work.
    ///
    /// Hosts that render many effects in one frame should call
    /// [`Effect::encode_render`] repeatedly with a shared encoder and submit
    /// once after all effects have been encoded.
    ///
    /// # Errors
    ///
    /// Returns an explicit render error when the compiled effect graph is
    /// incomplete or required GPU resources are missing.
    fn render(&mut self, input: &EffectInput, output: &EffectOutput) -> EffectRenderResult {
        let mut encoder = input
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("filter effect encoder"),
            });
        let result = self.encode_render(input, output, &mut encoder);
        input.queue.submit([encoder.finish()]);
        result
    }

    /// Whether the effect has pending state that requires another render
    /// pass. Used by native backends to keep on-demand rendering responsive
    /// when reactive parameters change without layout updates.
    fn redraw_hint(&self) -> bool {
        false
    }

    /// Device-resident bytes the effect itself retains between frames:
    /// the render targets it keeps, such as a multi-pass chain's
    /// intermediates, and the textures it uploaded itself from CPU-side
    /// images.
    ///
    /// Hosts add this to their memory accounting. The input and output
    /// targets a host supplies are the host's to count, not the effect's,
    /// and so is a texture bound from the host's own. There is no
    /// default: an effect that retains nothing states
    /// [`RetainedMemory::default()`], and a wrapper forwards its inner
    /// effect's value, so no retained resource goes unreported.
    fn retained_memory(&self) -> RetainedMemory;

    /// Drops every render target the effect retains between frames that
    /// its next encode can recreate, such as a multi-pass chain's
    /// intermediates. It keeps what it cannot recreate without its
    /// inputs, such as auxiliary images it uploaded. After `trim`,
    /// [`RetainedMemory::targets`] in [`Self::retained_memory`] reports
    /// `0`. A host calls it under memory pressure.
    ///
    /// There is no default, for the same reason as
    /// [`retained_memory`](Self::retained_memory): an effect that
    /// retains no targets states an empty body, and a wrapper forwards
    /// to its inner effect, so no retained target survives a trim.
    fn trim(&mut self);
}
