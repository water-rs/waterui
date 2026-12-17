//! The HWUI layer target: the mount's commit seam for the Android
//! `RenderNode` backend. Primitive, text and picture recording are fully
//! supported, `FilteredView` and the overscroll stretch lower to native
//! `RenderEffect` chains, and within-window `Material` (`Regular`, `Thick`,
//! `UltraThick`) lowers to quarter-resolution `RenderNode` backdrop captures
//! filtered by the colour-then-blur `RenderEffect` chain
//! (`luma_curve.agsl` + `createBlurEffect`, matching water-rs/waterui#1854).
//! Custom WGSL backdrop shaders (`ChromeMaterial`) have no HWUI pipeline and
//! remain explicit contract refusals.

use std::convert::Infallible;
use std::rc::Rc;
use std::sync::Arc;

use waterui_core::contract_violation;

use cherenkov_record::{
    FilterId, Layer, MaterialRegistry, ResourceError, TextLayoutId, Transaction,
};
use waterui_graphics::backend::filtrate::filters::OverscrollStretch;
use waterui_graphics::backend::{
    AnyEffect, Handle, Reactive, ResourceHandle, TextBackend, TextRegistration, TextRequest,
};

#[cfg(hydrolysis_gpu)]
use crate::gpu_view::{ExternalFrameRuntime, GpuContentRuntime};
use crate::hwui::HwuiTarget;
use crate::hwui::text::TextLayoutResource;
#[cfg(hydrolysis_gpu)]
use crate::renderer::ProducerWake;
use crate::renderer::effects::FilteredRuntime;
use crate::renderer::mount::backdrop::{
    BackdropGroupKey, ChromeBackdropGroups, ChromeGroupKey, ChromeMemberPayload, ChromeParams,
    MaterialBackdropGroups, MaterialMembership, MemberBind, MemberJoin, Unbound,
};
use crate::renderer::mount::target::{FilterHandle, LayerTarget, MaterialTerms};
use crate::renderer::recording::SceneResources;
use crate::text::TextService;
use crate::text::{CanvasLayout, shape_canvas_text};

/// The HWUI target's host: the session's shared resource tables and the
/// theme's material registry. No engine handles — `Shader` is `Infallible`.
pub struct HwuiHost {
    resources: Rc<SceneResources>,
    /// The target's resource owner: effect registrations go through it.
    backend: Rc<crate::hwui::HwuiResources>,
    /// The redraw a registered effect's parameter watches fire.
    effect_wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    materials: MaterialTerms<Infallible, Infallible>,
}

impl HwuiHost {
    /// A host whose registered resources live in `backend` and whose
    /// material registry is `registry` (empty `shaders` — the mount's
    /// attach assertion requires an empty registry for this target).
    #[expect(
        clippy::zero_sized_map_values,
        reason = "the target has no shader handles: Infallible makes this shared registry map uninhabited"
    )]
    pub fn new(
        backend: Rc<crate::hwui::HwuiResources>,
        registry: Rc<MaterialRegistry>,
        effect_wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            resources: Rc::new(SceneResources::over(
                waterui_graphics::backend::SceneResources::with_shaders(
                    Rc::clone(&backend),
                    backend.clone(),
                ),
            )),
            backend,
            effect_wake,
            materials: MaterialTerms {
                registry,
                shaders: rustc_hash::FxHashMap::default(),
                content_shaders: rustc_hash::FxHashMap::default(),
            },
        }
    }
}

/// Canvas text on the HWUI target: laid out by the platform's text stack
/// and drawn from the platform layout, which the registration leases.
struct HwuiText<E: crate::text::TextEngine> {
    service: Arc<TextService<E>>,
}

/// A platform text layout's lease, as the registration holds it.
struct PlatformLayout(Arc<TextLayoutResource>);

impl ResourceHandle for PlatformLayout {
    type Id = TextLayoutId;

    fn id(&self) -> TextLayoutId {
        self.0.id()
    }
}

impl<E: crate::text::TextEngine> TextBackend for HwuiText<E> {
    fn register_text(
        &self,
        request: TextRequest,
    ) -> Result<Option<TextRegistration>, ResourceError> {
        let Some(CanvasLayout { layout, size }) = shape_canvas_text(&self.service, &request) else {
            return Ok(None);
        };
        Ok(self
            .service
            .platform_text(&layout)
            .map(|lease| TextRegistration::new(Handle::new(PlatformLayout(lease)), size)))
    }
}

impl<E: crate::text::TextEngine> LayerTarget<E> for HwuiTarget {
    type Host = HwuiHost;
    type Group = crate::hwui::HwuiBackdropGroup;
    type Shader = Infallible;
    type ContentShader = Infallible;

