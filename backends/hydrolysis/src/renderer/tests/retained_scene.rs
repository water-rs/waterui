//! Frame-economy regression harness for the Hydrolysis retained-scene refactor.
//!
//! These tests drive the full headless frame pump over representative animated
//! content and assert on [`FrameCounters`]. They lock in the frame economy so
//! that parametric updates (animation ticks, scroll offset changes) stop forcing
//! whole-window re-dispatch and re-measurement.
//!
//! A capture-and-replay engine only avoids a full rebuild for one narrow case: an animated
//! *transform* (scale/rotation/offset) inside a single window-filling scroll view,
//! which it captures as a replayable `DynamicTransformDraw`. Every other animation
//! — a non-transform property such as opacity, or any animation at the window root
//! with no retained scroll frame — falls back to a full scene rebuild (and full
//! re-measure) on every frame. That is the regression this refactor eliminates.

use core::time::Duration;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use waterui::animation::Animation;
use waterui::{Binding, SignalExt as _, ViewExt as _};
use waterui_core::handler::AnyViewBuilder;
use waterui_core::id::SelfId;
use waterui_core::{AnyView, OneOf2};
use waterui_layout::scroll;
use waterui_layout::stack::{VStack, vstack, zstack};

use nami::collection::BindingList;
use waterui::graphics::Color;
use waterui_core::dynamic::watch;
use waterui_core::layout::{
    Layout, LayoutError, PlacementInput, ProposalSize, Rect, Size, SubView, SubviewPlacement,
};
use waterui_core::views::ForEach;
use waterui_layout::AbsoluteLayout;
use waterui_layout::container::LazyContainer;
use waterui_layout::frame::Frame;
use waterui_layout::stack::ZStackLayout;
use waterui_structural_transition::{PropertyTransition, ReduceMotion};

#[cfg(hydrolysis_cherenkov)]
use super::pumped_test_environment;
use super::{MinimalTestTheme, test_environment};
use crate::HeadlessRuntime;

/// Aggregated frame-economy metrics over a run of parametric (post-trigger) frames.
#[cfg(hydrolysis_gpu_painter)]
#[derive(Debug, Clone, Copy, Default)]
struct ScenarioMetrics {
    /// Number of frames pumped while the animation was active.
    parametric_frames: u32,
    /// How many of those frames performed at least one full scene rebuild.
    frames_rebuilt: u32,
    /// Total measurement-cache misses across the parametric frames (re-measure cost).
    measurement_misses: u32,
}

/// A long scrollable list of fixed-size rows, used to pad scenarios so the scroll
/// view is the exclusive window-filling root that a whole-window fast path requires.
fn padding_list() -> impl waterui::View {
    let rows = (0..40).map(SelfId::new).collect::<Vec<_>>();
    VStack::for_each(rows, |_| ().size(360.0, 44.0))
}

/// Case A — animated **opacity at the window root** (no scroll frame at all).
/// Legacy: rebuilds the whole scene every animation frame.
#[cfg(hydrolysis_gpu_painter)]
fn opacity_at_root(value: &Binding<f32>) -> AnyView {
    let animated = value
        .clone()
        .with(Animation::linear(Duration::from_millis(1_000)));
    AnyView::new(vstack((
        Color::srgb(210, 60, 30).size(40.0, 40.0).opacity(animated),
        ().size(360.0, 200.0),
    )))
}

/// Case B — animated **opacity inside a scroll view**. The opacity is baked into
/// the captured scroll content, so a capture cache is `animation_dependent` and
/// bails to a full rebuild every frame.
#[cfg(hydrolysis_gpu_painter)]
fn opacity_in_scroll(value: &Binding<f32>) -> AnyView {
    let animated = value
        .clone()
        .with(Animation::linear(Duration::from_millis(1_000)));
    let header = Color::srgb(210, 60, 30).size(40.0, 40.0).opacity(animated);
    AnyView::new(scroll(vstack((header, padding_list()))))
}

/// Case A' — animated **transform (scale) at the window root** (no scroll frame).
/// Legacy bakes root transforms and rebuilds every frame; the window retained frame
/// must replay it without a rebuild.
#[cfg(hydrolysis_gpu_painter)]
fn transform_at_root(value: &Binding<f32>) -> AnyView {
    let animated = value
        .clone()
        .with(Animation::linear(Duration::from_millis(1_000)));
    AnyView::new(vstack((
        Color::srgb(30, 90, 210).size(40.0, 40.0).scale(animated),
        ().size(360.0, 200.0),
    )))
}

/// Case C — animated **transform (scale) inside a scroll view**. This is the one
/// case a captured-scroll path can already replay without a rebuild; it
/// exists here as a no-regression guard for the refactor.
#[cfg(hydrolysis_gpu_painter)]
fn transform_in_scroll(value: &Binding<f32>) -> AnyView {
    let animated = value
        .clone()
        .with(Animation::linear(Duration::from_millis(1_000)));
    let header = Color::srgb(30, 90, 210).size(40.0, 40.0).scale(animated);
    AnyView::new(scroll(vstack((header, padding_list()))))
}

#[derive(Debug, Clone)]
struct CountingLayout {
    inner: ZStackLayout,
    place_calls: Rc<Cell<u32>>,
}

impl Layout for CountingLayout {
    fn size_that_fits(&self, proposal: ProposalSize, children: &[&dyn SubView]) -> Size {
        self.inner.size_that_fits(proposal, children)
    }

    fn resolve_extent(
        &self,
        input: PlacementInput,
        children: &[&dyn SubView],
    ) -> Result<Rect, LayoutError> {
        self.inner.resolve_extent(input, children)
    }

    fn place(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
        children: &[&dyn SubView],
    ) -> Vec<SubviewPlacement> {
        self.place_calls.set(
            self.place_calls
                .get()
                .checked_add(1)
                .expect("counting layout place-call counter overflow"),
        );
        self.inner.place(bounds, proposal, children)
    }
}

/// Pumps one initial structural frame, triggers an animation by moving `value`,
/// then pumps `parametric_frames` further frames while the animation is active and
/// records the frame economy.
#[cfg(hydrolysis_gpu_painter)]
fn run_scenario(
    case: &str,
    make_view: fn(&Binding<f32>) -> AnyView,
    parametric_frames: u32,
) -> ScenarioMetrics {
    let value = Binding::f32(1.0);
    let builder = {
        let value = value.clone();
        AnyViewBuilder::<AnyView>::new(move || make_view(&value))
    };
    let (gpu, diagnostics) = super::diagnostic_gpu();
    let mut runtime = HeadlessRuntime::new_for_tests_on_context(
        gpu,
        pumped_test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );

    let start = Instant::now();
    // Initial structural build.
    let initial = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial capture");
    super::structural_transitions::save(&initial, case, "initial");
    let _ = diagnostics.take();

    // Start an animation: the bound value animates from 1.0 -> 0.25 over 1s.
    value.set(0.25);

    let mut metrics = ScenarioMetrics::default();
    for frame in 1..=parametric_frames {
        let at = start + Duration::from_millis(u64::from(frame) * 16);
        let result = runtime.pump_at(frame == parametric_frames, at);
        let reports = diagnostics.take();
        let pixels: u64 = reports.iter().map(|report| report.repaint_pixels).sum();
        assert!(
            pixels < 400 * 640 / 20,
            "small property animation repainted {pixels} pixels"
        );
        let counters = result.profile().counters();
        if frame == parametric_frames {
            let final_image = result.into_snapshot().expect("final capture");
            super::structural_transitions::save(&final_image, case, "animated");
            assert_ne!(
                initial.rgba8(),
                final_image.rgba8(),
                "animation must change visible content"
            );
        }
        metrics.parametric_frames += 1;
        if counters.rebuild_iterations() > 0 {
            metrics.frames_rebuilt += 1;
        }
        metrics.measurement_misses += counters.measurement_cache_misses();
    }
    metrics
}

/// A `Dynamic` node whose content changes color (but keeps a fixed size) with `value`,
/// sitting above a long static list. A content change here keeps the surrounding layout
/// stable, so it must be applied as an isolated reactive patch.
fn dynamic_same_size(value: &Binding<i32>) -> AnyView {
    let watched = watch(value.clone(), |v| {
        let channel = if v % 2 == 0 { 40 } else { 200 };
        Color::srgb(channel, 90, 160).size(80.0, 40.0)
    });
    AnyView::new(vstack((watched, padding_list())))
}

fn dynamic_runtime(
    make_view: fn(&Binding<i32>) -> AnyView,
    value: &Binding<i32>,
) -> HeadlessRuntime {
    let builder = {
        let value = value.clone();
        AnyViewBuilder::<AnyView>::new(move || make_view(&value))
    };
    let env = test_environment();
    HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default())
}

