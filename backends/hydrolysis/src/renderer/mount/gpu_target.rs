//! The GPU implementation of [`LayerTarget`]: concrete types and the GPU
//! device views against a `CherenkovHost`. Material and chrome groups go
//! through the engine code both Cherenkov targets share.

use std::rc::{Rc, Weak};
use std::sync::Arc;

use cherenkov_record::{ContentShader, FilterId, Layer, MaterialEffect, Transaction};
use waterui_core::contract_violation;
use waterui_graphics::backend::Reactive;
use waterui_graphics::backend::filtrate::filters::OverscrollStretch;
use waterui_graphics::gpu::{FrameReceiver, PresentedSize, RedrawHandle, SourceRateUpdate};

use crate::gpu_view::{ExternalFrameRuntime, GpuContentRuntime};
use crate::renderer::ProducerWake;
use crate::renderer::effects::{AppliedFilterMetrics, FilteredRuntime};
use crate::renderer::mount::backdrop::{
    BackdropGroupKey, ChromeBackdropGroups, ChromeGroupKey, ChromeMemberPayload, ChromeParams,
    MaterialBackdropGroups, MaterialMembership, MemberBind,
};
use crate::renderer::recording::SceneResources;
use crate::text::TextService;
use crate::theme::live::Operand;

use super::engine_target::{
    install_engine_text, mount_chrome_group, mount_content_effect, mount_material_group,
    settle_chrome_groups,
};
use super::{FilterHandle, LayerTarget, MaterialTerms};

/// The Cherenkov GPU target's host: one per engine window surface.
pub struct CherenkovHost {
    pub engine: Rc<crate::engine::GpuEngine>,
    pub resources: Rc<SceneResources>,
    pub metrics: Arc<AppliedFilterMetrics>,
    /// The engine surface backdrop groups allocate on. Held weakly so the
    /// host never extends the surface past its window.
    pub surface: Weak<cherenkov::Surface<cherenkov_gpu::Gpu>>,
    /// The theme's material terms resolved on this engine at attach
    /// (water-rs/waterui#1788).
    pub materials: MaterialTerms<cherenkov::BackdropShader, cherenkov::ContentShader>,
    /// The window's device-creation chain, which external-frame sources
    /// import their planes onto.
    pub shared_device: cherenkov_gpu::interop::SharedDevice,
}

impl std::fmt::Debug for CherenkovHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CherenkovHost").finish_non_exhaustive()
    }
}

impl<E: crate::text::TextEngine> LayerTarget<E> for cherenkov_gpu::Gpu {
    type Host = CherenkovHost;
    type Group = cherenkov::BackdropGroup;
    type Shader = cherenkov::BackdropShader;
    type ContentShader = cherenkov::ContentShader;
    const BACKDROP_SHADER_REFUSAL: Option<&'static str> = None;

    #[cfg(hydrolysis_hosted)]
    fn mount_hosted(
        tx: &mut Transaction<'_, Self>,
        layer: &Layer,
        runtime: &crate::hosted::HostedRuntime,
        size: kurbo::Size,
    ) -> bool {
        let binding = (layer.id(), size);
        if *runtime.binding.borrow() == Some(binding) {
            return false;
        }
        tx[layer].content(runtime.hosted.at(size));
        runtime.binding.replace(Some(binding));
        true
    }

    fn resources(host: &CherenkovHost) -> &Rc<SceneResources> {
        &host.resources
    }

    fn install_text(host: &CherenkovHost, text: &Arc<TextService<E>>) {
        install_engine_text(&host.resources, &host.engine, text);
    }

    fn mount_gpu_content(
        host: &CherenkovHost,
        tx: &mut Transaction<'_, Self>,
        layer: &Layer,
        runtime: &mut GpuContentRuntime,
        pixels: (u32, u32),
        _wake: ProducerWake,
    ) {
        let runtime = &mut *runtime;
        let producer = runtime
            .producer
            .get_or_insert_with(|| host.engine.gpu_producer(runtime.view.take_engine_content()));
        let binding = (layer.id(), pixels);
        if runtime.binding != Some(binding) {
            tx[layer].content(producer.at(pixels));
            runtime.binding = Some(binding);
        }
        runtime.view.frame();
    }

