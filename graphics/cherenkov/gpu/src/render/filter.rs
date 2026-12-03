//! Engine execution of composed filtrate filters and custom effects.

#[cfg(target_arch = "wasm32")]
use core::{future::Future, pin::Pin};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use rustc_hash::FxHashMap;

use cherenkov::{CompletionWaker, RenderError, SurfaceWakes};

use filtrate::{
    Effect, EffectContext, EffectFrameTiming, EffectInput, EffectOutput, EffectRedrawCallback,
    EffectRenderError, EffectSetupError, Executor, RetainedMemory,
};
use filtrate_core::Filter;
use filtrate_core::kind::{FilterKind, Kind};
use wgpu::{CommandEncoder, Texture, TextureView};

/// An effect moved to the render thread before its device resources exist.
pub struct EffectBox(pub(crate) Box<dyn Source>);

impl std::fmt::Debug for EffectBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectBox").finish_non_exhaustive()
    }
}

impl<E: Effect + cherenkov::RenderTransfer> From<E> for EffectBox {
    fn from(effect: E) -> Self {
        Self(Box::new(effect))
    }
}

pub trait Source: cherenkov::RenderTransfer {
    fn build(self: Box<Self>) -> Box<dyn Runnable>;
}

impl<E: Effect + cherenkov::RenderTransfer> Source for E {
    fn build(self: Box<Self>) -> Box<dyn Runnable> {
        self
    }
}

pub struct FromFilter<F>(pub F);

impl<F: Filter + cherenkov::RenderTransfer> Source for FromFilter<F> {
    fn build(self: Box<Self>) -> Box<dyn Runnable> {
        Box::new(FilterRunnable(Executor::new(self.0)))
    }
}

/// An `Executor` over a `FromFilter`, retaining full-surface input bounds
/// for spatial filters whose blur or convolution halos extend past drawn
/// subtree bounds.
struct FilterRunnable<F: Filter>(Executor<F>);

impl<F: Filter> Runnable for FilterRunnable<F> {
    fn output_size(&self, input_width: u32, input_height: u32) -> (u32, u32) {
        Effect::output_size(&self.0, input_width, input_height)
    }

    fn preserves_surface_input(&self) -> bool {
        <F::Kind as Kind>::VALUE == FilterKind::Spatial
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn setup(&mut self, ctx: &EffectContext<'_>) -> Result<(), EffectSetupError> {
        Runnable::setup(&mut self.0, ctx)
    }

    #[cfg(target_arch = "wasm32")]
    fn setup<'a>(
        &'a mut self,
        ctx: &'a EffectContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSetupError>> + 'a>> {
        Runnable::setup(&mut self.0, ctx)
    }

    fn encode(
        &mut self,
        input: &EffectInput<'_>,
        output: &EffectOutput<'_>,
        encoder: &mut CommandEncoder,
    ) -> Result<bool, EffectRenderError> {
        Runnable::encode(&mut self.0, input, output, encoder)
    }

    fn set_redraw(&mut self, callback: EffectRedrawCallback) {
        Runnable::set_redraw(&mut self.0, callback);
    }

    fn retained_memory(&self) -> RetainedMemory {
        Effect::retained_memory(&self.0)
    }

    fn trim(&mut self) {
        Effect::trim(&mut self.0);
    }
}

/// A filter chain registered for a backdrop group capture.
pub struct FromBackdropChain<K, F>(pub F, pub std::marker::PhantomData<fn() -> K>);

impl<K, F> Source for FromBackdropChain<K, F>
where
    K: filtrate_core::kind::Kind,
    F: cherenkov::BackdropChain<K> + cherenkov::RenderTransfer,
{
    fn build(self: Box<Self>) -> Box<dyn Runnable> {
        Box::new(BackdropRunnable::<K, F>(
            filtrate::Executor::new(self.0),
            std::marker::PhantomData,
        ))
    }
}

/// An `Executor` over a backdrop chain, reporting its footprint bound.
struct BackdropRunnable<K, F: filtrate_core::Filter>(
    filtrate::Executor<F>,
    std::marker::PhantomData<fn() -> K>,
);

impl<K, F> Runnable for BackdropRunnable<K, F>
where
    K: filtrate_core::kind::Kind,
    F: cherenkov::BackdropChain<K> + cherenkov::RenderTransfer,
{
    #[cfg(not(target_arch = "wasm32"))]
    fn setup(&mut self, ctx: &EffectContext<'_>) -> Result<(), filtrate::EffectSetupError> {
        Runnable::setup(&mut self.0, ctx)
    }

    #[cfg(target_arch = "wasm32")]
    fn setup<'a>(
        &'a mut self,
        ctx: &'a EffectContext<'a>,
    ) -> core::pin::Pin<
        Box<dyn core::future::Future<Output = Result<(), filtrate::EffectSetupError>> + 'a>,
    > {
        Runnable::setup(&mut self.0, ctx)
    }

