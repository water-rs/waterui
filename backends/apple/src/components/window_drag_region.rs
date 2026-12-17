//! The `window_drag_region` metadata: `Metadata<WindowDragRegion>` wrapped around a child.
//!
//! On macOS, a transparent `HostView` intercepts unhandled primary mouse-down
//! events that bubble past interactive descendants and initiates a native
//! `NSWindow.performWindowDrag(with:)` move. On iOS there is no window drag
//! chrome, so the metadata realizes its child directly.

use waterui_core::Metadata;
use waterui_interaction::interaction::WindowDragRegion;

use crate::contract::{Held, NativeLeaf, RenderContext};

/// The `window_drag_region` realization.
#[cfg(target_os = "macos")]
pub fn realize_window_drag_region_metadata(
    metadata: Metadata<WindowDragRegion, Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    use alloc::rc::Rc;
    use core::cell::RefCell;

    use cocoa_ui::appkit::HostView;
    use cocoa_ui::{Rect, view};
    use waterui_core::layout::{
        LayoutError, ProposalSize, Rect as LayoutRect, ResolvedExtent, StretchAxis, SubView,
        ViewDimensions,
    };

    use crate::contract::Mounted;
    use crate::proposal;

    struct DragRegionSubView {
        child: Rc<RefCell<Mounted>>,
    }

    impl core::fmt::Debug for DragRegionSubView {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("DragRegionSubView").finish_non_exhaustive()
        }
    }

    impl SubView for DragRegionSubView {
        fn resolve_extent(
            &self,
            bounds: LayoutRect,
            proposal: ProposalSize,
        ) -> Result<ResolvedExtent, LayoutError> {
            self.child
                .borrow()
                .layout()
                .resolve_extent(bounds, proposal)
        }

        fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
            self.child.borrow().layout().measure(proposal)
        }

        fn stretch_axis(&self) -> StretchAxis {
            self.child.borrow().layout().stretch_axis()
        }

        fn priority(&self) -> i32 {
            self.child.borrow().layout().priority()
        }
    }

    let mtm = ctx.mtm();
    let host = HostView::new(mtm, Rect::ZERO);
    let mounted = ctx.realize(metadata.content).mount(&host);
    crate::primary_content::forward(&host, mounted.view());
    view::set_translates_autoresizing(mounted.view(), true);

    let child = Rc::new(RefCell::new(mounted));

    host.set_mouse_down_handler(|host, event| {
        if let Some(window) = host.window() {
            window.performWindowDragWithEvent(event);
        }
    });

    host.set_layout_handler({
        let child = Rc::clone(&child);
        move |host| {
            view::set_frame(child.borrow().view(), view::bounds(host));
        }
    });

    let sink_guard = proposal::register_sink(&host, {
        let child = Rc::clone(&child);
        move |selected| {
            proposal::deliver(child.borrow().view(), selected);
        }
    });

    let mut leaf = NativeLeaf::new(
        &*host,
        DragRegionSubView {
            child: Rc::clone(&child),
        },
    );
    leaf.keep(sink_guard);
    leaf.keep(child);
    leaf
}

/// The `window_drag_region` realization on iOS: no draggable window chrome, so
/// the content realizes directly without an extra wrapper view.
#[cfg(target_os = "ios")]
pub fn realize_window_drag_region_metadata(
    metadata: Metadata<WindowDragRegion, Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    ctx.realize(metadata.content)
}