/// Phase 3: a same-size content change to one `Dynamic` node is applied as an isolated
/// reactive patch — only that node is re-dispatched, and the frame is re-composited
/// without any structural rebuild of the rest of the window.
#[test]
fn dynamic_content_change_patches_without_rebuild() {
    let value = Binding::container(0_i32);
    let mut runtime = dynamic_runtime(dynamic_same_size, &value);
    let start = Instant::now();
    let _ = runtime.pump_at(false, start);

    value.set(1);
    let result = runtime.pump_at(false, start + Duration::from_millis(16));
    assert_eq!(
        result.profile().counters().rebuild_iterations(),
        0,
        "a same-size Dynamic content change must patch in isolation, not rebuild: {:?}",
        result.profile().counters()
    );
    assert!(
        !result.rebuilt(),
        "a reactive patch frame must not perform a structural rebuild"
    );
}

/// A `Dynamic` whose content changes *height* and paints a visible colour, above a
/// long list of visible rows, so a reflow is observable in pixels.
fn dynamic_changing_size_visible(value: &Binding<i32>) -> AnyView {
    let watched = watch(value.clone(), |v| {
        Color::srgb(200, 90, 160).size(80.0, (crate::num_cast::i32_as_f32(v)).mul_add(30.0, 40.0))
    });
    let rows = (0..40).map(SelfId::new).collect::<Vec<_>>();
    let list = VStack::for_each(rows, |item: SelfId<u64>| {
        let channel = u8::try_from(40 + (*item % 8) * 24).unwrap_or(255);
        Color::srgb(channel, 120, 80).size(360.0, 44.0)
    });
    AnyView::new(vstack((watched, list)))
}

/// The retained tree reflows a size-changing `Dynamic` content change incrementally
/// — it relays out the persistent tree in place (the surrounding rows shift down)
/// without a whole-window structural rebuild. Resetting the scene and re-dispatching
/// the whole window instead is visible as a layout flicker: that engine re-ran the whole
/// window for any size-affecting change, which flashed. The reflowed frame must be
/// pixel-identical to composing the same content statically.
#[test]
fn dynamic_size_change_reflows_without_rebuild() {
    // Ground truth: the same composition built statically at the final value.
    let truth_value = Binding::container(1_i32);
    let truth_builder = {
        let value = truth_value;
        AnyViewBuilder::<AnyView>::new(move || dynamic_changing_size_visible(&value))
    };
    let truth_env = test_environment();
    let mut truth_runtime = HeadlessRuntime::new_for_tests(
        truth_env,
        truth_builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let expected = truth_runtime
        .pump_at(true, Instant::now())
        .into_snapshot()
        .expect("ground-truth frame must produce a snapshot");

    let value = Binding::container(0_i32);
    let builder = {
        let value = value.clone();
        AnyViewBuilder::<AnyView>::new(move || dynamic_changing_size_visible(&value))
    };
    let env = test_environment();
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default());
    let start = Instant::now();
    let _ = runtime.pump_at(true, start);

    value.set(1);
    let result = runtime.pump_at(true, start + Duration::from_millis(16));
    assert_eq!(
        result.profile().counters().rebuild_iterations(),
        0,
        "a size-changing Dynamic change must reflow via incremental relayout, not a \
         whole-window structural rebuild, which is visible as a flicker: {:?}",
        result.profile().counters()
    );
    let snapshot = result
        .into_snapshot()
        .expect("reflowed frame must produce a snapshot");
    assert!(
        snapshot.rgba8() == expected.rgba8(),
        "the incremental reflow must place the grown content and shifted rows exactly \
         as a static composition would; a mismatch means the in-place relayout is wrong"
    );
}

/// A reactive collection (`ForEach`/`BindingList`) in a full-window `AbsoluteLayout`
/// overlay, mirroring the snackbar overlay: each item is a fixed-size box keyed
/// by id. Membership changes must reconcile in isolation (the collection's size
/// is constant — `AbsoluteLayout` fills the window regardless of item count — so
/// no surrounding reflow is needed).
fn collection_overlay(list: &BindingList<SelfId<u64>>) -> AnyView {
    let list = list.clone();
    AnyView::new(zstack((
        ().size(360.0, 600.0),
        LazyContainer::new(
            AbsoluteLayout,
            ForEach::new(list, |item: SelfId<u64>| {
                // Colour by id so the topmost (last) item — and thus the composited
                // pixels — changes when membership changes. `AbsoluteLayout` stacks
                // every item at the same origin, so the last opaque item shows.
                let id = u8::try_from(*item % 4).unwrap_or(0);
                Color::srgb(40 + id * 50, 90, 160).size(80.0, 40.0)
            }),
        ),
    )))
}

fn collection_runtime(list: &BindingList<SelfId<u64>>) -> HeadlessRuntime {
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || collection_overlay(&list))
    };
    let env = test_environment();
    HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default())
}

/// Adding an item to a reactive collection in a constant-size overlay reconciles
/// as an isolated patch — only the new item is dispatched, and the window is
/// re-composited without any structural rebuild of the rest of the tree.
#[test]
fn collection_add_patches_without_rebuild() {
    let mut list: BindingList<SelfId<u64>> = BindingList::new();
    let mut runtime = collection_runtime(&list);
    let start = Instant::now();
    let empty = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("empty overlay frame must produce a snapshot");

    list.push(SelfId::new(1));
    let result = runtime.pump_at(true, start + Duration::from_millis(16));
    assert_eq!(
        result.profile().counters().rebuild_iterations(),
        0,
        "adding a collection item must patch in isolation, not rebuild: {:?}",
        result.profile().counters()
    );
    assert!(
        !result.rebuilt(),
        "a collection add patch frame must not perform a structural rebuild"
    );
    let added = result
        .into_snapshot()
        .expect("collection-add frame must produce a snapshot");
    assert!(
        added.rgba8() != empty.rgba8(),
        "the added item must actually appear (the reactive collection must reconcile \
         the new id into the rendered tree, not just avoid a rebuild)"
    );
}

/// Removing an item from a reactive collection in a constant-size overlay also
/// reconciles as an isolated patch (the removed item's retained subtree is
/// evicted; survivors keep theirs).
#[test]
fn collection_remove_patches_without_rebuild() {
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(1), SelfId::new(2), SelfId::new(3)]);
    let mut runtime = collection_runtime(&list);
    let start = Instant::now();
    let three = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("three-item overlay frame must produce a snapshot");

    // Remove the last (topmost) item so the composited overlay pixels change.
    let _removed = list.remove(2);
    let result = runtime.pump_at(true, start + Duration::from_millis(16));
    assert_eq!(
        result.profile().counters().rebuild_iterations(),
        0,
        "removing a collection item must patch in isolation, not rebuild: {:?}",
        result.profile().counters()
    );
    assert!(
        !result.rebuilt(),
        "a collection remove patch frame must not perform a structural rebuild"
    );
    let two = result
        .into_snapshot()
        .expect("collection-remove frame must produce a snapshot");
    assert!(
        two.rgba8() != three.rgba8(),
        "the removed item must actually disappear (the reactive collection must evict \
         the departed id from the rendered tree)"
    );
}

/// Phase 4: scrolling a fixed (non-lazy) list re-composites the retained window frame at
/// the new offset — the scroll fast-path is subsumed into the window frame — with no
/// structural rebuild.
#[test]
fn fixed_scroll_refreshes_window_frame_without_rebuild() {
    use crate::platform::InputEvent;

    let builder = AnyViewBuilder::<AnyView>::new(|| {
        AnyView::new(scroll(vstack((
            ().size(360.0, 1_200.0),
            ().size(360.0, 200.0),
        ))))
    });
    let env = test_environment();
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default());

    let start = Instant::now();
    let _ = runtime.pump_at(false, start);

    runtime.push_input_event(InputEvent::Scroll {
        x: 200.0,
        y: 320.0,
        dx: 0.0,
        dy: -120.0,
        is_line_delta: false,
    });
    let result = runtime.pump_at(false, start + Duration::from_millis(16));
    assert_eq!(
        result.profile().counters().rebuild_iterations(),
        0,
        "fixed scroll must re-composite via the window frame, not rebuild: {:?}",
        result.profile().counters()
    );
    assert!(
        !result.rebuilt(),
        "a fixed scroll refresh frame must not perform a structural rebuild"
    );
}

const PARAMETRIC_FRAMES: u32 = 20;

/// Phase 2B: an opacity animation at the window root is captured as a replayable
/// dynamic opacity layer and replays through the window frame without a rebuild or
/// re-measure. Baking the opacity into the capture instead forces a rebuild every frame.
#[test]
#[cfg(hydrolysis_gpu_painter)]
fn opacity_at_root_never_rebuilds() {
    let metrics = run_scenario("opacity_at_root", opacity_at_root, PARAMETRIC_FRAMES);
    assert_eq!(metrics.parametric_frames, PARAMETRIC_FRAMES);
    assert_eq!(
        metrics.frames_rebuilt, 0,
        "root opacity animation must replay through the window frame, not rebuild: {metrics:?}"
    );
    assert_eq!(
        metrics.measurement_misses, 0,
        "root opacity animation must not re-measure the tree: {metrics:?}"
    );
}