    fn encode(
        &mut self,
        input: &EffectInput<'_>,
        output: &EffectOutput<'_>,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<bool, filtrate::EffectRenderError> {
        Runnable::encode(&mut self.0, input, output, encoder)
    }

    fn set_redraw(&mut self, callback: filtrate::EffectRedrawCallback) {
        Runnable::set_redraw(&mut self.0, callback);
    }

    fn footprint_bound(&mut self) -> Option<filtrate_core::Footprint> {
        Some(<F as cherenkov::BackdropChain<K>>::footprint_bound(
            &self.0.param_bounds(),
        ))
    }

    fn set_length_scale(&mut self, scale: f32) {
        self.0.set_length_scale(scale);
    }

    fn output_size(&self, input_width: u32, input_height: u32) -> (u32, u32) {
        Effect::output_size(&self.0, input_width, input_height)
    }

    fn retained_memory(&self) -> RetainedMemory {
        Effect::retained_memory(&self.0)
    }

    fn trim(&mut self) {
        Effect::trim(&mut self.0);
    }
}

/// A registered filter's identity: a layer filter or a backdrop group's
/// capture chain on a surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilterKey {
    /// A layer's filter (`FilterId`'s raw value).
    Layer(u64),
    /// A backdrop group's capture chain.
    Backdrop {
        /// The surface's raw id.
        surface: u64,
        /// The group's raw id.
        group: u64,
    },
}

pub trait Runnable {
    /// The filter's spatial footprint bound; `None` for effects without
    /// one (a colour filter contributes no reach either way).
    fn footprint_bound(&mut self) -> Option<filtrate_core::Footprint> {
        None
    }

    /// The display scale the next [`Runnable::footprint_bound`] answer
    /// applies — planning runs ahead of encode, so the current frame's
    /// scale arrives through this, not only through `EffectInput`.
    fn set_length_scale(&mut self, _scale: f32) {}

    /// Declares the output dimensions `(width, height)` for an input
    /// capture of `(input_width, input_height)`.
    fn output_size(&self, input_width: u32, input_height: u32) -> (u32, u32) {
        (input_width, input_height)
    }

