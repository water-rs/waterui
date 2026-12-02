//! Apple realization of
//! [`CameraPreviewConfig`](waterui_backend_core::media::camera::CameraPreviewConfig):
//! zero-copy GPU external-frame layer hosted inside a clipped native view with
//! reactive `ContentMode` framing, Core Animation / `UIKit` mirroring and
//! orientation transforms, and native `Image` accessibility.

use alloc::rc::Rc;

use cocoa_ui::accessibility::{self as a11y, Role};
#[cfg(target_os = "macos")]
use cocoa_ui::appkit::HostView;
#[cfg(target_os = "macos")]
use cocoa_ui::layer;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::HostView;
use cocoa_ui::{PlatformView, Rect, Retained, view};
use nami::{Computed, Signal as _};
use objc2_foundation::NSString;
use waterui_backend_core::media::camera::{
    CameraOrientation, CameraPreviewConfig, camera_preview_frame_rect,
};
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect as LayoutRect, ResolvedExtent, Size, StretchAxis, SubView,
    ViewDimensions,
};
use waterui_layout::ContentMode;

use crate::components::accessibility_metadata::target;
use crate::components::gpu_surface::realize_external_frame_view;
use crate::contract::{KeepAlive, NativeLeaf, RenderContext};

struct CameraPreviewSubView;

impl SubView for CameraPreviewSubView {
    fn resolve_extent(
        &self,
        bounds: LayoutRect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        let width = proposal.width.unwrap_or(320.0).max(0.0);
        let height = proposal.height.unwrap_or(240.0).max(0.0);
        ViewDimensions::new(Size::new(width, height))
    }

    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Both
    }

    fn priority(&self) -> i32 {
        0
    }
}

struct PreviewState {
    host: Retained<HostView>,
    surface_leaf: NativeLeaf,
    content_mode: Computed<ContentMode>,
    mirrored: Computed<bool>,
    orientation: Computed<CameraOrientation>,
    resolution: Computed<Option<(u32, u32)>>,
}

impl PreviewState {
    fn apply_layout_and_transform(&self) {
        let bounds = view::bounds(&self.host);
        #[allow(clippy::cast_possible_truncation)]
        let container = Size::new(bounds.size.width as f32, bounds.size.height as f32);
        let content_mode = self.content_mode.snapshot();
        let mirrored = self.mirrored.snapshot();
        let orientation = self.orientation.snapshot();
        let resolution = self.resolution.snapshot();

        let (fx, fy, fw, fh) =
            camera_preview_frame_rect(container, resolution, content_mode, orientation);
        let (draw_w, draw_h) = if orientation.swaps_dimensions() {
            (f64::from(fh), f64::from(fw))
        } else {
            (f64::from(fw), f64::from(fh))
        };
        let cx = f64::from(fw).mul_add(0.5, bounds.origin.x + f64::from(fx));
        let cy = f64::from(fh).mul_add(0.5, bounds.origin.y + f64::from(fy));
        let frame = Rect::new(
            draw_w.mul_add(-0.5, cx),
            draw_h.mul_add(-0.5, cy),
            draw_w,
            draw_h,
        );
        let surface_view = self.surface_leaf.view();
        view::set_frame(surface_view, frame);
        apply_surface_transform(surface_view, draw_w, draw_h, mirrored, orientation);
    }
}

fn apply_surface_transform(
    surface_view: &PlatformView,
    width: f64,
    height: f64,
    mirrored: bool,
    orientation: CameraOrientation,
) {
    let sx = if mirrored { -1.0_f64 } else { 1.0_f64 };
    let angle = f64::from(orientation.clockwise_degrees().to_radians());

    #[cfg(target_os = "macos")]
    {
        use objc2_quartz_core::CATransform3D;
        if let Some(surface_layer) = layer::layer_of(surface_view) {
            let cx = width * 0.5;
            let cy = height * 0.5;
            let back = CATransform3D::new_translation(-cx, -cy, 0.0);
            let scale = CATransform3D::new_scale(sx, 1.0, 1.0);
            let rotate = CATransform3D::new_rotation(angle, 0.0, 0.0, 1.0);
            let to_centre = CATransform3D::new_translation(cx, cy, 0.0);
            let transform = back.concat(rotate).concat(scale).concat(to_centre);
            surface_layer.setTransform(transform);
        }
    }

    #[cfg(target_os = "ios")]
    {
        use cocoa_ui::objc2_core_foundation::CGAffineTransform;
        let _ = (width, height);
        let (sin, cos) = angle.sin_cos();
        let transform = CGAffineTransform {
            a: sx * cos,
            b: sin,
            c: -sx * sin,
            d: cos,
            tx: 0.0,
            ty: 0.0,
        };
        view::set_transform(surface_view, transform);
    }
}

fn configure_clip(host: &HostView) {
    #[cfg(target_os = "ios")]
    host.setClipsToBounds(true);
    #[cfg(target_os = "macos")]
    if let Some(host_layer) = layer::layer_of(host) {
        host_layer.setMasksToBounds(true);
    }
}

/// Realizes a [`CameraPreviewConfig`] on `AppKit` or `UIKit`.
pub fn realize_camera_preview(config: CameraPreviewConfig, ctx: &RenderContext<'_>) -> NativeLeaf {
    let (session, content_mode, mirrored, orientation, external_view) =
        config.into_parts_with_external_view();
    let resolution = session.resolution();

    let host = HostView::new(ctx.mtm(), Rect::ZERO);
    configure_clip(&host);

    let surface_leaf = realize_external_frame_view(external_view, ctx);
    view::add_subview(&host, surface_leaf.view());

    let state = Rc::new(PreviewState {
        host: host.clone(),
        surface_leaf,
        content_mode: content_mode.clone(),
        mirrored: mirrored.clone(),
        orientation: orientation.clone(),
        resolution: resolution.clone(),
    });
    state.apply_layout_and_transform();

    host.set_layout_handler({
        let state = Rc::clone(&state);
        move |_host_view| {
            state.apply_layout_and_transform();
        }
    });

    let mut keep = KeepAlive::default();
    keep.keep(content_mode.watch({
        let state = Rc::clone(&state);
        move |_| state.apply_layout_and_transform()
    }));
    keep.keep(mirrored.watch({
        let state = Rc::clone(&state);
        move |_| state.apply_layout_and_transform()
    }));
    keep.keep(orientation.watch({
        let state = Rc::clone(&state);
        move |_| state.apply_layout_and_transform()
    }));
    keep.keep(resolution.watch({
        let state = Rc::clone(&state);
        move |_| state.apply_layout_and_transform()
    }));

    let mut leaf = NativeLeaf::new(&*host, CameraPreviewSubView);
    let a11y_target = view::retain_base(leaf.view());
    a11y::set_role(target::of(&a11y_target), Role::Image);
    a11y::exclude_children(target::of(&a11y_target));
    a11y::set_label(
        target::of(&a11y_target),
        &NSString::from_str("Camera preview"),
    );
    leaf.keep(a11y_target);
    leaf.keep(keep);
    leaf.keep(state);
    leaf
}