/// Phase 2B: an opacity animation inside a scroll view replays through the retained
/// scroll cache without a rebuild — the case that previously forced a full rebuild
/// (and the flashing) on every animation/scroll frame.
#[test]
#[cfg(hydrolysis_gpu_painter)]
fn opacity_in_scroll_never_rebuilds() {
    let metrics = run_scenario("opacity_in_scroll", opacity_in_scroll, PARAMETRIC_FRAMES);
    assert_eq!(metrics.parametric_frames, PARAMETRIC_FRAMES);
    assert_eq!(
        metrics.frames_rebuilt, 0,
        "in-scroll opacity animation must replay, not rebuild every frame: {metrics:?}"
    );
    assert_eq!(
        metrics.measurement_misses, 0,
        "in-scroll opacity animation must not re-measure the tree: {metrics:?}"
    );
}

/// Phase 2A: an animated transform at the window root replays through the retained
/// window frame without any structural rebuild or re-measure.
#[test]
#[cfg(hydrolysis_gpu_painter)]
fn transform_at_root_never_rebuilds() {
    let metrics = run_scenario("transform_at_root", transform_at_root, PARAMETRIC_FRAMES);
    assert_eq!(metrics.parametric_frames, PARAMETRIC_FRAMES);
    assert_eq!(
        metrics.frames_rebuilt, 0,
        "root transform animation must replay through the window frame, not rebuild: {metrics:?}"
    );
    assert_eq!(
        metrics.measurement_misses, 0,
        "root transform animation must not re-measure the tree: {metrics:?}"
    );
}

/// NO-REGRESSION GUARD: an animated transform inside a window-filling scroll already
/// replays without a rebuild today. The refactor must keep it at zero rebuilds.
#[test]
#[cfg(hydrolysis_gpu_painter)]
fn transform_in_scroll_never_rebuilds() {
    let metrics = run_scenario(
        "transform_in_scroll",
        transform_in_scroll,
        PARAMETRIC_FRAMES,
    );
    assert_eq!(metrics.parametric_frames, PARAMETRIC_FRAMES);
    assert_eq!(
        metrics.frames_rebuilt, 0,
        "animated transform inside scroll must replay without a full rebuild: {metrics:?}"
    );
    assert_eq!(
        metrics.measurement_misses, 0,
        "animated transform inside scroll must not re-measure: {metrics:?}"
    );
}

#[test]
fn steady_state_transform_animation_retains_the_tree() {
    use waterui_layout::container::FixedContainer;

    let value = Binding::f32(1.0);
    let place_calls = Rc::new(Cell::new(0));
    let builder = {
        let value = value.clone();
        let place_calls = Rc::clone(&place_calls);
        AnyViewBuilder::<AnyView>::new(move || {
            let animated = value.with(Animation::linear(Duration::from_millis(1_000)));
            AnyView::new(FixedContainer::new(
                CountingLayout {
                    inner: ZStackLayout::default(),
                    place_calls: Rc::clone(&place_calls),
                },
                (().size(80.0, 80.0).scale(animated),),
            ))
        })
    };
    let env = test_environment();
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default());
    let start = Instant::now();
    let _ = runtime.pump_at(false, start);

    value.set(0.25);
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));

    // Every awake frame runs layout, and the animated scale is
    // layout-transparent (placements do not depend on it). The guarantee worth
    // pinning is that no animation tick rebuilds the window: the retained tree,
    // and the component state it owns, survives every frame.
    for frame in 2..=PARAMETRIC_FRAMES {
        let at = start + Duration::from_millis(u64::from(frame) * 16);
        let result = runtime.pump_at(false, at);
        assert_eq!(
            result.profile().counters().rebuild_iterations(),
            0,
            "steady-state animation frame must retain the tree"
        );
    }
}

/// A size-changing `Dynamic` patch reflows the new content at its grown bounds — not
/// replay a capture made under the stale placement — without a whole-window rebuild.
/// An overlay-style `Dynamic` that grows from empty (zero-size) to visible content is the
/// canonical case (snackbar presentation): the retained tree rebuilds only that node's
/// child and relays out in place, and the grown frame must render pixel-identical to
/// composing the same content statically.
#[test]
fn dynamic_growth_from_empty_renders_content_without_rebuild() {
    use waterui::component::text;
    use waterui_core::Dynamic;

    fn overlay_content() -> AnyView {
        AnyView::new(text("presented overlay"))
    }

    // Ground truth: the same composition built statically.
    let static_builder = AnyViewBuilder::<AnyView>::new(|| {
        AnyView::new(zstack((().size(360.0, 600.0), overlay_content())))
    });
    let static_env = test_environment();
    let mut static_runtime = HeadlessRuntime::new_for_tests(
        static_env,
        static_builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let expected = static_runtime
        .pump_at(true, Instant::now())
        .into_snapshot()
        .expect("static overlay frame must produce a snapshot");

    // Mirror the runtime window composition: overlay Dynamic layered in a ZStack
    // above the main content, sized by its own (initially zero) measurement.
    let (handler, dynamic) = Dynamic::new();
    handler.set(OneOf2::A(()));
    let builder = AnyViewBuilder::<AnyView>::new(move || {
        AnyView::new(zstack((().size(360.0, 600.0), dynamic.clone())))
    });
    let env = test_environment();
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default());

    let start = Instant::now();
    let _ = runtime.pump_at(true, start);

    handler.set(OneOf2::B(overlay_content()));
    let result = runtime.pump_at(true, start + Duration::from_millis(16));
    assert_eq!(
        result.profile().counters().rebuild_iterations(),
        0,
        "growing a Dynamic from empty must reflow via incremental relayout of the \
         retained tree, not a whole-window structural rebuild: {:?}",
        result.profile().counters()
    );
    let snapshot = result
        .into_snapshot()
        .expect("reflowed overlay frame must produce a snapshot");
    assert!(
        snapshot.rgba8() == expected.rgba8(),
        "the reflow must place the overlay content at its grown bounds; a mismatch with \
         the statically composed frame means a stale zero-size capture was replayed"
    );
}

/// Each item paints a reactive background driven by `selected` (the selected id
/// fills `ACTIVE`, the rest fill `INACTIVE`), inside a `.transition()` collection,
/// which routes the `VStack` collection to the retained per-item path — the same
/// path the navigation-drawer active-indicator pill uses. A sibling whose *height*
/// tracks the same `selected` binding forces a selection change to reflow the
/// layout and escalate to a structural rebuild, which reuses the collection's item
/// subtrees rather than re-dispatching them.
fn reactive_bg_collection(selected: &Binding<u32>) -> AnyView {
    let list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1), SelfId::new(2)]);
    let sel = selected.clone();
    let collection = VStack::for_each(list, move |item: SelfId<u64>| {
        let id = crate::num_cast::u64_as_u32(*item);
        let is_selected = sel.clone().map(move |current| current == id).computed();
        let background = is_selected
            .select(Color::srgb(200, 90, 160), Color::srgb(228, 224, 236))
            .computed();
        ().size(120.0, 40.0)
            .background(background)
            .transition(PropertyTransition::opacity())
            .animation(Animation::linear(Duration::from_millis(1)))
    });
    let height = selected
        .clone()
        .map(|s| crate::num_cast::u32_as_f32(s).mul_add(30.0, 40.0));
    let sizer = Frame::new(()).width(80.0).height(height);
    AnyView::new(vstack((sizer, collection)))
}

/// Regression: a retained collection item's nested reactive content tracks its
/// signal across a sibling-driven reflow. The active-indicator `.background(
/// Computed<Color>)` must repaint when `selected` changes — the navigation drawer's
/// active pill moving on selection — and the size-tracking sibling's reflow must be
/// an incremental relayout of the retained tree, not a whole-window rebuild.
#[test]
fn reused_collection_item_reactive_background_tracks_on_selection() {
    // Ground truth: built fresh with the second item already selected.
    let truth_selected = Binding::container(1_u32);
    let truth_builder = {
        let selected = truth_selected;
        AnyViewBuilder::<AnyView>::new(move || reactive_bg_collection(&selected))
    };
    let truth_env = test_environment();
    let mut truth_runtime = HeadlessRuntime::new_for_tests(
        truth_env,
        truth_builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let expected = truth_runtime
        .pump_at(true, Instant::now())
        .into_snapshot()
        .expect("ground-truth frame must produce a snapshot");

    // Subject: start with the first item selected, then select the second. The
    // size-tracking sibling reflows, escalating the change to a structural rebuild
    // that reuses the collection items.
    let selected = Binding::container(0_u32);
    let builder = {
        let selected = selected.clone();
        AnyViewBuilder::<AnyView>::new(move || reactive_bg_collection(&selected))
    };
    let env = test_environment();
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default());
    let start = Instant::now();
    let _ = runtime.pump_at(true, start);

    selected.set(1);
    let result = runtime.pump_at(true, start + Duration::from_millis(16));
    assert_eq!(
        result.profile().counters().rebuild_iterations(),
        0,
        "the size-tracking sibling's reflow must be an incremental relayout of the \
         retained tree, not a whole-window structural rebuild: {:?}",
        result.profile().counters()
    );
    let snapshot = result
        .into_snapshot()
        .expect("reflowed frame must produce a snapshot");
    assert!(
        snapshot.rgba8() == expected.rgba8(),
        "a retained collection item must apply its nested reactive background update \
         on selection; a mismatch means the active-indicator pill stayed on the stale \
         (previously selected) item"
    );
}