    /// Whether the filter expects full-surface input bounds (for spatial
    /// kernels registered via [`FromFilter`] whose halos extend outside
    /// drawn children).
    fn preserves_surface_input(&self) -> bool {
        false
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn setup(&mut self, ctx: &EffectContext<'_>) -> Result<(), filtrate::EffectSetupError>;
    #[cfg(target_arch = "wasm32")]
    fn setup<'a>(
        &'a mut self,
        ctx: &'a EffectContext<'a>,
    ) -> core::pin::Pin<
        Box<dyn core::future::Future<Output = Result<(), filtrate::EffectSetupError>> + 'a>,
    >;
    fn encode(
        &mut self,
        input: &EffectInput<'_>,
        output: &EffectOutput<'_>,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<bool, filtrate::EffectRenderError>;
    fn set_redraw(&mut self, callback: filtrate::EffectRedrawCallback);
    /// Device-resident bytes the effect itself retains — a chain's
    /// intermediates and the auxiliary images it uploaded. The
    /// registry's per-size input/output targets are the registry's, not
    /// the effect's, and count elsewhere.
    fn retained_memory(&self) -> RetainedMemory;
    /// Drops the retained targets the effect's next encode recreates —
    /// a chain's intermediates. Auxiliary images stay: the effect cannot
    /// recreate them without its inputs. Called under memory pressure
    /// with the registry's own target drop.
    fn trim(&mut self);
}

impl<E: Effect> Runnable for E {
    fn output_size(&self, input_width: u32, input_height: u32) -> (u32, u32) {
        Effect::output_size(self, input_width, input_height)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn setup(&mut self, ctx: &EffectContext<'_>) -> Result<(), filtrate::EffectSetupError> {
        pollster::block_on(Effect::setup(self, ctx))
    }

    #[cfg(target_arch = "wasm32")]
    fn setup<'a>(
        &'a mut self,
        ctx: &'a EffectContext<'a>,
    ) -> core::pin::Pin<
        Box<dyn core::future::Future<Output = Result<(), filtrate::EffectSetupError>> + 'a>,
    > {
        Box::pin(Effect::setup(self, ctx))
    }
    fn encode(
        &mut self,
        input: &EffectInput<'_>,
        output: &EffectOutput<'_>,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<bool, filtrate::EffectRenderError> {
        self.encode_render(input, output, encoder)
    }
    fn set_redraw(&mut self, callback: filtrate::EffectRedrawCallback) {
        self.set_redraw_callback(callback);
    }
    fn retained_memory(&self) -> RetainedMemory {
        Effect::retained_memory(self)
    }
    fn trim(&mut self) {
        Effect::trim(self);
    }
}

/// Cache key pairing `(input_size, output_size)` for filter intermediate targets.
type FilterTargetKey = ((u32, u32), (u32, u32));

struct Entry {
    effect: Box<dyn Runnable>,
    dirty: Arc<AtomicBool>,
    /// The wakes of the surfaces whose frames run the filter.
    wakes: Arc<SurfaceWakes>,
    again: bool,
    sequence: Option<u64>,
    setup: Option<Result<(), String>>,
    #[cfg(target_arch = "wasm32")]
    setup_pending_frame: bool,
    /// Input/output targets per `(input_size, output_size)` pair, capped;
    /// a frame can apply one filter to several region sizes (#117 sparse
    /// backdrop captures) and reactive effects can change output dimensions.
    io: Vec<(FilterTargetKey, FilterTargets)>,
}

/// The input and output targets of one size.
struct FilterTargets {
    input: (Texture, TextureView),
    output: (Texture, TextureView),
    /// The space conversion's bind groups when these targets last served
    /// an sRGB-encoded scope.
    convert: Option<ConvertBinds>,
    /// The frame sequence that last applied through these targets; a size
    /// unused for a whole frame is dropped rather than retained.
    last_used: u64,
}

/// Device bytes of one single-level filter target.
fn texture_bytes(texture: &wgpu::Texture) -> u64 {
    u64::from(texture.width()) * u64::from(texture.height()) * super::texel_bytes(texture.format())
}

impl FilterTargets {
    /// Device bytes of the input/output pair.
    fn bytes(&self) -> u64 {
        texture_bytes(&self.input.0) + texture_bytes(&self.output.0)
    }

    /// Fills the input with the scope's texels: a copy, or a decode out of
    /// an sRGB-encoded scope.
    fn load(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        scope: &mut Scope<'_>,
        format: wgpu::TextureFormat,
    ) {
        let scratch = scope.target;
        let Some(convert) = scope.encoded.as_deref_mut() else {
            encoder.copy_texture_to_texture(
                scratch.texture.as_image_copy(),
                self.input.0.as_image_copy(),
                extent(scope.size),
            );
            return;
        };
        if self
            .convert
            .as_ref()
            .is_none_or(|binds| binds.scope != scratch.view)
        {
            self.convert = Some(ConvertBinds {
                scope: scratch.view.clone(),
                decode: convert.bind(device, &scratch.view),
                encode: convert.bind(device, &self.output.1),
            });
        }
        let binds = self.convert.as_ref().expect("filled above");
        convert.decode(
            device,
            encoder,
            &binds.decode,
            (&self.input.1, format),
            scope.size,
        );
    }

    /// Writes the output back over the scope's texels: a copy, or an
    /// encode into an sRGB-encoded scope.
    fn store(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        scope: Scope<'_>,
        format: wgpu::TextureFormat,
        output_size: (u32, u32),
    ) {
        let scratch = scope.target;
        if let Some(convert) = scope.encoded {
            let binds = self
                .convert
                .as_ref()
                .expect("bound when the input was loaded");
            convert.encode(
                device,
                encoder,
                &binds.encode,
                (&scratch.view, format),
                output_size,
            );
        } else {
            encoder.copy_texture_to_texture(
                self.output.0.as_image_copy(),
                scratch.texture.as_image_copy(),
                extent(output_size),
            );
        }
    }
}

/// The copy extent of a `size` region.
const fn extent((width, height): (u32, u32)) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

/// The bind groups converting an sRGB-encoded scope's texels into a
/// filter's input and its output back, valid while the scope's view is
/// the one they bind.
struct ConvertBinds {
    scope: wgpu::TextureView,
    decode: wgpu::BindGroup,
    encode: wgpu::BindGroup,
}

/// The scope a filter runs over: its target, the region at the target's
/// origin the filter covers, and — when the scope stores sRGB-encoded
/// pixels — the conversion that moves them into the working space every
/// filter works in and back.
pub(super) struct Scope<'a> {
    pub cache: &'a super::PipelineCache,
    pub target: &'a super::ScratchTarget,
    pub size: (u32, u32),
    /// The display scale the frame encodes at — device pixels per point,
    /// handed to the effect as its `EffectInput::length_scale`.
    pub length_scale: f32,
    /// The 2D affine `[a, b, c, d, e, f]` mapping layer-local coordinates into
    /// the filter's input texture pixels (`IDENTITY_AFFINE` for device-space
    /// filters).
    pub transform: [f32; 6],
    pub encoded: Option<&'a mut super::space_convert::Pipelines>,
}

impl Entry {
    /// Device bytes of the registry's per-size input/output pairs.
    fn io_bytes(&self) -> u64 {
        self.io.iter().map(|(_, targets)| targets.bytes()).sum()
    }

