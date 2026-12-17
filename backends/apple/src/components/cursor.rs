//! The `cursor` metadata: `Metadata<Cursor>` wrapped around a child.
//!
//! Mirrors `WuiCursor`. On `AppKit` a tracking area
//! (`mouseEnteredAndExited` + `cursorUpdate` + `activeInKeyWindow` +
//! `inVisibleRect`) applies the style on entry and the arrow on exit; the
//! style watcher re-applies while the pointer is inside. On `UIKit` a
//! `UIPointerInteraction` lifts the view's region into a rounded-rect
//! pointer shape.

use alloc::rc::Rc;
use core::cell::RefCell;

use cocoa_ui::Rect;
use cocoa_ui::view;
use waterui_core::Metadata;
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect as LayoutRect, ResolvedExtent, StretchAxis, SubView,
    ViewDimensions,
};
use waterui_interaction::cursor::{Cursor, CursorStyle};

use crate::contract::{Held, Mounted, NativeLeaf};
use crate::proposal;

#[cfg(target_os = "macos")]
use cocoa_ui::appkit::{self as appkit, HostView};
#[cfg(target_os = "macos")]
use cocoa_ui::pointer::{PointerEvent, PointerEvents};

use crate::contract::RenderContext;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::{self as uikit, HostView};

/// The leaf's live state: the mounted child.
struct CursorState {
    /// The mounted content.
    child: Mounted,
}

impl core::fmt::Debug for CursorState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CursorState").finish_non_exhaustive()
    }
}

/// The wrapper's layout face: the content's answers verbatim.
struct CursorSubView {
    /// The leaf's state.
    state: Rc<RefCell<CursorState>>,
}

impl core::fmt::Debug for CursorSubView {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CursorSubView").finish_non_exhaustive()
    }
}

impl SubView for CursorSubView {
    fn resolve_extent(
        &self,
        bounds: LayoutRect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        self.state
            .borrow()
            .child
            .layout()
            .resolve_extent(bounds, proposal)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.state.borrow().child.layout().measure(proposal)
    }

    fn stretch_axis(&self) -> StretchAxis {
        self.state.borrow().child.layout().stretch_axis()
    }

    fn priority(&self) -> i32 {
        self.state.borrow().child.layout().priority()
    }
}

/// The semantic style as a kit `Cursor` — the enums line up.
#[cfg(target_os = "macos")]
const fn kit_style(style: CursorStyle) -> appkit::Cursor {
    match style {
        CursorStyle::PointingHand => appkit::Cursor::PointingHand,
        CursorStyle::IBeam => appkit::Cursor::IBeam,
        CursorStyle::Crosshair => appkit::Cursor::Crosshair,
        CursorStyle::OpenHand => appkit::Cursor::OpenHand,
        CursorStyle::ClosedHand => appkit::Cursor::ClosedHand,
        CursorStyle::NotAllowed => appkit::Cursor::NotAllowed,
        CursorStyle::ResizeLeft => appkit::Cursor::ResizeLeft,
        CursorStyle::ResizeRight => appkit::Cursor::ResizeRight,
        CursorStyle::ResizeUp => appkit::Cursor::ResizeUp,
        CursorStyle::ResizeDown => appkit::Cursor::ResizeDown,
        CursorStyle::ResizeLeftRight => appkit::Cursor::ResizeLeftRight,
        CursorStyle::ResizeUpDown => appkit::Cursor::ResizeUpDown,
        CursorStyle::Move => appkit::Cursor::Move,
        CursorStyle::Wait => appkit::Cursor::Wait,
        CursorStyle::Copy => appkit::Cursor::Copy,
        CursorStyle::Hidden => appkit::Cursor::Hidden,
        _ => appkit::Cursor::Arrow,
    }
}

/// Applies an input-receiving surface's requested pointer cursor on macOS,
/// restoring the default arrow only when transitioning back to `None`.
#[cfg(target_os = "macos")]
pub fn apply_surface_cursor(
    had_surface_cursor: &core::cell::Cell<bool>,
    style: Option<CursorStyle>,
) {
    match style {
        Some(style) => {
            had_surface_cursor.set(true);
            kit_style(style).set();
        }
        None if had_surface_cursor.replace(false) => {
            appkit::Cursor::Arrow.set();
        }
        None => {}
    }
}

/// The `cursor` realization.
pub fn realize_cursor_metadata(
    metadata: Metadata<Cursor, Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    let mtm = ctx.mtm();
    let host = HostView::new(mtm, Rect::ZERO);
    let mounted = ctx.realize(metadata.content).mount(&host);
    crate::primary_content::forward(&host, mounted.view());
    view::set_translates_autoresizing(mounted.view(), true);

    let state = Rc::new(RefCell::new(CursorState { child: mounted }));

    // The content always fills the wrapper.
    host.set_layout_handler({
        let state = Rc::clone(&state);
        move |host| {
            let state = state.borrow();
            view::set_frame(state.child.view(), view::bounds(host));
        }
    });

    // `setPlacementProposal` forwards to the content.
    let sink_guard = proposal::register_sink(&host, {
        let state = Rc::clone(&state);
        move |selected| {
            let state = state.borrow();
            proposal::deliver(state.child.view(), selected);
        }
    });

    let mut leaf = NativeLeaf::new(
        &*host,
        CursorSubView {
            state: Rc::clone(&state),
        },
    );
    leaf.keep(sink_guard);

    #[cfg(target_os = "macos")]
    {
        use core::cell::Cell;
        let current = Rc::new(Cell::new(CursorStyle::Arrow));
        // Enter applies the style, exit restores the arrow; a style
        // change while the pointer is inside re-applies immediately —
        // `updateTrackingAreas` keeps the same area as `bounds` moves.
        host.set_pointer_handler(
            PointerEvents::ENTERED
                .union(PointerEvents::EXITED)
                .union(PointerEvents::CURSOR_UPDATE),
            {
                let current = Rc::clone(&current);
                move |_, event| {
                    match event {
                        PointerEvent::Entered | PointerEvent::CursorUpdate => {
                            kit_style(current.get()).set();
                        }
                        PointerEvent::Exited => {
                            appkit::Cursor::Arrow.set();
                        }
                        PointerEvent::Moved(_) => {}
                    }
                    false
                }
            },
        );
        leaf.bind(metadata.value.style(), {
            move |style| {
                current.set(style);
                if host.is_pointer_inside() {
                    kit_style(style).set();
                }
            }
        });
    }

    #[cfg(target_os = "ios")]
    {
        let interaction = Rc::new(uikit::CursorInteraction::install(&host));
        leaf.bind(metadata.value.style(), {
            let interaction = Rc::clone(&interaction);
            move |style| {
                let cursor = match style {
                    CursorStyle::IBeam => uikit::PointerCursor::Beam,
                    CursorStyle::Hidden => uikit::PointerCursor::Hidden,
                    _ => uikit::PointerCursor::Arrow,
                };
                interaction.set(cursor);
            }
        });
        leaf.keep(interaction);
    }

    leaf.keep(state);
    leaf
}