    fn mount_external_frame(
        host: &CherenkovHost,
        tx: &mut Transaction<'_, Self>,
        layer: &Layer,
        runtime: &mut ExternalFrameRuntime,
        presented: PresentedSize,
        wake: ProducerWake,
    ) -> Option<(u32, u32)> {
        let receiver = runtime.receiver.get_or_insert_with(|| {
            let redraw = RedrawHandle::new(move || wake.request_redraw());
            let (producer, sink) = host.engine.frame_producer();
            runtime.producer = Some(producer);
            runtime.sink = Some(sink);
            runtime.view.stream().start(&host.shared_device, redraw)
        });
        receiver.report_presented(presented);
        if let Some(update) = receiver.take_source_rate()
            && let Some(sink) = &runtime.sink
        {
            match update {
                SourceRateUpdate::Unchanged => {}
                SourceRateUpdate::Clear => sink.set_source_rate(None),
                SourceRateUpdate::Set(rate) => sink.set_source_rate(Some(rate)),
                _ => contract_violation!(
                    "hydrolysis gpu target: unexpected SourceRateUpdate variant"
                ),
            }
        }
        // The UI-side pump runs before the drain, so a frame it hands the
        // source this pass is installed this pass.
        runtime.view.frame();
        if let Some(frame) = runtime.receiver.as_ref().and_then(FrameReceiver::take) {
            runtime.frame_pixels = Some(external_frame_plane_size(&frame));
            if let Some(sink) = &runtime.sink {
                sink.submit(frame);
            }
        }
        let pixels = runtime.frame_pixels?;
        let binding = (layer.id(), pixels);
        if runtime.binding != Some(binding) {
            if let Some(producer) = &runtime.producer {
                tx[layer].content(producer.at(pixels));
            }
            runtime.binding = Some(binding);
        }
        Some(pixels)
    }

    fn filter(host: &CherenkovHost, runtime: &mut FilteredRuntime) -> Option<FilterId> {
        let frozen_captured = runtime.take_frozen_captured();
        runtime.filter(|source| {
            let effect = match frozen_captured {
                Some(captured) => crate::renderer::effects::EngineEffect::new_frozen(
                    source,
                    Arc::clone(&host.metrics),
                    captured,
                ),
                None => {
                    crate::renderer::effects::EngineEffect::new(source, Arc::clone(&host.metrics))
                }
            };
            Some(FilterHandle::new(host.engine.effect(effect)))
        })
    }

    fn stretch_filter(
        host: &CherenkovHost,
        filter: OverscrollStretch<Reactive>,
    ) -> Option<FilterHandle> {
        Some(FilterHandle::new(host.engine.filter(filter)))
    }

    fn mount_material(
        host: &CherenkovHost,
        tx: &mut Transaction<'_, Self>,
        groups: &mut MaterialBackdropGroups<cherenkov::BackdropGroup, E>,
        layer: &Layer,
        key: BackdropGroupKey,
        display_scale: f64,
        membership: &MaterialMembership<E>,
        bind: MemberBind,
    ) {
        mount_material_group(
            &host.surface,
            tx,
            groups,
            layer,
            key,
            display_scale,
            membership,
            bind,
        );
    }

    fn clear_material(tx: &mut Transaction<'_, Self>, layer: &Layer) {
        tx[layer].clear_backdrop();
    }

    fn material_terms(host: &CherenkovHost) -> &MaterialTerms<Self::Shader, Self::ContentShader> {
        &host.materials
    }

    fn mount_content_effect(
        host: &CherenkovHost,
        tx: &mut Transaction<'_, Self>,
        layer: &Layer,
        shader: ContentShader,
        effect: &Operand<MaterialEffect>,
        display_scale: f64,
    ) {
        mount_content_effect(&host.materials, tx, layer, shader, effect, display_scale);
    }

    fn clear_content_effect(tx: &mut Transaction<'_, Self>, layer: &Layer) {
        tx[layer].clear_content_effect();
    }

    fn mount_chrome(
        host: &CherenkovHost,
        tx: &mut Transaction<'_, Self>,
        groups: &mut ChromeBackdropGroups<cherenkov::BackdropGroup, cherenkov::BackdropShader, E>,
        layer: &Layer,
        key: ChromeGroupKey,
        params: ChromeParams,
        display_scale: f64,
        membership: &MaterialMembership<E>,
        payload: impl FnOnce() -> ChromeMemberPayload<cherenkov::BackdropShader>,
        bind: MemberBind,
    ) {
        mount_chrome_group(
            &host.surface,
            tx,
            groups,
            layer,
            key,
            params,
            display_scale,
            membership,
            payload,
            bind,
        );
    }

    fn clear_chrome(tx: &mut Transaction<'_, Self>, layer: &Layer) {
        tx[layer].clear_backdrop();
    }

    fn settle_chrome(
        host: &CherenkovHost,
        tx: &mut Transaction<'_, Self>,
        groups: &mut ChromeBackdropGroups<cherenkov::BackdropGroup, cherenkov::BackdropShader, E>,
        display_scale: f64,
    ) {
        settle_chrome_groups(
            &host.surface,
            tx,
            groups,
            &host.materials.registry,
            display_scale,
        );
    }
}

fn external_frame_plane_size(frame: &cherenkov_gpu::interop::ExternalFrame) -> (u32, u32) {
    use cherenkov_gpu::interop::FramePlanes;
    match &frame.planes {
        FramePlanes::Yuv { y, .. } => (y.width(), y.height()),
        FramePlanes::Rgb { plane, .. } => (plane.width(), plane.height()),
        #[cfg(all(unix, not(target_vendor = "apple")))]
        FramePlanes::Native(frame) => frame.size(),
    }
}