    #[cfg_attr(
        target_arch = "wasm32",
        expect(
            clippy::needless_pass_by_ref_mut,
            reason = "wasm32 only reads the pre-prepared setup; native builds need &mut for lazy setup"
        )
    )]
    fn check_setup(
        &mut self,
        id: FilterKey,
        context: &EffectContext<'_>,
        format: wgpu::TextureFormat,
        cache: &super::PipelineCache,
    ) -> Result<(), RenderError> {
        #[cfg(not(target_arch = "wasm32"))]
        let setup = self.setup.get_or_insert_with(|| {
            let result = self
                .effect
                .setup(&EffectContext {
                    input_format: format,
                    output_format: format,
                    ..*context
                })
                .map_err(|error| error.to_string());
            cache.persist();
            result
        });
        #[cfg(target_arch = "wasm32")]
        let setup = {
            let _ = (context, format, cache);
            self.setup
                .as_ref()
                .expect("browser prepares active filters before encoding")
        };
        setup
            .as_ref()
            .copied()
            .map_err(|error| RenderError::Render(format!("filter {id:?} setup: {error}")))
    }

    /// The index of `(input_size, output_size)`'s input/output targets,
    /// allocating on first use.
    fn targets_index(
        &mut self,
        device: &wgpu::Device,
        input_size: (u32, u32),
        output_size: (u32, u32),
        format: wgpu::TextureFormat,
        sequence: u64,
    ) -> usize {
        let key = (input_size, output_size);
        // A used size pair is live this frame: mark it before stale entries
        // are dropped so steady state reuses its targets.
        if let Some(index) = self.io.iter().position(|(io_key, _)| *io_key == key) {
            self.io[index].1.last_used = sequence;
        }
        // Stale sizes go first so the lookup below cannot pick them up
        // and the cap stays a bound on live sizes only. A size stays live
        // through the frame after its last use: a frame encoding several
        // region sizes would otherwise drop the earlier ones and
        // reallocate them on the next frame.
        self.io
            .retain(|(_, targets)| targets.last_used.saturating_add(1) >= sequence);
        self.io
            .iter()
            .position(|(io_key, _)| *io_key == key)
            .unwrap_or_else(|| {
                const MAX_FILTER_TARGET_SIZES: usize = 4;
                if self.io.len() == MAX_FILTER_TARGET_SIZES {
                    let evicted = self.io.remove(0).1;
                    for (label, (texture, _)) in [
                        ("filter input", evicted.input),
                        ("filter output", evicted.output),
                    ] {
                        crate::diag::retire(
                            device,
                            crate::diag::RetireArgs {
                                label,
                                class: crate::diag::Class::Target,
                                bytes: texture_bytes(&texture),
                                used_in_latest_submit: true,
                                reason: "filter size eviction",
                            },
                        );
                    }
                }
                self.io.push((
                    key,
                    FilterTargets {
                        input: super::create_target(
                            device,
                            "filter input",
                            input_size,
                            super::TARGET_USAGES,
                            format,
                        ),
                        output: super::create_target(
                            device,
                            "filter output",
                            output_size,
                            super::TARGET_USAGES,
                            format,
                        ),
                        convert: None,
                        last_used: sequence,
                    },
                ));
                let texel_bytes = super::texel_bytes(format);
                for (label, (width, height)) in
                    [("filter input", input_size), ("filter output", output_size)]
                {
                    crate::diag::grow(
                        device,
                        label,
                        crate::diag::Class::Target,
                        0,
                        u64::from(width) * u64::from(height) * texel_bytes,
                        0,
                        true,
                    );
                }
                self.io.len() - 1
            })
    }
}

