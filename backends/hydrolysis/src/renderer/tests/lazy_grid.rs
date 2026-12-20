//! Virtualization, per-item update, and scroll-target tests for `Grid::for_each`.

use core::time::Duration;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use nami::collection::BindingList;
use waterui::ViewExt as _;
use waterui::graphics::color::Srgb;
use waterui::prelude::*;
use waterui_core::AnyView;
use waterui_core::handler::AnyViewBuilder;
use waterui_core::id::Identifiable;
use waterui_layout::scroll::ScrollController;

use super::{MinimalTestTheme, test_environment};
use crate::HeadlessRuntime;

#[derive(Clone, PartialEq)]
struct GridCellItem {
    id: u64,
    level: u8,
}

impl Identifiable for GridCellItem {
    type Id = u64;

    fn id(&self) -> Self::Id {
        self.id
    }
}

fn make_items(count: u64) -> BindingList<GridCellItem> {
    BindingList::from(
        (0..count)
            .map(|id| GridCellItem {
                id,
                level: (id % 4) as u8,
            })
            .collect::<Vec<_>>(),
    )
}

fn cell_view(item: &GridCellItem) -> impl View + use<> {
    let base = 40_u8.saturating_add(item.level.saturating_mul(40));
    Srgb::new_u8(base, 110, 180).height(50.0)
}

fn runtime_for(width: u32, height: u32, build: impl Fn() -> AnyView + 'static) -> HeadlessRuntime {
    HeadlessRuntime::new_for_tests(
        test_environment(),
        AnyViewBuilder::<AnyView>::new(build),
        width,
        height,
        MinimalTestTheme::default(),
    )
}

#[test]
fn ten_thousand_item_grid_for_each_realizes_only_visible_cells() {
    let builds = Rc::new(Cell::new(0_usize));
    let items = make_items(10_000);
    let controller = ScrollController::new(Point::zero());
    let built_deep = Rc::new(Cell::new(false));

    let mut runtime = {
        let builds = Rc::clone(&builds);
        let built_deep = Rc::clone(&built_deep);
        let controller = controller.clone();
        runtime_for(300, 400, move || {
            let builds = Rc::clone(&builds);
            let built_deep = Rc::clone(&built_deep);
            AnyView::new(
                scroll(
                    Grid::for_each(3, items.clone(), move |item: GridCellItem| {
                        builds.set(builds.get() + 1);
                        if item.id == 1200 {
                            built_deep.set(true);
                        }
                        cell_view(&item)
                    })
                    .horizontal_spacing(6.0)
                    .vertical_spacing(10.0),
                )
                .scroll_controller(&controller),
            )
        })
    };

    let start = Instant::now();
    let _ = runtime.pump_at(false, start);
    let initial_builds = builds.get();
    assert!(
        initial_builds > 0 && initial_builds < 50,
        "10k-item Grid::for_each must realize only visible cells initially (built {initial_builds})"
    );
    assert!(
        !built_deep.get(),
        "deep cell 1200 must not be built initially"
    );

    // Deep jump to y = 24_000 (row 400 -> item 1200).
    controller.scroll_to(Point::new(0.0, 24_000.0));
    for frame in 1..=3 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    assert!(
        built_deep.get(),
        "deep cell 1200 must materialize after scrolling to row 400"
    );
    assert!(
        builds.get() < 120,
        "deep jump in 10k-item grid must not realize intermediate cells (built {})",
        builds.get()
    );
}

#[test]
fn grid_for_each_updates_per_item_on_insert_remove_and_replace() {
    let builds = Rc::new(Cell::new(0_usize));
    let mut items = make_items(10_000);
    let last_built_id = Rc::new(Cell::new(u64::MAX));

    let mut runtime = {
        let items = items.clone();
        let builds = Rc::clone(&builds);
        let last_built_id = Rc::clone(&last_built_id);
        runtime_for(300, 350, move || {
            let builds = Rc::clone(&builds);
            let last_built_id = Rc::clone(&last_built_id);
            AnyView::new(scroll(
                Grid::for_each(3, items.clone(), move |item: GridCellItem| {
                    builds.set(builds.get() + 1);
                    last_built_id.set(item.id);
                    cell_view(&item)
                })
                .horizontal_spacing(4.0)
                .vertical_spacing(12.0),
            ))
        })
    };

    let start = Instant::now();
    let _ = runtime.pump_at(false, start);
    let baseline = builds.get();
    assert!(baseline > 0 && baseline < 50);

    // 1. In-place replace on one visible cell rebuilds only that cell.
    items.set(2, GridCellItem { id: 2, level: 3 });
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    assert_eq!(
        builds.get() - baseline,
        1,
        "in-place set on visible cell 2 must rebuild exactly 1 cell"
    );
    assert_eq!(last_built_id.get(), 2);

    // 2. Off-screen replace builds 0 cells.
    let before_offscreen = builds.get();
    items.set(5000, GridCellItem { id: 5000, level: 3 });
    let _ = runtime.pump_at(false, start + Duration::from_millis(32));
    assert_eq!(
        builds.get(),
        before_offscreen,
        "updating off-screen cell 5000 must build 0 cells"
    );

    // 3. Inserting a visible cell builds only the inserted cell.
    let before_insert = builds.get();
    items.insert(
        1,
        GridCellItem {
            id: 99_999,
            level: 2,
        },
    );
    let _ = runtime.pump_at(false, start + Duration::from_millis(48));
    assert_eq!(
        builds.get() - before_insert,
        1,
        "inserting a visible cell must build only the inserted cell"
    );
    assert_eq!(last_built_id.get(), 99_999);

    // 4. Removing a visible cell does not rebuild surviving visible cells.
    let before_remove = builds.get();
    let removed = items.remove(1);
    assert_eq!(removed.id, 99_999);
    let _ = runtime.pump_at(false, start + Duration::from_millis(64));
    assert!(
        builds.get() - before_remove <= 1,
        "removing a visible cell must not rebuild existing cells (delta={})",
        builds.get() - before_remove
    );
}