    const BACKDROP_SHADER_REFUSAL: Option<&'static str> =
        Some("the HWUI render target has no backdrop shaders");

    fn resources(host: &Self::Host) -> &Rc<SceneResources> {
        &host.resources
    }

    fn install_text(host: &Self::Host, text: &Arc<TextService<E>>) {
        host.resources.install_text(text, || {
            Rc::new(HwuiText {
                service: Arc::clone(text),
            })
        });
    }

    #[cfg(hydrolysis_hwui_gpu)]
    fn mount_gpu_content(
        _host: &Self::Host,
        _tx: &mut Transaction<'_, Self>,
        _layer: &Layer,
        runtime: &mut GpuContentRuntime,
        _pixels: (u32, u32),
        wake: ProducerWake,
    ) {
        // The view renders into its own surface at the size the host laid
        // it out at, so the layer's pixel size does not apply.
        runtime.hosted.pump(&mut runtime.view, &wake);
    }

    #[cfg(hydrolysis_hwui_gpu)]
    fn mount_external_frame(
        _host: &Self::Host,
        _tx: &mut Transaction<'_, Self>,
        _layer: &Layer,
        runtime: &mut ExternalFrameRuntime,
        _presented: waterui_graphics::gpu::PresentedSize,
        wake: ProducerWake,
    ) -> Option<(u32, u32)> {
        runtime.hosted.pump(&mut runtime.view, &wake);
        // The surface stretches the frame itself: the install layer keeps
        // its identity transform.
        None
    }

    /// Host builds compile the HWUI target for tests only; GPU content is
    /// hosted by the Android runner.
    #[cfg(all(hydrolysis_gpu, not(hydrolysis_hwui_gpu)))]
    fn mount_gpu_content(
        _host: &Self::Host,
        _tx: &mut Transaction<'_, Self>,
        _layer: &Layer,
        _runtime: &mut GpuContentRuntime,
        _pixels: (u32, u32),
        _wake: ProducerWake,
    ) {
        contract_violation!(
            "hydrolysis HWUI: GpuView is hosted by the Android runner built with the \
             `gpu` feature; the content is not drawn"
        );
    }

    #[cfg(all(hydrolysis_gpu, not(hydrolysis_hwui_gpu)))]
    fn mount_external_frame(
        _host: &Self::Host,
        _tx: &mut Transaction<'_, Self>,
        _layer: &Layer,
        _runtime: &mut ExternalFrameRuntime,
        _presented: waterui_graphics::gpu::PresentedSize,
        _wake: ProducerWake,
    ) -> Option<(u32, u32)> {
        contract_violation!(
            "hydrolysis HWUI: ExternalFrameView is hosted by the Android runner built with the \
             `gpu` feature; no frame is bound"
        );
        None
    }

    fn filter(host: &Self::Host, runtime: &mut FilteredRuntime) -> Option<FilterId> {
        runtime.filter(|source| {
            match host
                .backend
                .register_filter(source, host.effect_wake.clone())
            {
                Ok(registration) => Some(FilterHandle::new(registration)),
                Err(error) => {
                    contract_violation!(
                        "hydrolysis HWUI: the filter cannot be registered ({error}); \
                         the layer draws without it"
                    );
                    None
                }
            }
        })
    }

    fn stretch_filter(
        host: &Self::Host,
        filter: OverscrollStretch<Reactive>,
    ) -> Option<FilterHandle> {
        match host
            .backend
            .register_filter(AnyEffect::filter(filter), host.effect_wake.clone())
        {
            Ok(registration) => Some(FilterHandle::new(registration)),
            Err(error) => {
                contract_violation!(
                    "hydrolysis HWUI: the overscroll stretch filter cannot be registered \
                     ({error}); the layer draws without it"
                );
                None
            }
        }
    }