#[derive(Default)]
pub struct Registry {
    entries: FxHashMap<FilterKey, Entry>,
}

impl Registry {
    /// Registers a filter. Its redraw request — a parameter change on any
    /// thread — marks it stale and, once per request until a frame runs
    /// it, wakes the host of each surface whose frame runs it.
    pub fn add(&mut self, id: FilterKey, source: Box<dyn Source>) {
        let mut effect = source.build();
        let dirty = Arc::new(AtomicBool::new(false));
        let wakes = Arc::new(SurfaceWakes::default());
        let (request, surfaces) = (Arc::clone(&dirty), Arc::clone(&wakes));
        effect.set_redraw(Arc::new(move || {
            if !request.swap(true, Ordering::AcqRel) {
                surfaces.wake();
            }
        }));
        self.entries.insert(
            id,
            Entry {
                effect,
                dirty,
                wakes,
                again: false,
                sequence: None,
                setup: None,
                #[cfg(target_arch = "wasm32")]
                setup_pending_frame: false,
                io: Vec::new(),
            },
        );
    }

    /// Removes an entry; returns the GPU bytes its retired
    /// input/output targets held (for the allocation diagnostic). The
    /// effect's own targets are not included: the effect allocates them
    /// itself, so the diagnostic never recorded them growing.
    pub fn remove(&mut self, id: FilterKey) -> u64 {
        let Some(entry) = self.entries.remove(&id) else {
            return 0;
        };
        entry.wakes.clear();
        entry.io_bytes()
    }

    /// Sets each filter's wakes to the surfaces whose frames run it; a
    /// filter no frame runs wakes nothing.
    pub fn set_surfaces(&self, uses: &FxHashMap<FilterKey, Vec<CompletionWaker>>) {
        for (id, entry) in &self.entries {
            entry
                .wakes
                .set(uses.get(id).map_or_default(Vec::as_slice), &entry.dirty);
        }
    }