/// `scroll_both` virtualizes `Grid::for_each` by row exactly like a
/// vertical scroll — its axis set includes vertical — so a deep jump
/// materializes the target's row without building the cells in between
/// (`docs/layout-spec.md` §5 for the intrinsic columns it also carries).
#[test]
fn scroll_both_grid_for_each_virtualizes_deep_jumps() {
    use waterui::layout::scroll::scroll_both;

    let builds = Rc::new(Cell::new(0_usize));
    let items = make_items(10_000);
    let controller = ScrollController::new(Point::zero());
    let built_deep = Rc::new(Cell::new(false));

    let mut runtime = {
        let builds = Rc::clone(&builds);
        let built_deep = Rc::clone(&built_deep);
        let controller = controller.clone();
        runtime_for(300, 400, move || {
            let builds = Rc::clone(&builds);
            let built_deep = Rc::clone(&built_deep);
            AnyView::new(
                scroll_both(
                    Grid::for_each(3, items.clone(), move |item: GridCellItem| {
                        builds.set(builds.get() + 1);
                        if item.id == 1200 {
                            built_deep.set(true);
                        }
                        cell_view(&item)
                    })
                    .horizontal_spacing(6.0)
                    .vertical_spacing(10.0),
                )
                .scroll_controller(&controller),
            )
        })
    };

    let start = Instant::now();
    let _ = runtime.pump_at(false, start);
    assert!(
        builds.get() > 0 && builds.get() < 50,
        "10k-item Grid::for_each under scroll_both must realize only visible cells (built {})",
        builds.get()
    );
    assert!(
        !built_deep.get(),
        "deep cell 1200 must not be built initially"
    );

    // Deep jump to y = 24_000 (row 400 → item 1200).
    controller.scroll_to(Point::new(0.0, 24_000.0));
    for frame in 1..=4 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    assert!(
        built_deep.get(),
        "deep cell 1200 must materialize after scrolling to row 400"
    );
    assert!(
        builds.get() < 120,
        "deep jump under scroll_both must not realize intermediate cells (built {})",
        builds.get()
    );

    // Back to the top: the return trip stays virtualized too.
    controller.scroll_to(Point::zero());
    for frame in 5..=7 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    assert!(
        builds.get() < 160,
        "scrolling back must not materialize the scrolled-out region (built {})",
        builds.get()
    );
}

#[test]
fn grid_for_each_scroll_controller_scrolls_to_item_by_id() {
    let builds = Rc::new(Cell::new(0_usize));
    let items = make_items(2_000);
    let controller = ScrollController::new(0_u64);
    let built_900 = Rc::new(Cell::new(false));

    let mut runtime = {
        let builds = Rc::clone(&builds);
        let built_900 = Rc::clone(&built_900);
        let controller = controller.clone();
        runtime_for(300, 300, move || {
            let builds = Rc::clone(&builds);
            let built_900 = Rc::clone(&built_900);
            AnyView::new(
                scroll(
                    Grid::for_each(3, items.clone(), move |item: GridCellItem| {
                        builds.set(builds.get() + 1);
                        if item.id == 900 {
                            built_900.set(true);
                        }
                        cell_view(&item)
                    })
                    .horizontal_spacing(4.0)
                    .vertical_spacing(10.0),
                )
                .scroll_controller(&controller),
            )
        })
    };

    let start = Instant::now();
    let _ = runtime.pump_at(false, start);
    assert!(builds.get() < 40);
    assert!(!built_900.get());

    controller.scroll_to(900_u64);
    for frame in 1..=4 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    assert!(
        built_900.get(),
        "target cell 900 must materialize on scroll_to"
    );
    assert!(
        builds.get() < 100,
        "scroll_to(id) must virtualize without building intermediate cells (built {})",
        builds.get()
    );
}