/// A `.transition(opacity)` stack whose rows are distinct solid colors, so a
/// snapshot uniquely identifies which rows are visible and at what extent.
fn transition_color_stack(list: &BindingList<SelfId<u64>>) -> AnyView {
    transition_color_stack_with(list, PropertyTransition::opacity())
}

/// The same fixture with a caller-chosen transition declaration.
fn transition_color_stack_with<T: waterui_structural_transition::Transition + Clone>(
    list: &BindingList<SelfId<u64>>,
    transition: T,
) -> AnyView {
    let collection = VStack::for_each(list.clone(), move |item: SelfId<u64>| {
        #[allow(clippy::cast_possible_truncation)]
        let shade = 40 + (*item as u8) * 70;
        ().size(120.0, 40.0)
            .background(Color::srgb(shade, 90, 160))
            .transition(transition.clone())
            .animation(Animation::linear(Duration::from_millis(1_000)))
    });
    AnyView::new(collection)
}

/// Removing an item from a `.transition()` collection animates it out:
/// a mid-flight frame differs from both the before frame (the row is collapsing)
/// and the settled frame (it has not finished), and after the animation the
/// frame is pixel-identical to a fresh build of the final membership — the
/// exiting row's node is dropped and its space fully released.
#[test]
fn collection_membership_exit_animates_then_settles() {
    // Ground truth: built fresh with the settled membership (rows 0 and 2).
    let truth_list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(2)]);
    let truth_builder = AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&truth_list));
    let truth_env = test_environment();
    let mut truth_runtime = HeadlessRuntime::new_for_tests(
        truth_env,
        truth_builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let expected = truth_runtime
        .pump_at(true, Instant::now())
        .into_snapshot()
        .expect("ground-truth frame must produce a snapshot");

    // Subject: rows 0, 1, 2; remove the middle row and watch it collapse out.
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1), SelfId::new(2)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&list))
    };
    let env = test_environment();
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default());
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");

    let _ = list.remove(1);
    // The exit starts on the first frame that processes the membership change.
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-transition frame must produce a snapshot");
    assert!(
        mid.rgba8() != before.rgba8(),
        "~500ms into a 1000ms exit the removed row must be visibly collapsing, \
         not still rendered at rest"
    );
    assert!(
        mid.rgba8() != expected.rgba8(),
        "~500ms into a 1000ms exit the removed row must still be partially \
         visible, not already settled"
    );

    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_616))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    assert!(
        settled.rgba8() == expected.rgba8(),
        "after the exit animation completes the collection must render \
         pixel-identical to a fresh build of the settled membership"
    );
}

/// Re-adding an item mid-exit turns the exit into a fresh enter (no pop), and
/// an added item fades/grows in: the settled frame matches a fresh build of the
/// grown membership.
#[test]
fn collection_membership_enter_animates_then_settles() {
    // Ground truth: built fresh with all three rows.
    let truth_list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1), SelfId::new(2)]);
    let truth_builder = AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&truth_list));
    let truth_env = test_environment();
    let mut truth_runtime = HeadlessRuntime::new_for_tests(
        truth_env,
        truth_builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let expected = truth_runtime
        .pump_at(true, Instant::now())
        .into_snapshot()
        .expect("ground-truth frame must produce a snapshot");

    // Subject: rows 0 and 2; insert row 1 between them and watch it grow in.
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(2)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&list))
    };
    let env = test_environment();
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default());
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");

    list.insert(1, SelfId::new(1));
    // The enter starts on the first frame that processes the membership change.
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-transition frame must produce a snapshot");
    assert!(
        mid.rgba8() != before.rgba8(),
        "~500ms into a 1000ms enter the inserted row must be visibly growing in"
    );
    assert!(
        mid.rgba8() != expected.rgba8(),
        "~500ms into a 1000ms enter the inserted row must not yet be at rest"
    );

    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_616))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    assert!(
        settled.rgba8() == expected.rgba8(),
        "after the enter animation completes the collection must render \
         pixel-identical to a fresh build of the grown membership"
    );
}

/// The bottom-right pixel — the window background the rows draw over.
fn background_pixel(snapshot: &crate::runner::HeadlessSnapshot) -> [u8; 4] {
    let width = usize::try_from(snapshot.width()).expect("snapshot width fits usize");
    let height = usize::try_from(snapshot.height()).expect("snapshot height fits usize");
    let offset = ((height - 1) * width + width - 1) * 4;
    snapshot.rgba8()[offset..offset + 4]
        .try_into()
        .expect("a pixel is 4 bytes")
}

/// The color of the bottom-most solid row band in `snapshot` — the last
/// collection row's rendered pixels. The color is read back from a real frame
/// rather than reconstructed from the fixture's `srgb` values, so it matches
/// whatever the surface's color pipeline produces.
fn bottom_row_color(snapshot: &crate::runner::HeadlessSnapshot) -> [u8; 4] {
    let width = usize::try_from(snapshot.width()).expect("snapshot width fits usize");
    let height = usize::try_from(snapshot.height()).expect("snapshot height fits usize");
    let background = background_pixel(snapshot);
    for y in (0..height).rev() {
        let mut counts: std::collections::HashMap<[u8; 4], usize> =
            std::collections::HashMap::new();
        for x in 0..width {
            let offset = (y * width + x) * 4;
            let pixel: [u8; 4] = snapshot.rgba8()[offset..offset + 4]
                .try_into()
                .expect("a pixel is 4 bytes");
            if pixel != background && pixel[3] == 255 {
                *counts.entry(pixel).or_default() += 1;
            }
        }
        if let Some((color, count)) = counts.into_iter().max_by_key(|(_, count)| *count)
            && count >= 30
        {
            return color;
        }
    }
    panic!("no solid row band found in the frame — the last row never rendered");
}

/// The first scanline holding at least four pixels of `color`, top to bottom —
/// the probed row's top edge in this frame. Rows are 120px wide, so an edge's
/// own scanline carries the row's exact color in quantity while the blended
/// boundary pixels above it do not.
fn top_edge(snapshot: &crate::runner::HeadlessSnapshot, color: [u8; 4]) -> Option<usize> {
    let width = usize::try_from(snapshot.width()).expect("snapshot width fits usize");
    let height = usize::try_from(snapshot.height()).expect("snapshot height fits usize");
    (0..height).find(|&y| {
        (0..width)
            .filter(|&x| {
                let offset = (y * width + x) * 4;
                snapshot.rgba8()[offset..offset + 4] == color
            })
            .count()
            >= 4
    })
}

/// layout-spec.md §4.5: re-inserting an item whose exit is still mid-flight
/// creates an independent new instance with its own slot and insertion clock —
/// the departing ghost keeps fading inside its held slot until the removal
/// clock completes. The bottom row is the probe: while the ghost holds its
/// slot the sibling does not move; the re-insertion allocates a slot
/// immediately, so the reversal frame drops the sibling a whole row pitch
/// instead of nudging it.
#[test]
fn collection_membership_exit_reinsertion_adds_an_independent_instance() {
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1), SelfId::new(2)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&list))
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let sibling = bottom_row_color(&before);
    let resting_edge = top_edge(&before, sibling).expect("the bottom row renders at rest");

    // Remove the middle row and let the exit run ~500ms of its 1000ms course:
    // the ghost holds the departed slot at full size, so the bottom row does
    // not move while the removal clock runs.
    let _ = list.remove(1);
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-exit frame must produce a snapshot");
    let mid_edge = top_edge(&mid, sibling).expect("the bottom row renders mid-exit");
    assert!(
        mid_edge.abs_diff(resting_edge) <= 1,
        "~500ms into a 1000ms exit the ghost must still hold the departed slot, \
         so the bottom row stays at rest (rest {resting_edge}, mid {mid_edge})"
    );

    // Re-insert the same id before the exit finishes: the reversal frame. The
    // new instance allocates its slot immediately — the bottom row drops a
    // full row pitch — while the ghost's clock keeps running independently.
    list.insert(1, SelfId::new(1));
    let reversal = runtime
        .pump_at(true, start + Duration::from_millis(532))
        .into_snapshot()
        .expect("reversal frame must produce a snapshot");
    let reversal_edge =
        top_edge(&reversal, sibling).expect("the bottom row renders on the reversal frame");
    assert!(
        reversal_edge >= mid_edge + 20,
        "the re-inserted instance must allocate its own slot immediately: the \
         bottom row drops a row pitch on the reversal frame instead of riding \
         a resumed presence ({mid_edge} -> {reversal_edge})"
    );

    // Both clocks then settle at the restored membership: the removal clock
    // releases the ghost's slot at ~1016ms and the new instance's enter
    // finishes at ~1532ms.
    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_616))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    assert!(
        settled.rgba8() == before.rgba8(),
        "after both clocks settle, the restored membership must render \
         pixel-identical to the initial rest frame"
    );
}