    pub fn wants_redraw(&self, id: FilterKey) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| entry.again || entry.dirty.load(Ordering::Acquire))
    }

    /// Drops every entry's input/output targets — grow-only caches the
    /// renderer releases explicitly outside the hot frame path (#169 A4) —
    /// and tells each effect to drop the retained targets its next encode
    /// recreates, such as a chain's intermediates. Returns the freed io
    /// bytes for diagnostics; the effect's own targets are not included:
    /// the allocation diagnostic never recorded them growing, so it must
    /// not record them being retired.
    pub(super) fn trim(&mut self) -> u64 {
        let mut bytes = 0;
        for entry in self.entries.values_mut() {
            for (_, targets) in std::mem::take(&mut entry.io) {
                bytes += targets.bytes();
            }
            entry.effect.trim();
        }
        bytes
    }

    /// Device-resident bytes of every registered chain's targets: the
    /// registry's per-size input/output pairs plus each effect's own
    /// retained targets (a multi-pass chain's intermediates).
    pub fn target_bytes(&self) -> u64 {
        self.entries
            .values()
            .map(|entry| entry.io_bytes() + entry.effect.retained_memory().targets)
            .sum()
    }

    /// Device-resident bytes of the auxiliary images registered chains
    /// uploaded themselves; textures bound from the host's own are the
    /// host's and excluded.
    pub fn image_bytes(&self) -> u64 {
        self.entries
            .values()
            .map(|entry| entry.effect.retained_memory().images)
            .sum()
    }

    /// The registered filter's footprint bound; `None` when `key` is not
    /// registered (an error for callers).
    pub fn footprint_bound(&mut self, key: FilterKey) -> Option<filtrate_core::Footprint> {
        self.entries
            .get_mut(&key)
            .and_then(|entry| entry.effect.footprint_bound())
    }

    /// The display scale the registered filter's footprint answers apply —
    /// set from the frame's own scale before planning asks.
    pub fn set_length_scale(&mut self, key: FilterKey, scale: f32) {
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.effect.set_length_scale(scale);
        }
    }

    /// Declares the output dimensions `(width, height)` for an input
    /// capture of `input_size`.
    pub fn output_size(
        &self,
        id: FilterKey,
        input_size: (u32, u32),
    ) -> Result<(u32, u32), RenderError> {
        let entry = self
            .entries
            .get(&id)
            .ok_or_else(|| RenderError::Render(format!("unregistered filter {id:?}")))?;
        let output_size = entry.effect.output_size(input_size.0, input_size.1);
        if output_size.0 == 0 || output_size.1 == 0 {
            return Err(RenderError::Render(format!(
                "filter {id:?} declared invalid output size {output_size:?} for input {input_size:?}"
            )));
        }
        Ok(output_size)
    }

    /// Whether the registered filter expects full-surface input bounds even
    /// when its declared output size matches the input.
    pub fn preserves_surface_input(&self, id: FilterKey) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| entry.effect.preserves_surface_input())
    }

    pub(super) fn apply(
        &mut self,
        id: FilterKey,
        context: &EffectContext<'_>,
        mut scope: Scope<'_>,
        timing: EffectFrameTiming,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<(), RenderError> {
        let (scratch, input_size) = (scope.target, scope.size);
        let (device, queue) = (context.device, context.queue);
        let entry = self
            .entries
            .get_mut(&id)
            .ok_or_else(|| RenderError::Render(format!("unregistered filter {id:?}")))?;
        let repeated = entry.sequence == Some(timing.sequence());
        let timing = if repeated {
            EffectFrameTiming::new(
                timing.presentation_time(),
                std::time::Duration::ZERO,
                timing.sequence(),
            )
            .with_discontinuity(timing.is_discontinuity())
        } else {
            timing
        };
        if !repeated {
            #[cfg(not(target_arch = "wasm32"))]
            {
                entry.dirty.swap(false, Ordering::AcqRel);
                entry.again = false;
            }
            #[cfg(target_arch = "wasm32")]
            {
                // Browser setup consumes the initial request before awaiting.
                // A request arriving during setup still needs a second frame.
                let requested = entry.dirty.swap(false, Ordering::AcqRel);
                entry.again = std::mem::take(&mut entry.setup_pending_frame) && requested;
            }
            entry.sequence = Some(timing.sequence());
        }
        let format = scratch.texture.format();
        entry.check_setup(id, context, format, scope.cache)?;
        let output_size = entry.effect.output_size(input_size.0, input_size.1);
        if output_size.0 == 0 || output_size.1 == 0 {
            return Err(RenderError::Render(format!(
                "filter {id:?} declared invalid output size {output_size:?} for input {input_size:?}"
            )));
        }
        let target_size = (scratch.texture.width(), scratch.texture.height());
        if output_size.0 > target_size.0 || output_size.1 > target_size.1 {
            return Err(RenderError::Render(format!(
                "filter {id:?} output size {output_size:?} exceeds target texture size {target_size:?}"
            )));
        }
        let targets_index =
            entry.targets_index(device, input_size, output_size, format, timing.sequence());
        let targets = &mut entry.io[targets_index].1;
        targets.load(device, encoder, &mut scope, format);
        let input = EffectInput::new(device, queue, &targets.input.0, timing, scope.length_scale)
            .with_transform(scope.transform);
        let output = EffectOutput::new(device, queue, &targets.output.0);
        entry.again |= entry
            .effect
            .encode(&input, &output, encoder)
            .map_err(|error| RenderError::Render(format!("filter {id:?}: {error}")))?;
        targets.store(device, encoder, scope, format, output_size);
        Ok(())
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        for entry in self.entries.values() {
            entry.wakes.clear();
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl Registry {
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub(super) async fn prepare(
        &mut self,
        id: FilterKey,
        context: &EffectContext<'_>,
    ) -> Result<(), RenderError> {
        let entry = self
            .entries
            .get_mut(&id)
            .ok_or_else(|| RenderError::Render(format!("unregistered filter {id:?}")))?;
        if entry.setup.is_none() {
            entry.dirty.swap(false, Ordering::AcqRel);
            entry.setup_pending_frame = true;
            entry.setup = Some(
                entry
                    .effect
                    .setup(context)
                    .await
                    .map_err(|error| error.to_string()),
            );
        }
        entry
            .setup
            .as_ref()
            .expect("setup completed")
            .as_ref()
            .copied()
            .map_err(|error| RenderError::Render(format!("filter {id:?} setup: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filtrate::filters::GaussianBlur;
    use wgpu::TextureFormat;

    /// An adapter plus device, or `None` where no GPU exists.
    fn device_and_queue() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
            .into_iter()
            .next()?;
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    fn entry() -> Entry {
        Entry {
            effect: Box::new(filtrate::Executor::new(GaussianBlur::new(2.0_f32))),
            dirty: Arc::new(AtomicBool::new(false)),
            wakes: Arc::new(SurfaceWakes::default()),
            again: false,
            sequence: None,
            setup: None,
            #[cfg(target_arch = "wasm32")]
            setup_pending_frame: false,
            io: Vec::new(),
        }
    }

    /// A size the previous frame used stays live; a size unused for a
    /// whole frame is dropped. Steady state with two alternating sizes
    /// keeps both sets of targets instead of reallocating one per frame.
    #[test]
    fn targets_index_keeps_the_previous_frame_sizes() {
        let Some((device, _queue)) = device_and_queue() else {
            eprintln!("no GPU adapter; skipping");
            return;
        };
        let format = TextureFormat::Rgba16Float;
        let size_a = (64, 64);
        let size_b = (64, 32);
        let mut entry = entry();
        entry.targets_index(&device, size_a, size_a, format, 1);
        entry.targets_index(&device, size_b, size_b, format, 1);
        entry.targets_index(&device, size_a, size_a, format, 2);
        assert!(
            entry.io.iter().any(|(size, _)| *size == (size_b, size_b)),
            "a size the previous frame used is still live"
        );
        let index = entry.targets_index(&device, size_b, size_b, format, 2);
        let input_b = entry.io[index].1.input.0.clone();
        assert!(
            input_b
                == entry
                    .io
                    .iter()
                    .find(|(size, _)| *size == (size_b, size_b))
                    .expect("size B targets")
                    .1
                    .input
                    .0,
            "size B's targets are reused, not reallocated"
        );
        entry.targets_index(&device, size_a, size_a, format, 3);
        entry.targets_index(&device, size_a, size_a, format, 4);
        assert!(
            !entry.io.iter().any(|(size, _)| *size == (size_b, size_b)),
            "a size unused for a whole frame is dropped"
        );
    }

    #[test]
    fn targets_index_allocates_distinct_input_and_output_dimensions() {
        let Some((device, _queue)) = device_and_queue() else {
            eprintln!("no GPU adapter; skipping");
            return;
        };
        let format = TextureFormat::Rgba16Float;
        let input_size = (24, 36);
        let out_a = (72, 48);
        let out_b = (12, 18);
        let mut entry = entry();
        let idx_a = entry.targets_index(&device, input_size, out_a, format, 1);
        assert_eq!(entry.io[idx_a].1.input.0.width(), input_size.0);
        assert_eq!(entry.io[idx_a].1.input.0.height(), input_size.1);
        assert_eq!(entry.io[idx_a].1.output.0.width(), out_a.0);
        assert_eq!(entry.io[idx_a].1.output.0.height(), out_a.1);
        let idx_b = entry.targets_index(&device, input_size, out_b, format, 2);
        assert_eq!(entry.io[idx_b].1.input.0.width(), input_size.0);
        assert_eq!(entry.io[idx_b].1.input.0.height(), input_size.1);
        assert_eq!(entry.io[idx_b].1.output.0.width(), out_b.0);
        assert_eq!(entry.io[idx_b].1.output.0.height(), out_b.1);
        assert_eq!(
            entry.io.len(),
            2,
            "different output dimensions for the same input size do not overwrite each other"
        );
    }
}
