//! The GPU adapter for [`FilteredRuntime`](super::FilteredRuntime): an
//! `EngineEffect` registers the declarative source on Cherenkov's engine.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use waterui_graphics::backend::filtrate::{
    Effect, EffectContext, EffectInput, EffectOutput, EffectRedrawCallback, EffectRenderResult,
    EffectSetupResult, RetainedMemory,
};
use waterui_graphics::backend::{AnyEffect, ErasedEffect};

use crate::time::Instant;

use super::AppliedFilterMetrics;

/// Whether an [`EngineEffect`] passes each frame's live capture through or
/// freezes the first captured frame into a private GPU texture (for removal
/// pixel transitions).
enum CaptureMode {
    /// Ordinary filters and insertion transitions: live input every frame.
    Live,
    /// Removal pixel transitions: copy the first input texture GPU-to-GPU into
    /// a private texture and feed that frozen snapshot on every later frame.
    FrozenOnce {
        captured: Option<wgpu::Texture>,
        has_captured: Arc<AtomicBool>,
    },
}

/// A `filtrate::Effect` that builds itself from an [`AnyEffect`] inside
/// `setup`, on the engine's render thread.
///
/// # `Send` invariant
///
/// The value crosses threads exactly once, when [`crate::engine::GpuEngine`]'s
/// effect registration ships it to the render thread. At that moment `built`
/// is still `None` — the only fields set are `source` (an `AnyEffect`, which
/// is `Send`), `redraw` (an `Arc` callback, also `Send`), `capture_mode` (all
/// `Send`) and `metrics` (atomics). `built` is populated inside `setup`, which
/// the engine only calls on its render thread, and the value never crosses back.
pub struct EngineEffect {
    /// The unbuilt declarative effect, taken when `setup` runs.
    source: Option<AnyEffect>,
    /// The built render-side effect — populated by `setup`, only ever touched
    /// on the render thread.
    built: Option<Box<dyn ErasedEffect>>,
    /// A redraw callback that arrived before the effect was built, forwarded
    /// at setup.
    redraw: Option<EffectRedrawCallback>,
    /// Live capture vs single GPU-frozen capture on first render.
    capture_mode: CaptureMode,
    /// The frame telemetry every `encode_render` contributes to.
    metrics: Arc<AppliedFilterMetrics>,
}

// SAFETY: `built` is `None` for the whole window in which the value may move
// across threads; every field set before that is `Send`. The `non_send_fields`
// allow acknowledges what this block states: `built` is the `!Send` field the
// safety argument covers.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for EngineEffect {}

impl EngineEffect {
    /// Wraps a declarative effect source for engine registration, feeding
    /// `metrics` on every encode.
    pub(crate) fn new(source: AnyEffect, metrics: Arc<AppliedFilterMetrics>) -> Self {
        Self {
            source: Some(source),
            built: None,
            redraw: None,
            capture_mode: CaptureMode::Live,
            metrics,
        }
    }

    /// Wraps a declarative effect source that freezes its first captured input
    /// texture GPU-to-GPU (zero CPU readback) and reuses that snapshot for the
    /// effect's remaining lifetime, signaling `has_captured` once latched.
    pub(crate) fn new_frozen(
        source: AnyEffect,
        metrics: Arc<AppliedFilterMetrics>,
        has_captured: Arc<AtomicBool>,
    ) -> Self {
        Self {
            source: Some(source),
            built: None,
            redraw: None,
            capture_mode: CaptureMode::FrozenOnce {
                captured: None,
                has_captured,
            },
            metrics,
        }
    }
}

impl Effect for EngineEffect {
    fn output_size(&self, input_width: u32, input_height: u32) -> (u32, u32) {
        self.built.as_ref().map_or_else(
            || {
                self.source
                    .as_ref()
                    .and_then(AnyEffect::output_size)
                    .map_or((input_width, input_height), |size| {
                        size.compute(input_width, input_height)
                    })
            },
            |built| built.output_size(input_width, input_height),
        )
    }

    fn set_redraw_callback(&mut self, callback: EffectRedrawCallback) {
        match &mut self.built {
            Some(built) => built.set_redraw_callback(callback),
            None => self.redraw = Some(callback),
        }
    }

    // The returned future is `!Send` because the built effect itself is
    // `!Send` — effect setup runs on the render executor, which is
    // single-threaded by design.
    #[allow(clippy::future_not_send)]
    fn setup(&mut self, ctx: &EffectContext) -> impl Future<Output = EffectSetupResult> {
        let mut built = self
            .source
            .take()
            .expect("hydrolysis filter effect set up without a source")
            .build();
        if let Some(callback) = self.redraw.take() {
            built.set_redraw_callback(callback);
        }
        self.built = Some(built);
        async move {
            self.built
                .as_mut()
                .expect("hydrolysis filter effect lost during setup")
                .setup(ctx)
                .await
        }
    }

    fn encode_render(
        &mut self,
        input: &EffectInput,
        output: &EffectOutput,
        encoder: &mut wgpu::CommandEncoder,
    ) -> EffectRenderResult {
        let started_at = Instant::now();
        let built = self
            .built
            .as_mut()
            .expect("hydrolysis filter effect rendered before setup");
        let result = match &mut self.capture_mode {
            CaptureMode::Live => built.encode_render(input, output, encoder),
            CaptureMode::FrozenOnce {
                captured,
                has_captured,
            } => {
                let frozen = captured.get_or_insert_with(|| {
                    let src = input.texture();
                    let size = src.size();
                    let texture = input.device().create_texture(&wgpu::TextureDescriptor {
                        label: Some("hydrolysis pixel transition frozen capture"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: src.format(),
                        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                        texture_binding_view_dimension: None,
                    });
                    encoder.copy_texture_to_texture(
                        src.as_image_copy(),
                        texture.as_image_copy(),
                        size,
                    );
                    has_captured.store(true, Ordering::Release);
                    texture
                });
                let frozen_input = EffectInput::new(
                    input.device(),
                    input.queue(),
                    frozen,
                    input.timing(),
                    input.length_scale(),
                )
                .with_transform(input.transform());
                built.encode_render(&frozen_input, output, encoder)
            }
        };
        self.metrics.record(started_at.elapsed());
        result
    }

    fn redraw_hint(&self) -> bool {
        self.built.as_ref().is_some_and(|built| built.redraw_hint())
    }

    fn retained_memory(&self) -> RetainedMemory {
        let mut memory = self
            .built
            .as_ref()
            .map_or_else(RetainedMemory::default, |built| built.retained_memory());
        if let CaptureMode::FrozenOnce {
            captured: Some(texture),
            ..
        } = &self.capture_mode
        {
            let size = texture.size();
            let texel_bytes = u64::from(texture.format().block_copy_size(None).unwrap_or(8));
            memory.targets = memory
                .targets
                .saturating_add(u64::from(size.width) * u64::from(size.height) * texel_bytes);
        }
        memory
    }

    fn trim(&mut self) {
        if let Some(built) = &mut self.built {
            built.trim();
        }
    }
}