/// layout-spec.md §4.5: removing an item whose enter is still mid-flight
/// replaces the live entry with a ghost that holds its slot until the removal
/// clock completes — a fixed-size layout-only slot, so the sibling neither
/// snaps back nor keeps sliding. Same probe as the exit reversal: the bottom
/// row's edge already rode the instantly allocated slot down, and the ghost
/// holds it there for the full clock instead of releasing it early.
#[test]
fn collection_membership_enter_reversal_holds_the_allocated_slot() {
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(2)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&list))
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let sibling = bottom_row_color(&before);
    let resting_edge = top_edge(&before, sibling).expect("the bottom row renders at rest");

    // Insert the middle row: the new instance allocates its slot immediately,
    // pushing the bottom row down a full row pitch while the enter fades in.
    list.insert(1, SelfId::new(1));
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-enter frame must produce a snapshot");
    let mid_edge = top_edge(&mid, sibling).expect("the bottom row renders mid-enter");
    assert!(
        resting_edge + 10 < mid_edge,
        "~500ms into a 1000ms enter the bottom row must already be displaced \
         (rest {resting_edge}, mid {mid_edge})"
    );

    // Remove it again before the enter finishes: the reversal frame. The
    // ghost holds the same slot the enter had allocated, so the sibling stays
    // exactly where it was — the removal clock releases it ~1000ms later, not
    // on this frame.
    let _ = list.remove(1);
    let reversal = runtime
        .pump_at(true, start + Duration::from_millis(532))
        .into_snapshot()
        .expect("reversal frame must produce a snapshot");
    let reversal_edge =
        top_edge(&reversal, sibling).expect("the bottom row renders on the reversal frame");
    assert!(
        reversal_edge.abs_diff(mid_edge) <= 2,
        "the ghost holds the allocated slot through the reversal frame: the \
         sibling stays put under the removal clock ({mid_edge} -> \
         {reversal_edge})"
    );

    // The removal clock then releases the slot and settles back at the
    // original membership.
    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_616))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    assert!(
        settled.rgba8() == before.rgba8(),
        "after the resumed exit completes, the original membership must render \
         pixel-identical to the initial rest frame"
    );
}

/// Pump frames until every filter of `content` has been set up and run once,
/// then return the frame that rendered them all. Filter setup is asynchronous
/// on the GPU painter (`AppliedFilterRuntime::ensure_setup` spawns it), so
/// its first frames draw nothing for the filter; the CPU raster runs a
/// filter from its first frame.
#[cfg(hydrolysis_cherenkov)]
fn pump_until_filters_render(
    runtime: &mut HeadlessRuntime,
    expected_filters: u32,
) -> crate::runner::HeadlessSnapshot {
    let start = Instant::now();
    for frame in 0..8_u32 {
        let result = runtime.pump_at(true, start + Duration::from_millis(16 * u64::from(frame)));
        if runtime.renderer().applied_filter_stats().0 == expected_filters {
            return result
                .into_snapshot()
                .expect("a frame that ran the filters must produce a snapshot");
        }
    }
    panic!("{expected_filters} applied filter(s) never ran within eight frames");
}

#[cfg(hydrolysis_cherenkov)]
fn pixel(snapshot: &crate::runner::HeadlessSnapshot, x: u32, y: u32) -> [u8; 4] {
    let index = ((y * snapshot.width() + x) * 4) as usize;
    snapshot.rgba8()[index..index + 4]
        .try_into()
        .expect("four channels per pixel")
}

#[cfg(hydrolysis_cherenkov)]
fn assert_red(snapshot: &crate::runner::HeadlessSnapshot, col: u32, row: u32) {
    let [red, green, blue, _] = pixel(snapshot, col, row);
    assert!(
        red > 160 && green < 90 && blue < 90,
        "pixel ({col}, {row}) must be the red box, got rgb({red}, {green}, {blue})"
    );
}

#[cfg(hydrolysis_cherenkov)]
fn assert_blue(snapshot: &crate::runner::HeadlessSnapshot, col: u32, row: u32) {
    let [red, green, blue, _] = pixel(snapshot, col, row);
    assert!(
        blue > 160 && red < 90,
        "pixel ({col}, {row}) must be the blue box, got rgb({red}, {green}, {blue})"
    );
}

/// Sibling filtered subtrees mount as separate engine filter layers, and each
/// filter still receives its own subtree's pixels: the two mounts must not
/// overlap or swap.
#[cfg(hydrolysis_cherenkov)]
#[test]
fn sibling_applied_filters_each_render_their_own_subtree() {
    fn filtered_boxes() -> AnyView {
        use waterui::prelude::*;
        AnyView::new(hstack((
            ().size(48.0, 48.0)
                .background(Color::srgb_hex("#DC2626"))
                .blur(2.0f32),
            ().size(48.0, 48.0)
                .background(Color::srgb_hex("#2563EB"))
                .blur(2.0f32),
        )))
    }

    let env = pumped_test_environment();
    let builder = AnyViewBuilder::<AnyView>::new(filtered_boxes);
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 96, 48, MinimalTestTheme::default());
    let snapshot = pump_until_filters_render(&mut runtime, 2);
    assert_eq!(
        runtime.renderer().applied_filter_stats().0,
        2,
        "both sibling filters must have encoded by the rendered frame"
    );
    assert_red(&snapshot, 24, 24);
    assert_blue(&snapshot, 72, 24);
}

/// A filter inside a filtered subtree is captured one level deeper, and that
/// level is rendered first, so the outer filter sees the inner filter's output
/// rather than an empty slot.
#[cfg(hydrolysis_cherenkov)]
#[test]
fn nested_applied_filters_capture_inner_before_outer() {
    fn nested_boxes() -> AnyView {
        use waterui::prelude::*;
        AnyView::new(
            ().size(32.0, 32.0)
                .background(Color::srgb_hex("#DC2626"))
                .blur(2.0f32)
                .padding_with(EdgeInsets::all(32.0))
                .background(Color::srgb_hex("#2563EB"))
                .blur(2.0f32),
        )
    }

    let env = pumped_test_environment();
    let builder = AnyViewBuilder::<AnyView>::new(nested_boxes);
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 96, 96, MinimalTestTheme::default());
    let snapshot = pump_until_filters_render(&mut runtime, 2);
    assert_eq!(
        runtime.renderer().applied_filter_stats().0,
        2,
        "the nested and the outer filter must both have encoded"
    );
    assert_red(&snapshot, 48, 48);
    assert_blue(&snapshot, 48, 12);
    assert_blue(&snapshot, 12, 48);
}

/// layout-spec.md §4.5: a removal that lands after a long frame idle still
/// runs the full 1000ms removal clock — the ghost is born at the reconcile's
/// own frame instant, so an idle stretch cannot feed a stale collection-wide
/// tick into the fresh clock and pop the held slot early.
#[test]
fn collection_removal_after_idle_holds_the_sibling_slot() {
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1), SelfId::new(2)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&list))
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let sibling = bottom_row_color(&before);

    // A first dirty frame stamps the transition tick; let that insertion
    // settle, then capture the pre-removal baseline: the sibling edge while
    // the departing row is still live. The tree then goes idle for ten
    // seconds with no frames at all.
    list.insert(1, SelfId::new(3));
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let seeded = runtime
        .pump_at(true, start + Duration::from_millis(1_032))
        .into_snapshot()
        .expect("pre-removal frame must produce a snapshot");
    let resting_edge =
        top_edge(&seeded, sibling).expect("the bottom row renders before the removal");

    // Remove original row 1 (index 2 after the seed insert) after the idle:
    // the membership change lands inside one reconcile at ~t0+10s, and its
    // fresh ghost's first delta must measure from the reconcile's own
    // instant — not the stale tick. The event frame itself still shows the
    // ghost holding the departed slot.
    let _ = list.remove(2);
    let event = runtime
        .pump_at(true, start + Duration::from_secs(10))
        .into_snapshot()
        .expect("removal event frame must produce a snapshot");
    let event_edge = top_edge(&event, sibling).expect("the bottom row renders at the event");
    assert!(
        event_edge.abs_diff(resting_edge) <= 1,
        "at the removal event the ghost must already hold the departed slot \
         (rest {resting_edge}, event {event_edge})"
    );

    // ~500ms into the 1000ms removal the ghost still holds the departed
    // slot, so the sibling's top edge has not moved.
    let mid = runtime
        .pump_at(
            true,
            start + Duration::from_secs(10) + Duration::from_millis(500),
        )
        .into_snapshot()
        .expect("mid-exit frame must produce a snapshot");
    let mid_edge = top_edge(&mid, sibling).expect("the bottom row renders mid-exit");
    assert!(
        mid_edge.abs_diff(resting_edge) <= 1,
        "~500ms into the removal the ghost must still hold the slot after an \
         idle stretch (rest {resting_edge}, mid {mid_edge})"
    );

    // At +1001ms the removal clock has completed: the slot releases and the
    // sibling moves up a full row pitch.
    let settled = runtime
        .pump_at(
            true,
            start + Duration::from_secs(10) + Duration::from_millis(1_001),
        )
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    let settled_edge = top_edge(&settled, sibling).expect("the bottom row renders after the exit");
    assert!(
        settled_edge + 20 < resting_edge,
        "after the removal clock completes the sibling must move up the \
         released row pitch (rest {resting_edge}, settled {settled_edge})"
    );
}

