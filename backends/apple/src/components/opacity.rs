//! The `opacity` metadata: `Metadata<Opacity>` wrapped around a child.
//!
//! Mirrors `WuiOpacity`: a transparent `HostView` container that sets the
//! wrapper's own alpha — `UIView.alpha` / `NSView.alphaValue` — so the whole
//! subtree composites at the metadata's opacity. Every change animates
//! through `withPlatformAnimation` and calls
//! `invalidateCapturedRendering` so a cached capture re-renders.

use alloc::rc::Rc;

#[cfg(target_os = "macos")]
use cocoa_ui::objc2_foundation::ns_string;
use cocoa_ui::{PlatformView, Rect, view};
#[cfg(target_os = "macos")]
use cocoa_ui::{core_animation, layer};
use nami::Signal;
#[cfg(target_os = "macos")]
use waterui_animation::animation::ChangeAnimation;
use waterui_core::Metadata;
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect as LayoutRect, ResolvedExtent, StretchAxis, SubView,
    ViewDimensions,
};
use waterui_shape::filter::Opacity;

use crate::contract::{Held, Mounted, NativeLeaf};
use crate::proposal;

use crate::contract::RenderContext;
#[cfg(target_os = "macos")]
use cocoa_ui::appkit::HostView;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::HostView;

/// `applyOpacity`: the alpha lands on the wrapper, then any captured
/// rendering is invalidated.
///
/// An `alpha` outside `0.0…=1.0` — the `precondition` `WuiOpacity` declared —
/// is a contract violation of the caller; the nearest valid alpha applies.
fn apply_opacity(alpha: f32, host: &PlatformView) {
    let alpha = if (0.0..=1.0).contains(&alpha) {
        alpha
    } else {
        waterui_core::contract_violation!(
            "Metadata<Opacity> value out of range: {alpha}; the nearest value in 0.0..=1.0 applies"
        );
        alpha.clamp(0.0, 1.0)
    };
    view::set_alpha(host, f64::from(alpha));
    view::invalidate_captured_rendering(host);
}

/// The leaf's live state: the mounted child.
struct OpacityState {
    /// The mounted content.
    child: Mounted,
}

impl core::fmt::Debug for OpacityState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OpacityState").finish_non_exhaustive()
    }
}

/// The wrapper's layout face: the content's answers everywhere.
struct OpacitySubView {
    /// The leaf's state.
    state: Rc<OpacityState>,
}

impl core::fmt::Debug for OpacitySubView {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OpacitySubView").finish_non_exhaustive()
    }
}

impl SubView for OpacitySubView {
    fn resolve_extent(
        &self,
        bounds: LayoutRect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        self.state.child.layout().resolve_extent(bounds, proposal)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.state.child.layout().measure(proposal)
    }

    fn stretch_axis(&self) -> StretchAxis {
        self.state.child.layout().stretch_axis()
    }

    fn priority(&self) -> i32 {
        self.state.child.layout().priority()
    }

    fn is_empty(&self) -> bool {
        self.state.child.layout().is_empty()
    }
}

/// The `opacity` realization.
pub fn realize_opacity_metadata(
    metadata: Metadata<Opacity, Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    let mtm = ctx.mtm();
    let host = HostView::new(mtm, Rect::ZERO);
    let child_leaf = ctx.realize(metadata.content);
    let inherited_clip = child_leaf.clip_shape_handle();
    let mounted = child_leaf.mount(&host);
    // §7.1: the fill answer resolves through the `cocoaUiPrimaryContent`
    // chain — `Color.opacity(..)` in a background slot stays a fill.
    crate::primary_content::forward(&host, mounted.view());
    view::set_translates_autoresizing(mounted.view(), true);

    let state = Rc::new(OpacityState { child: mounted });

    // The content always fills the wrapper.
    host.set_layout_handler({
        let state = Rc::clone(&state);
        move |host_view| {
            view::set_frame(state.child.view(), view::bounds(host_view));
        }
    });

    // `setPlacementProposal`: the proposal selected for this wrapper is
    // the proposal its content was negotiated with.
    let sink_guard = proposal::register_sink(&host, {
        let state = Rc::clone(&state);
        move |selected| {
            proposal::deliver(state.child.view(), selected);
        }
    });

    let mut leaf = NativeLeaf::new(
        &*host,
        OpacitySubView {
            state: Rc::clone(&state),
        },
    );
    leaf.keep(sink_guard);

    let value = metadata.value.value();
    apply_opacity(value.snapshot(), &host);
    leaf.watch(value, {
        move |wctx| {
            let next = *wctx.value();
            #[cfg(target_os = "ios")]
            crate::animation::with_platform_animation(wctx.metadata(), {
                let host = host.clone();
                move || apply_opacity(next, &host)
            });
            #[cfg(target_os = "macos")]
            {
                if let Some(animation) = ChangeAnimation::of(wctx.metadata()).animation() {
                    let clamped = if (0.0..=1.0).contains(&next) {
                        next
                    } else {
                        next.clamp(0.0, 1.0)
                    };
                    layer::ensure_layer(&host);
                    let host_layer = layer::layer_of(&host)
                        .expect("an opacity wrapper with animation is layer-backed");
                    let playback = crate::animation::timing(&animation);
                    let host_for_model = host.clone();
                    core_animation::animate_layer_opacity(
                        &host_layer,
                        f64::from(clamped),
                        "wuiOpacity",
                        playback,
                        move || apply_opacity(next, &host_for_model),
                    );
                } else {
                    if let Some(host_layer) = layer::layer_of(&host) {
                        host_layer.removeAnimationForKey(ns_string!("wuiOpacity"));
                    }
                    core_animation::without_animation(|| apply_opacity(next, &host));
                }
            }
        }
    });
    leaf.set_clip_shape_handle(inherited_clip);
    leaf.keep(state);
    leaf
}
