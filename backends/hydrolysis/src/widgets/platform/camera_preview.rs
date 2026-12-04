//! Hydrolysis realization of
//! [`CameraPreviewConfig`](waterui_backend_core::media::camera::CameraPreviewConfig):
//! zero-copy GPU external-frame presentation with reactive `ContentMode`,
//! horizontal mirroring, orientation rotation, and AccessKit `Image` semantics.

use std::cell::RefCell;
use std::rc::Rc;

use crate::renderer::{HydroState, RetainedSubview, SemanticCore, WidgetRenderContext};
use crate::text::TextEngine;
#[cfg(feature = "accessibility")]
use accesskit::{Node as AccessibilityNode, Role as AccessibilityNodeRole};
use kurbo::{Affine, Point, Rect};
use nami::Computed;
use waterui_backend_core::media::camera::{
    CameraOrientation, CameraPreviewConfig, CameraSession, CameraSessionState,
    camera_preview_frame_rect,
};
use waterui_core::Environment;
use waterui_core::layout::{ProposalSize, Size as LayoutSize, ViewDimensions};
use waterui_layout::ContentMode;

/// Retained Hydrolysis render state for a [`CameraPreviewConfig`].
pub struct CameraPreviewRenderState<E: TextEngine> {
    session: CameraSession,
    content_mode: Computed<ContentMode>,
    mirrored: Computed<bool>,
    orientation: Computed<CameraOrientation>,
    surface: RetainedSubview<E>,
}

impl<E: TextEngine> CameraPreviewRenderState<E> {
    pub(crate) fn from_config(config: CameraPreviewConfig) -> Self {
        let (session, content_mode, mirrored, orientation, external) =
            config.into_parts_with_external_view();
        Self {
            session,
            content_mode,
            mirrored,
            orientation,
            surface: RetainedSubview::new(external),
        }
    }

    pub(crate) fn prebuild_surface(&mut self, renderer: &mut SemanticCore<E>, env: &Environment) {
        self.surface.ensure_built(renderer, env);
    }
}

pub fn measure_camera_preview_node<E: TextEngine>(
    _state: &CameraPreviewRenderState<E>,
    proposal: ProposalSize,
    _hydro: &mut HydroState<E>,
    _env: &Environment,
    _theme: &Rc<dyn crate::theme::WidgetTheme>,
) -> ViewDimensions {
    let width = proposal.width.unwrap_or(320.0).max(0.0);
    let height = proposal.height.unwrap_or(240.0).max(0.0);
    ViewDimensions::new(LayoutSize::new(width, height))
}

