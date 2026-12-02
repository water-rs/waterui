//! `PagerConfig` — horizontal paging container with page snapping and an
//! optional accessible page indicator.
//!
//! iOS realizes the container with `UIPageViewController` + `UIPageControl`;
//! macOS realizes it with an `AppKit` paged `NSScrollView` composition and a
//! custom accessible page indicator. Pages are reconciled by [`Id`] so dynamic
//! insertions and removals preserve surviving page views and update the bound
//! selection both ways.

use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};

use cocoa_ui::{PlatformView, Retained};
use nami::{Binding, Signal as _};
use waterui_core::{
    id::Id,
    layout::{
        LayoutError, ProposalSize, Rect, ResolvedExtent, Size, StretchAxis, SubView, ViewDimensions,
    },
    views::AnyViewsSnapshot,
};
use waterui_layout::pager::PagerConfig;

use crate::contract::{Held, KeepAlive, NativeLeaf, RenderContext, Renderer};

#[cfg(target_os = "macos")]
use cocoa_ui::appkit::PagerView;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::PagerView;

struct MountedPage {
    id: Id,
    leaf: NativeLeaf,
}

struct PagerSubView {
    mounted: Rc<RefCell<Vec<MountedPage>>>,
}

impl SubView for PagerSubView {
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        if let (Some(width), Some(height)) = (proposal.width, proposal.height) {
            return ViewDimensions::new(Size::new(width, height));
        }
        let mut max_width: f32 = 0.0;
        let mut max_height: f32 = 0.0;
        for page in self.mounted.borrow().iter() {
            let size = page.leaf.layout().measure(proposal).size;
            max_width = max_width.max(size.width);
            max_height = max_height.max(size.height);
        }
        ViewDimensions::new(Size::new(
            proposal.width.unwrap_or(max_width),
            proposal.height.unwrap_or(max_height),
        ))
    }

    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Both
    }

    fn priority(&self) -> i32 {
        0
    }
}

/// Rekeys `mounted` to `snapshot`'s membership by page [`Id`], keeping
/// surviving [`NativeLeaf`]s intact and returning a relocation id when the
/// currently selected page left the collection.
fn reconcile_pages(
    mounted: &mut Vec<MountedPage>,
    snapshot: &AnyViewsSnapshot<Held>,
    renderer: &Renderer,
    selection: &Binding<Id>,
) -> Option<Id> {
    let selected = selection.snapshot();
    let old_index = mounted.iter().position(|page| page.id == selected);
    let mut old: BTreeMap<Id, MountedPage> =
        mounted.drain(..).map(|page| (page.id, page)).collect();
    let mut next = Vec::with_capacity(snapshot.len());
    for index in 0..snapshot.len() {
        let id = snapshot
            .get_id(index)
            .expect("a collection snapshot reports an id for every index");
        next.push(old.remove(&id).unwrap_or_else(|| {
            let child = snapshot
                .get_view(index)
                .expect("a collection snapshot reports a view for every index");
            MountedPage {
                id,
                leaf: renderer.realize(child),
            }
        }));
    }
    *mounted = next;
    old_index.and_then(|old_index| {
        (!mounted.is_empty() && !mounted.iter().any(|page| page.id == selected))
            .then(|| mounted[old_index.min(mounted.len() - 1)].id)
    })
}

fn page_views(mounted: &[MountedPage]) -> Vec<Retained<PlatformView>> {
    mounted
        .iter()
        .map(|page| cocoa_ui::view::retain_base(page.leaf.view()))
        .collect()
}

fn selected_page_index(mounted: &[MountedPage], selected: Id) -> usize {
    mounted
        .iter()
        .position(|page| page.id == selected)
        .unwrap_or(0)
}

/// Realizes a [`PagerConfig`] on `AppKit` or `UIKit`.
pub fn realize_pager(config: PagerConfig<Held>, ctx: &RenderContext<'_>) -> NativeLeaf {
    let (selection, pages, show_page_indicator) = config.into_parts();
    let renderer = ctx.renderer();
    let pager_view = PagerView::new(ctx.mtm());
    pager_view.set_show_page_indicator(show_page_indicator);

    let mounted = Rc::new(RefCell::new(Vec::<MountedPage>::new()));
    let syncing = Rc::new(Cell::new(false));

    let initial_relocation = reconcile_pages(
        &mut mounted.borrow_mut(),
        &pages.snapshot(),
        &renderer,
        &selection,
    );
    if let Some(id) = initial_relocation {
        selection.set(id);
    }
    {
        let pages_ref = mounted.borrow();
        let initial_index = selected_page_index(&pages_ref, selection.snapshot());
        pager_view.set_pages(&page_views(&pages_ref), initial_index);
    }

    pager_view.on_select({
        let mounted = Rc::clone(&mounted);
        let selection = selection.clone();
        let syncing = Rc::clone(&syncing);
        move |index| {
            if syncing.get() {
                return;
            }
            let target = mounted.borrow().get(index).map(|page| page.id);
            if let Some(id) = target
                && selection.snapshot() != id
            {
                syncing.set(true);
                selection.set(id);
                syncing.set(false);
            }
        }
    });

    let mut keep = KeepAlive::default();

    keep.keep(selection.watch({
        let pager_view = pager_view.clone();
        let mounted = Rc::clone(&mounted);
        let syncing = Rc::clone(&syncing);
        move |ctx| {
            if syncing.get() {
                return;
            }
            let id = ctx.into_value();
            let index = selected_page_index(&mounted.borrow(), id);
            syncing.set(true);
            pager_view.set_current_page(index, true);
            syncing.set(false);
        }
    }));

    keep.keep(pages.watch(.., {
        let pager_view = pager_view.clone();
        let mounted = Rc::clone(&mounted);
        let selection = selection.clone();
        let syncing = Rc::clone(&syncing);
        move |ctx, _change| {
            let snapshot = ctx.into_value();
            let relocation =
                reconcile_pages(&mut mounted.borrow_mut(), &snapshot, &renderer, &selection);
            let target_id = relocation.unwrap_or_else(|| selection.snapshot());
            {
                let pages_ref = mounted.borrow();
                let index = selected_page_index(&pages_ref, target_id);
                syncing.set(true);
                pager_view.set_pages(&page_views(&pages_ref), index);
                syncing.set(false);
            }
            if let Some(id) = relocation {
                syncing.set(true);
                selection.set(id);
                syncing.set(false);
            }
        }
    }));

    let mut leaf = NativeLeaf::new(
        &*pager_view,
        PagerSubView {
            mounted: Rc::clone(&mounted),
        },
    );
    leaf.keep(keep);
    leaf.keep(mounted);
    leaf
}