    fn mount_material(
        host: &Self::Host,
        tx: &mut Transaction<'_, Self>,
        groups: &mut MaterialBackdropGroups<Self::Group, E>,
        layer: &Layer,
        key: BackdropGroupKey,
        display_scale: f64,
        membership: &MaterialMembership<E>,
        bind: MemberBind,
    ) {
        groups.join(
            tx,
            key,
            key.runtime(),
            display_scale,
            MemberJoin {
                layer,
                membership,
                payload: || (),
                resolve: super::layers::NodeLayers::frame_layer,
            },
            (
                |runtime: &crate::renderer::material::MaterialRuntime, scale| {
                    let tone = runtime.tone();
                    let spec = crate::hwui::MaterialBackdropSpec {
                        curve: tone.curve,
                        amount: tone.amount,
                        chroma: tone.chroma,
                        offset: tone.offset,
                        sigma_pt: runtime.sigma(),
                        capture_scale: crate::renderer::material::CAPTURE_SCALE,
                        display_scale: scale,
                        canvas: key.canvas,
                        anchor: key.anchor,
                    };
                    host.backend
                        .register_material_backdrop(spec)
                        .map_err(|error| {
                            contract_violation!(
                                "hydrolysis HWUI: within-window Material backdrop group failed to \
                                 register ({error}); the layer joins no backdrop group"
                            );
                            Unbound
                        })
                },
                |tx: &mut Transaction<'_, Self>,
                 member: &Layer,
                 _payload: &(),
                 group: &Self::Group,
                 _scale: f64| {
                    tx[member].backdrop(group.sample());
                    Ok(())
                },
            ),
            bind,
        );
    }

    fn clear_material(tx: &mut Transaction<'_, Self>, layer: &Layer) {
        tx[layer].clear_backdrop();
    }

    fn material_terms(host: &Self::Host) -> &MaterialTerms<Self::Shader, Self::ContentShader> {
        &host.materials
    }

    fn mount_chrome(
        _host: &Self::Host,
        _tx: &mut Transaction<'_, Self>,
        _groups: &mut ChromeBackdropGroups<Self::Group, Self::Shader, E>,
        _layer: &Layer,
        _key: ChromeGroupKey,
        _params: ChromeParams,
        _display_scale: f64,
        _membership: &MaterialMembership<E>,
        _payload: impl FnOnce() -> ChromeMemberPayload<Self::Shader>,
        _bind: MemberBind,
    ) {
        contract_violation!(
            "hydrolysis HWUI: ChromeMaterial backdrop shaders are not supported by the Android \
             HWUI RenderNode target; the layer joins no chrome group"
        );
    }
}

use crate::hwui::{HwuiResources, HwuiSurface};
use crate::renderer::HydrolysisRenderer;
use crate::renderer::mount::Mount;

#[cfg_attr(
    hydrolysis_cherenkov,
    expect(
        dead_code,
        reason = "the Android HWUI runner is the only caller; test builds keep the methods alongside the mount's contract surface"
    )
)]
impl<E: crate::text::TextEngine> HydrolysisRenderer<E> {
    /// The mount and host of `surface`: the HWUI peer of the compositor's
    /// window mount, built against the renderer's material registry.
    pub(crate) fn mount_hwui(
        &self,
        surface: &HwuiSurface,
        resources: Rc<HwuiResources>,
        effect_wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> (Mount<HwuiTarget, E>, HwuiHost) {
        let host = HwuiHost::new(resources, Rc::clone(&self.material_registry), effect_wake);
        let mount = Mount::new(Rc::clone(surface.shared()), &self.material_registry);
        (mount, host)
    }

    /// The platform views staged this frame, as `(layer, view, bounds)`
    /// bindings the surface binds into their owner's `RenderNode`.
    /// `out` is cleared and refilled — expired owners simply drop out.
    pub(crate) fn platform_view_bindings(&self, out: &mut Vec<crate::hwui::PlatformViewBinding>) {
        out.clear();
        for staged in &self.core.materialized_platform_views {
            let Some(owner) = staged.owner.upgrade() else {
                continue;
            };
            let retained = owner.retained();
            let borrowed = retained.layers.borrow();
            let Some(layers) = borrowed.as_ref() else {
                continue;
            };
            out.push(crate::hwui::PlatformViewBinding::new(
                layers.frame().id(),
                staged.placement.id(),
                staged.local,
            ));
        }
    }

    /// The platform view that owns a touch at host pixel `point`: the
    /// topmost view `encoder` draws there, unless an interactive target
    /// painted above it covers the point — the rule every backend applies
    /// to embedded native views. `scale` is the density the touch edge
    /// divides host pixels by.
    ///
    /// # Errors
    ///
    /// A [`crate::hwui::HwuiError`] when a layer's projective pose is
    /// degenerate.
    pub(crate) fn platform_view_hit(
        &self,
        encoder: &crate::hwui::Encoder,
        point: kurbo::Point,
        scale: f64,
    ) -> Result<Option<u64>, crate::hwui::HwuiError> {
        let view = encoder.platform_view_at(point)?;
        let logical = kurbo::Point::new(point.x / scale, point.y / scale);
        Ok(view.filter(|view| !self.core.platform_view_occluded(*view, logical)))
    }
}
