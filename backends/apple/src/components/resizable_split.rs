//! Apple realization of
//! [`ResizableSplitConfig`](waterui_layout::resizable_split::ResizableSplitConfig):
//! `NSSplitView` on macOS and draggable `UIView` split composition on iOS.

use std::cell::Cell;
use std::rc::Rc;

#[cfg(target_os = "macos")]
use cocoa_ui::appkit::ResizableSplitView;
use cocoa_ui::objc2::Message as _;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::ResizableSplitView;

use waterui_core::layout::{
    LayoutError, ProposalSize, Rect, ResolvedExtent, Size, StretchAxis, SubView, ViewDimensions,
};
use waterui_core::{Environment, Signal as _};
use waterui_layout::resizable_split::{ResizableSplitConfig, SplitDividerStyle, SplitOrientation};

use crate::contract::{KeepAlive, NativeLeaf, RenderContext};

struct ResizableSplitSubView {
    orientation: SplitOrientation,
    min_sizes: Vec<f32>,
    divider_thickness: f32,
}

impl SubView for ResizableSplitSubView {
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        #[allow(clippy::cast_precision_loss)]
        let divider_total =
            (self.min_sizes.len().saturating_sub(1) as f32) * self.divider_thickness;
        let min_sum: f32 = self.min_sizes.iter().sum::<f32>() + divider_total;
        let (width, height) = match self.orientation {
            SplitOrientation::Horizontal => (
                proposal.width.unwrap_or_else(|| min_sum.max(200.0)),
                proposal.height.unwrap_or(200.0),
            ),
            SplitOrientation::Vertical => (
                proposal.width.unwrap_or(200.0),
                proposal.height.unwrap_or_else(|| min_sum.max(200.0)),
            ),
        };
        ViewDimensions::new(Size::new(width.max(0.0), height.max(0.0)))
    }

    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Both
    }

    fn priority(&self) -> i32 {
        0
    }
}

/// Realizes a [`ResizableSplitConfig`] on `AppKit` (`NSSplitView`) or `UIKit`.
pub fn realize_resizable_split<C>(
    config: ResizableSplitConfig<C>,
    mut render_pane: impl FnMut(C, &Environment) -> NativeLeaf,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    let (orientation, divider_style, dividers, panes) = config.into_parts();
    let vertical_dividers = matches!(orientation, SplitOrientation::Horizontal);
    let thick_divider = matches!(divider_style, SplitDividerStyle::Thick);

    let split_view = ResizableSplitView::new(ctx.mtm(), vertical_dividers, thick_divider);

    let mut leaves = Vec::with_capacity(panes.len());
    let mut views = Vec::with_capacity(panes.len());
    let mut min_sizes = Vec::with_capacity(panes.len());
    for pane in panes {
        let leaf = render_pane(pane.content, ctx.env());
        views.push(leaf.view().retain());
        min_sizes.push(pane.min_size);
        leaves.push(leaf);
    }

    let initial_fractions = dividers.snapshot();
    split_view.set_panes(&views, &min_sizes, &initial_fractions);

    let syncing = Rc::new(Cell::new(false));
    split_view.on_change({
        let dividers = dividers.clone();
        let syncing = Rc::clone(&syncing);
        move |next| {
            if syncing.get() {
                return;
            }
            if dividers.snapshot() != next {
                syncing.set(true);
                dividers.set(next);
                syncing.set(false);
            }
        }
    });

    let mut keep = KeepAlive::default();
    keep.keep(dividers.watch({
        let split_view = split_view.clone();
        let syncing = Rc::clone(&syncing);
        move |ctx| {
            if syncing.get() {
                return;
            }
            let next = ctx.into_value();
            syncing.set(true);
            split_view.set_fractions(&next);
            syncing.set(false);
        }
    }));

    #[allow(clippy::cast_possible_truncation)]
    let divider_thickness = split_view.divider_thickness() as f32;
    let mut leaf = NativeLeaf::new(
        &*split_view,
        ResizableSplitSubView {
            orientation,
            min_sizes,
            divider_thickness,
        },
    );
    leaf.keep(keep);
    leaf.keep(leaves);
    leaf
}