pub fn render_camera_preview_node<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<CameraPreviewRenderState<E>>>,
    env: &Environment,
) {
    let (content_mode_sig, mirrored_sig, orientation_sig, resolution_sig, state_sig) = {
        let st = state.borrow();
        (
            st.content_mode.clone(),
            st.mirrored.clone(),
            st.orientation.clone(),
            st.session.resolution(),
            st.session.state(),
        )
    };

    let content_mode = ctx.renderer_mut().read_signal(&content_mode_sig);
    let mirrored = ctx.renderer_mut().read_signal(&mirrored_sig);
    let orientation = ctx.renderer_mut().read_signal(&orientation_sig);
    let resolution = ctx.renderer_mut().read_signal(&resolution_sig);
    let session_state = ctx.renderer_mut().read_signal(&state_sig);

    let bounds = ctx.bounds;
    let container = LayoutSize::new(
        crate::num_cast::f64_as_f32(bounds.width()),
        crate::num_cast::f64_as_f32(bounds.height()),
    );
    let (fx, fy, fw, fh) =
        camera_preview_frame_rect(container, resolution, content_mode, orientation);
    let (draw_w, draw_h) = if orientation.swaps_dimensions() {
        (f64::from(fh), f64::from(fw))
    } else {
        (f64::from(fw), f64::from(fh))
    };
    let local_rect = Rect::from_origin_size(Point::ZERO, kurbo::Size::new(draw_w, draw_h));
    let proposal = ProposalSize::new(
        Some(crate::num_cast::f64_as_f32(draw_w)),
        Some(crate::num_cast::f64_as_f32(draw_h)),
    );

    let cx = f64::from(fw).mul_add(0.5, bounds.x0 + f64::from(fx));
    let cy = f64::from(fh).mul_add(0.5, bounds.y0 + f64::from(fy));
    let mirror_scale = if mirrored {
        Affine::scale_non_uniform(-1.0, 1.0)
    } else {
        Affine::IDENTITY
    };
    let rotate = Affine::rotate(f64::from(orientation.clockwise_degrees().to_radians()));
    let transform = Affine::translate((cx, cy))
        * mirror_scale
        * rotate
        * Affine::translate((-draw_w * 0.5, -draw_h * 0.5));

    let safe_area = ctx.safe_area_for(bounds);
    let clip_key = crate::renderer::mount::ScopeKey {
        role: "camera-preview",
        item: 0,
    };
    ctx.with_scope(clip_key, 1.0, bounds, |ctx| {
        let child_ctx = ctx.child(transform, local_rect);
        let mut st = state.borrow_mut();
        st.surface.place(
            ctx.renderer_mut(),
            child_ctx,
            env,
            proposal,
            local_rect,
            safe_area,
        );
    });

    #[cfg(feature = "accessibility")]
    if !ctx.renderer_mut().is_accessibility_hidden(env) {
        register_camera_preview_accessibility(
            ctx.renderer_mut(),
            Some(bounds),
            &session_state,
            content_mode,
            mirrored,
            env,
        );
    }
    #[cfg(not(feature = "accessibility"))]
    let _ = session_state;
}

#[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
pub fn emit_camera_preview_accessibility<E: TextEngine>(
    renderer: &mut SemanticCore<E>,
    state: &Rc<RefCell<CameraPreviewRenderState<E>>>,
    env: &Environment,
) {
    if renderer.is_accessibility_hidden(env) {
        return;
    }
    let (content_mode_sig, mirrored_sig, state_sig) = {
        let st = state.borrow();
        (
            st.content_mode.clone(),
            st.mirrored.clone(),
            st.session.state(),
        )
    };
    let content_mode = renderer.read_signal(&content_mode_sig);
    let mirrored = renderer.read_signal(&mirrored_sig);
    let session_state = renderer.read_signal(&state_sig);
    register_camera_preview_accessibility(
        renderer,
        None,
        &session_state,
        content_mode,
        mirrored,
        env,
    );
}

#[cfg(feature = "accessibility")]
fn register_camera_preview_accessibility<E: TextEngine>(
    renderer: &mut SemanticCore<E>,
    bounds: Option<Rect>,
    session_state: &CameraSessionState,
    content_mode: ContentMode,
    mirrored: bool,
    env: &Environment,
) {
    let mut node = AccessibilityNode::new(AccessibilityNodeRole::Image);
    let label = renderer
        .resolve_accessibility_label(env, Some(String::from("Camera preview")))
        .unwrap_or_else(|| String::from("Camera preview"));
    node.set_label(label);
    let status = match session_state {
        CameraSessionState::Idle => String::from("Idle"),
        CameraSessionState::Starting => String::from("Starting"),
        CameraSessionState::Running { width, height } => format!("{width}x{height}"),
        CameraSessionState::Error(msg) => format!("Error: {msg}"),
        _ => String::from("Active"),
    };
    let mode_label = match content_mode {
        ContentMode::Fit => "fit",
        ContentMode::Fill => "fill",
    };
    let value = if mirrored {
        format!("{status}, {mode_label}, mirrored")
    } else {
        format!("{status}, {mode_label}")
    };
    if let Some(resolved_value) = renderer.resolve_accessibility_value(env, Some(value)) {
        node.set_value(resolved_value);
    }
    match bounds {
        Some(bounds) => {
            let _ = renderer.register_accessibility_node(node, bounds, env, None);
        }
        None => {
            let _ = renderer.register_accessibility_node_semantic(node, env, None);
        }
    }
}