/// An insertion that lands after a long frame idle starts at zero presence:
/// the new row is absent at the event itself and mid-insertion 500ms later,
/// never retroactively settled by the idle stretch that preceded it.
#[test]
fn collection_insertion_after_idle_starts_absent_then_grows() {
    let truth_list: BindingList<SelfId<u64>> = BindingList::from(vec![
        SelfId::new(0),
        SelfId::new(1),
        SelfId::new(2),
        SelfId::new(3),
    ]);
    let truth_builder = AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&truth_list));
    let mut truth_runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        truth_builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let expected = truth_runtime
        .pump_at(true, Instant::now())
        .into_snapshot()
        .expect("ground-truth frame must produce a snapshot");

    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(2)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || transition_color_stack(&list))
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let sibling = bottom_row_color(&before);

    // A first dirty frame stamps the transition tick; let that push settle,
    // then capture the pre-insertion baseline — a non-scrolling `VStack`
    // centres its rows in the window, so pushing row 3 shifts row 2 before
    // the idle stretch begins. The tree then goes idle for ten seconds with
    // no frames at all — the fresh clock's first delta must still measure
    // from the reconcile's own instant.
    list.push(SelfId::new(3));
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let seeded = runtime
        .pump_at(true, start + Duration::from_millis(1_032))
        .into_snapshot()
        .expect("pre-insertion frame must produce a snapshot");
    let before_edge =
        top_edge(&seeded, sibling).expect("the following sibling renders before the insertion");

    // Insert row 1 after the idle: the slot is allocated on this frame —
    // the following sibling drops — while the row itself starts at zero
    // presence, so the band inside its slot is still the background.
    list.insert(1, SelfId::new(1));
    let event = runtime
        .pump_at(true, start + Duration::from_secs(10))
        .into_snapshot()
        .expect("insertion event frame must produce a snapshot");
    let event_edge = top_edge(&event, sibling).expect("the following sibling renders at the event");
    assert!(
        event_edge >= before_edge + 20,
        "the insertion allocates the new row's slot immediately: the following \
         sibling drops at the event (before {before_edge}, event {event_edge})"
    );
    // Probe the inserted row's band centre — 10px spacing plus half of the
    // 40px row above the following sibling's top edge.
    let band_y = event_edge.saturating_sub(30);
    let band_event = pixel_at(&event, 200, band_y);
    let band_bg = background_pixel(&event);
    assert_eq!(
        band_event, band_bg,
        "at the insertion event the new row must start absent: its slot band \
         still shows the background"
    );

    // +500ms: the enter is mid-flight — the band blends the row in, so its
    // contrast against the background is nonzero but still below the settled
    // contrast read at the same coordinate after the clock completes.
    let mid = runtime
        .pump_at(
            true,
            start + Duration::from_secs(10) + Duration::from_millis(500),
        )
        .into_snapshot()
        .expect("mid-enter frame must produce a snapshot");
    let settled = runtime
        .pump_at(
            true,
            start + Duration::from_secs(10) + Duration::from_millis(1_001),
        )
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    let mid_contrast = rgb_contrast(pixel_at(&mid, 200, band_y), band_bg);
    let settled_contrast = rgb_contrast(pixel_at(&settled, 200, band_y), band_bg);
    assert!(
        mid_contrast > 0 && mid_contrast < settled_contrast,
        "~500ms into a 1000ms enter the inserted row must be visibly growing \
         in — contrast {mid_contrast} between 0 and settled {settled_contrast}"
    );
    assert_eq!(
        pixel_at(&settled, 200, band_y),
        pixel_at(&expected, 200, band_y),
        "after the enter completes the band matches the settled ground truth"
    );
}

/// Squared RGB distance between two pixels — a monotonic blend measure.
fn rgb_contrast(pixel: [u8; 4], reference: [u8; 4]) -> u32 {
    pixel
        .iter()
        .zip(reference.iter())
        .take(3)
        .map(|(&a, &b)| {
            let diff = i32::from(a) - i32::from(b);
            u32::try_from(diff * diff).expect("a squared channel difference fits u32")
        })
        .sum()
}

/// The RGBA value of one pixel in `snapshot`.
fn pixel_at(snapshot: &crate::runner::HeadlessSnapshot, x: usize, y: usize) -> [u8; 4] {
    let width = usize::try_from(snapshot.width()).expect("snapshot width fits usize");
    let offset = (y * width + x) * 4;
    snapshot.rgba8()[offset..offset + 4]
        .try_into()
        .expect("a pixel is 4 bytes")
}

/// A `.transition(...)` no structural site swaps — here the window root —
/// is reported: it has no clock to run on, so the content is drawn without
/// the transition.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "structural transition owner")
)]
fn transition_outside_a_structural_site_is_reported_and_drawn_without_it() {
    let builder = AnyViewBuilder::<AnyView>::new(|| {
        AnyView::new(
            ().size(80.0, 40.0)
                .transition(PropertyTransition::opacity()),
        )
    });
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let _ = runtime.pump_at(true, Instant::now());
}

/// A transition still needing pixel capture after reduction is rejected when
/// the collection starts the removal clock — not drawn through.
#[derive(Clone, Copy)]
struct CaptureOnlyTransition;

impl waterui_structural_transition::Transition for CaptureOnlyTransition {
    fn captures_content(&self, _phase: waterui_structural_transition::TransitionPhase) -> bool {
        true
    }
}

/// A capture-requiring transition whose `body` does not expand to a
/// `FilteredView` chain over the empty content is rejected with a contract
/// violation when its overlay initializes.
#[test]
#[cfg_attr(
    all(debug_assertions, waterui_feature = "effects", hydrolysis_gpu_painter),
    should_panic(expected = "`FilteredView` chain over the empty content")
)]
#[cfg_attr(
    all(
        debug_assertions,
        not(all(waterui_feature = "effects", hydrolysis_gpu_painter))
    ),
    should_panic(expected = "pixel-capture transitions")
)]
fn pixel_transition_on_a_collection_item_is_reported_and_runs_without_the_overlay() {
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || {
            transition_color_stack_with(&list, CaptureOnlyTransition)
        })
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let _ = runtime.pump_at(true, start);
    let _ = list.remove(0);
    let _ = runtime.pump_at(true, start + Duration::from_millis(16));
}

/// With reduce-motion declared, the capture transition's reduced form is a
/// property transition — opacity still animates and nothing panics.
#[test]
fn reduced_pixel_transition_runs_as_opacity() {
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || {
            transition_color_stack_with(&list, CaptureOnlyTransition)
        })
    };
    let mut env = test_environment();
    env.insert(ReduceMotion::new(true));
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 400, 640, MinimalTestTheme::default());
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let sibling = bottom_row_color(&before);
    let resting_edge = top_edge(&before, sibling).expect("the bottom row renders at rest");
    // Probe the departed row's band centre — one pitch above the sibling's
    // top edge — so the ghost's fading opacity is measured in-band.
    let band_y = resting_edge.saturating_sub(25);
    let band_bg = background_pixel(&before);
    let band_initial = pixel_at(&before, 200, band_y);
    let opaque_contrast = rgb_contrast(band_initial, band_bg);
    assert!(
        opaque_contrast > 0,
        "the departing row must start opaque inside its band"
    );

    let _ = list.remove(0);
    // The reduced spec resolves to opacity: the ghost holds its slot while
    // fading, so the sibling's top edge is unchanged.
    let event = runtime
        .pump_at(true, start + Duration::from_millis(16))
        .into_snapshot()
        .expect("removal event frame must produce a snapshot");
    let event_edge = top_edge(&event, sibling).expect("the bottom row renders at the event");
    assert!(
        event_edge.abs_diff(resting_edge) <= 1,
        "the ghost must hold the departed slot at the event (rest {resting_edge}, event {event_edge})"
    );
    let mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-exit frame must produce a snapshot");
    let mid_edge = top_edge(&mid, sibling).expect("the bottom row renders mid-exit");
    assert!(
        mid_edge.abs_diff(resting_edge) <= 1,
        "~500ms into the removal the ghost must still hold the slot (rest {resting_edge}, mid {mid_edge})"
    );
    let mid_contrast = rgb_contrast(pixel_at(&mid, 200, band_y), band_bg);
    assert!(
        mid_contrast > 0 && mid_contrast < opaque_contrast,
        "~500ms into the removal the ghost must be partially faded — contrast \
         {mid_contrast} between 0 and opaque {opaque_contrast}"
    );

    // After the clock completes the slot releases and the sibling moves up.
    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_616))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    let settled_edge = top_edge(&settled, sibling).expect("the bottom row renders after the exit");
    assert!(
        settled_edge + 20 < resting_edge,
        "after the reduced removal completes the sibling must move up (rest {resting_edge}, settled {settled_edge})"
    );
}

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
#[derive(Clone, Copy)]
struct InvertPixelTransition;

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
impl waterui_structural_transition::Transition for InvertPixelTransition {
    fn captures_content(&self, _phase: waterui_structural_transition::TransitionPhase) -> bool {
        true
    }

    fn body<V: waterui_core::View>(
        &self,
        content: V,
        _transition_context: waterui_structural_transition::TransitionContext,
    ) -> impl waterui_core::View {
        use waterui_graphics::FilterViewExt as _;
        content.invert()
    }
}

/// A pixel-capture removal transition captures the outgoing subtree once on
/// the GPU, renders through `FilteredView` in the window-level overlay while
/// holding its slot, and ignores subsequent reactive mutations to the removed
/// subtree until the transition completes.
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
#[test]
fn pixel_transition_removal_freezes_capture_and_renders_in_overlay() {
    let row0_color = Binding::container(Color::srgb(240, 20, 20));
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1)]);
    let builder = {
        let list = list.clone();
        let row0_color = row0_color.clone();
        AnyViewBuilder::<AnyView>::new(move || {
            let row0_color = row0_color.clone();
            AnyView::new(
                VStack::for_each(list.clone(), move |id: SelfId<u64>| {
                    let fill: AnyView = if *id == 0 {
                        AnyView::new(().size(400.0, 50.0).background(row0_color.clone()))
                    } else {
                        AnyView::new(().size(400.0, 50.0).background(Color::srgb(20, 40, 240)))
                    };
                    fill.transition(InvertPixelTransition)
                        .animation(Animation::linear(Duration::from_millis(1_000)))
                })
                .spacing(0.0),
            )
        })
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let sibling = bottom_row_color(&before);
    let resting_edge = top_edge(&before, sibling).expect("bottom row renders at rest");
    let band_y = resting_edge.saturating_sub(25);
    let initial = pixel_at(&before, 200, band_y);
    assert!(
        initial[0] > 200 && initial[1] < 60 && initial[2] < 60,
        "row 0 starts bright red, got {initial:?}"
    );

    // Remove row 0 and pump until the async filter pipeline finishes setup and
    // captures the frozen removal frame.
    let _ = list.remove(0);
    let mut now = start + Duration::from_millis(16);
    let mut mid = runtime
        .pump_at(true, now)
        .into_snapshot()
        .expect("removal event frame must produce a snapshot");
    for _ in 0..40 {
        if runtime.renderer().applied_filter_stats().0 > 0 {
            break;
        }
        now += Duration::from_millis(16);
        mid = runtime
            .pump_at(true, now)
            .into_snapshot()
            .expect("filter warmup frame must produce a snapshot");
    }
    assert!(
        runtime.renderer().applied_filter_stats().0 > 0,
        "pixel removal overlay must encode its filter pass"
    );
    let mid_edge = top_edge(&mid, sibling).expect("bottom row stays placed during removal");
    assert!(
        mid_edge.abs_diff(resting_edge) <= 1,
        "pixel removal ghost must keep its slot (rest {resting_edge}, mid {mid_edge})"
    );
    // Linear-light ColorInvert of srgb(240, 20, 20) encodes to ~[101, 254, 254, 255].
    let inverted_red = pixel_at(&mid, 200, band_y);
    assert!(
        inverted_red[0] < 130 && inverted_red[1] > 220 && inverted_red[2] > 220,
        "inverted red ghost must appear cyan in the overlay, got {inverted_red:?}"
    );

    // Mutate the removed row's color binding to bright green: a live capture
    // would invert green to magenta (~[254, 101, 254, 255]), whereas a single
    // frozen capture keeps the original inverted-red cyan snapshot.
    row0_color.set(Color::srgb(20, 240, 20));
    now += Duration::from_millis(100);
    let after_mutate = runtime
        .pump_at(true, now)
        .into_snapshot()
        .expect("post-mutation removal frame must produce a snapshot");
    let still_frozen = pixel_at(&after_mutate, 200, band_y);
    assert!(
        still_frozen[0] < 130 && still_frozen[1] > 220 && still_frozen[2] > 220,
        "frozen removal capture must ignore post-removal mutations, got {still_frozen:?}"
    );

    // After completion the ghost slot releases and the sibling moves up.
    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_600))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    let settled_edge = top_edge(&settled, sibling).expect("bottom row renders after removal");
    assert!(
        settled_edge + 20 < resting_edge,
        "sibling must move up after pixel removal completes (rest {resting_edge}, settled {settled_edge})"
    );
}

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
struct RecordingOutputSizeEffect {
    observed_outputs: std::sync::Arc<std::sync::Mutex<Vec<(u32, u32)>>>,
}

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
impl waterui_graphics::backend::filtrate::Effect for RecordingOutputSizeEffect {
    fn setup(
        &mut self,
        _ctx: &waterui_graphics::backend::filtrate::EffectContext<'_>,
    ) -> impl core::future::Future<Output = waterui_graphics::backend::filtrate::EffectSetupResult>
    {
        core::future::ready(Ok(()))
    }

    fn encode_render(
        &mut self,
        _input: &waterui_graphics::backend::filtrate::EffectInput<'_>,
        output: &waterui_graphics::backend::filtrate::EffectOutput<'_>,
        encoder: &mut waterui_graphics::gpu::wgpu::CommandEncoder,
    ) -> waterui_graphics::backend::filtrate::EffectRenderResult {
        use waterui_graphics::gpu::wgpu;

        self.observed_outputs
            .lock()
            .expect("observed outputs lock")
            .push((output.texture().width(), output.texture().height()));
        let view = output
            .texture()
            .create_view(&wgpu::TextureViewDescriptor::default());
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("recording-output-size-clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLUE),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });
        Ok(false)
    }

    fn retained_memory(&self) -> waterui_graphics::backend::filtrate::RetainedMemory {
        waterui_graphics::backend::filtrate::RetainedMemory::default()
    }

    fn trim(&mut self) {}
}

/// Updating a reactive `OutputSize` binding on a `FilteredView` updates the
/// filter's GPU output texture size and redraws without rebuilding the subtree.
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
#[test]
fn filtered_view_reactive_output_size_updates_without_rebuilding_subtree() {
    use std::sync::{Arc, Mutex};
    use waterui_graphics::filter_view::{OutputSize, WithEffect};

    let output_size = Binding::container(OutputSize::Scale(1.0));
    let builds = Rc::new(Cell::new(0_usize));
    let observed_outputs = Arc::new(Mutex::new(Vec::new()));
    let builder = {
        let output_size = output_size.clone();
        let builds = Rc::clone(&builds);
        let observed_outputs = Arc::clone(&observed_outputs);
        AnyViewBuilder::<AnyView>::new(move || {
            builds.set(builds.get() + 1);
            let effect = RecordingOutputSizeEffect {
                observed_outputs: Arc::clone(&observed_outputs),
            };
            AnyView::new(
                WithEffect::new(
                    ().size(120.0, 80.0).background(Color::srgb(220, 30, 30)),
                    effect,
                )
                .output_size(output_size.clone()),
            )
        })
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        240,
        160,
        MinimalTestTheme::default(),
    );
    let _ = pump_until_filters_render(&mut runtime, 1);
    assert_eq!(
        builds.get(),
        1,
        "initial mount builds the filtered subtree once"
    );
    // `HeadlessRuntime::new_for_tests` renders at 2x scale, so a 120×80 logical
    // subtree captures at 240×160 physical pixels under `OutputSize::Scale(1.0)`.
    assert_eq!(
        observed_outputs.lock().expect("lock").last().copied(),
        Some((240, 160)),
        "initial OutputSize::Scale(1.0) must render at physical input size (240, 160)"
    );

    output_size.set(OutputSize::Fixed {
        width: 64,
        height: 32,
    });
    let _ = pump_until_filters_render(&mut runtime, 1);
    assert_eq!(
        builds.get(),
        1,
        "changing reactive OutputSize must not rebuild the filtered subtree"
    );
    assert_eq!(
        observed_outputs.lock().expect("lock").last().copied(),
        Some((64, 32)),
        "reactive OutputSize::Fixed must update the GPU output texture dimensions"
    );
}

/// Toggling a reactive `ReduceMotion` binding mid-session switches a mounted
/// `Dynamic` transition site (`watch`) between the full `move_in` slide and its
/// `reduced()` opacity fade without rebuilding the outer host.
#[test]
fn live_reduce_motion_toggle_switches_dynamic_transition_variant() {
    use waterui_structural_transition::Edge;

    let setting = Binding::bool(false);
    let show = Binding::bool(false);
    let builder = {
        let show = show.clone();
        AnyViewBuilder::<AnyView>::new(move || {
            AnyView::new(watch(show.clone(), |visible| {
                if visible {
                    AnyView::new(
                        ().size(120.0, 80.0)
                            .background(Color::srgb(220, 40, 40))
                            .transition(PropertyTransition::move_in(Edge::Bottom))
                            .animation(Animation::linear(Duration::from_millis(1_000))),
                    )
                } else {
                    AnyView::new(())
                }
            }))
        })
    };
    let mut env = test_environment();
    env.insert(ReduceMotion::new(setting.clone()));
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, 120, 80, MinimalTestTheme::default());
    let start = Instant::now();
    let empty = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("empty initial frame must produce a snapshot");
    let bg = pixel_at(&empty, 60, 10);

    // First insertion with Reduce Motion disabled: full bottom slide.
    show.set(true);
    let _ = runtime.pump_at(true, start + Duration::from_millis(16));
    let full_mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-insertion slide frame must produce a snapshot");
    assert_eq!(
        pixel_at(&full_mid, 60, 10),
        bg,
        "full move_in(Bottom) keeps top region empty mid-slide"
    );
    assert!(
        rgb_contrast(pixel_at(&full_mid, 60, 60), bg) > 50,
        "full move_in(Bottom) renders bottom region mid-slide"
    );
    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_200))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    let opaque_contrast = rgb_contrast(pixel_at(&settled, 60, 10), bg);
    assert!(opaque_contrast > 50);

    // Remove and settle, then enable Reduce Motion mid-session.
    show.set(false);
    let _ = runtime.pump_at(true, start + Duration::from_millis(1_216));
    let _ = runtime.pump_at(true, start + Duration::from_millis(2_400));
    setting.set(true);

    // Second insertion on the same mounted host: reduced opacity fade in place.
    show.set(true);
    let _ = runtime.pump_at(true, start + Duration::from_millis(2_416));
    let reduced_mid = runtime
        .pump_at(true, start + Duration::from_millis(2_916))
        .into_snapshot()
        .expect("mid-insertion reduced frame must produce a snapshot");
    let top_pixel = pixel_at(&reduced_mid, 60, 10);
    let bottom_pixel = pixel_at(&reduced_mid, 60, 60);
    assert_eq!(
        top_pixel, bottom_pixel,
        "reduced move_in(Bottom) must fade in place without vertical slide"
    );
    let reduced_contrast = rgb_contrast(top_pixel, bg);
    assert!(
        reduced_contrast > 0 && reduced_contrast < opaque_contrast,
        "reduced transition must be partially faded mid-insertion ({reduced_contrast} vs opaque {opaque_contrast})"
    );
}

/// A blur transition on a row is realized as a property: halfway through the
/// removal the ghost still holds its slot and draws blurred — different from
/// both the rest frame and the settled frame — and the removal then settles
/// exactly like any other.
#[cfg(hydrolysis_cherenkov)]
#[test]
fn blur_transition_on_a_collection_item_blurs_the_ghost() {
    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || {
            transition_color_stack_with(&list, PropertyTransition::blur(4.0))
        })
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let sibling = bottom_row_color(&before);
    let resting_edge = top_edge(&before, sibling).expect("the bottom row renders at rest");
    let _ = list.remove(0);
    // The ghost's clock is born at the removal frame; +516ms samples a
    // nonzero radius mid-flight.
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-exit frame must produce a snapshot");
    assert!(
        mid.rgba8() != before.rgba8(),
        "halfway through the blur removal the ghost is not drawn at rest"
    );
    let mid_edge = top_edge(&mid, sibling).expect("the bottom row renders mid-exit");
    assert!(
        mid_edge.abs_diff(resting_edge) <= 1,
        "the blurred ghost still holds its slot (rest {resting_edge}, mid {mid_edge})"
    );
    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_616))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    let settled_edge = top_edge(&settled, sibling).expect("the bottom row renders after the exit");
    assert!(
        settled_edge + 20 < resting_edge,
        "after the blur removal completes the sibling moves up (rest {resting_edge}, \
         settled {settled_edge})"
    );
}

/// A `.transition(...)` inside a type-erased row is owned by the row: the
/// declaration is claimed from the built row rather than from the declared
/// view's static type, so the removal animates and settles like a typed row.
#[test]
fn transition_inside_an_erased_collection_row_is_owned_by_the_row() {
    fn erased_rows(list: &BindingList<SelfId<u64>>) -> AnyView {
        AnyView::new(VStack::for_each(list.clone(), |item: SelfId<u64>| {
            #[allow(clippy::cast_possible_truncation)]
            let shade = 40 + (*item as u8) * 70;
            AnyView::new(
                ().size(120.0, 40.0)
                    .background(Color::srgb(shade, 90, 160))
                    .transition(PropertyTransition::opacity())
                    .animation(Animation::linear(Duration::from_millis(1_000))),
            )
        }))
    }
    let truth_list: BindingList<SelfId<u64>> = BindingList::from(vec![SelfId::new(1)]);
    let mut truth_runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        AnyViewBuilder::<AnyView>::new(move || erased_rows(&truth_list)),
        400,
        640,
        MinimalTestTheme::default(),
    );
    let expected = truth_runtime
        .pump_at(true, Instant::now())
        .into_snapshot()
        .expect("ground-truth frame must produce a snapshot");

    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || erased_rows(&list))
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let _ = list.remove(0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-exit frame must produce a snapshot");
    assert!(
        mid.rgba8() != before.rgba8() && mid.rgba8() != expected.rgba8(),
        "halfway through the removal the erased row's ghost is fading"
    );
    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_616))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    assert!(
        settled.rgba8() == expected.rgba8(),
        "after the removal the stack renders pixel-identical to a fresh build"
    );
}

/// A non-virtualized collection (an `AbsoluteLayout` overlay) owns its rows'
/// transitions the same way: a removed row's ghost fades over the row under
/// it, then the collection settles to a fresh build of the final membership.
#[test]
fn absolute_collection_row_removal_fades_then_settles() {
    fn overlay_rows(list: &BindingList<SelfId<u64>>) -> AnyView {
        AnyView::new(zstack((
            ().size(360.0, 600.0),
            LazyContainer::new(
                AbsoluteLayout,
                ForEach::new(list.clone(), |item: SelfId<u64>| {
                    let id = u8::try_from(*item % 4).unwrap_or(0);
                    Color::srgb(40 + id * 50, 90, 160)
                        .size(80.0, 40.0)
                        .transition(PropertyTransition::opacity())
                        .animation(Animation::linear(Duration::from_millis(1_000)))
                }),
            ),
        )))
    }
    let truth_list: BindingList<SelfId<u64>> = BindingList::from(vec![SelfId::new(0)]);
    let mut truth_runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        AnyViewBuilder::<AnyView>::new(move || overlay_rows(&truth_list)),
        400,
        640,
        MinimalTestTheme::default(),
    );
    let expected = truth_runtime
        .pump_at(true, Instant::now())
        .into_snapshot()
        .expect("ground-truth frame must produce a snapshot");

    let mut list: BindingList<SelfId<u64>> =
        BindingList::from(vec![SelfId::new(0), SelfId::new(1)]);
    let builder = {
        let list = list.clone();
        AnyViewBuilder::<AnyView>::new(move || overlay_rows(&list))
    };
    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        400,
        640,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    let before = runtime
        .pump_at(true, start)
        .into_snapshot()
        .expect("initial frame must produce a snapshot");
    let _ = list.remove(1);
    let _ = runtime.pump_at(false, start + Duration::from_millis(16));
    let mid = runtime
        .pump_at(true, start + Duration::from_millis(516))
        .into_snapshot()
        .expect("mid-exit frame must produce a snapshot");
    assert!(
        mid.rgba8() != before.rgba8() && mid.rgba8() != expected.rgba8(),
        "halfway through the removal the top row's ghost is fading over the row under it"
    );
    let settled = runtime
        .pump_at(true, start + Duration::from_millis(1_616))
        .into_snapshot()
        .expect("settled frame must produce a snapshot");
    assert!(
        settled.rgba8() == expected.rgba8(),
        "after the removal the overlay renders pixel-identical to a fresh build"
    );
}
