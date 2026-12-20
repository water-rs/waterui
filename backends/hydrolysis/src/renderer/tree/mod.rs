//! Persistent retained render tree — the sole render path.
//!
//! A [`RenderNode`] is built exactly once from the app's `body()` at window
//! startup and retained for the window's lifetime. It holds the view's *live*
//! reactive inputs (`Computed`/`Binding`/`impl Signal`), not snapshots, and is
//! refreshed every frame by [`HydrolysisRenderer::flush_window_tree`] in three
//! steps:
//!
//! - [`RenderNode::patch`] applies pending structural changes first: a
//!   `Dynamic` host rebuilds only its own child subtree and a collection
//!   reconciles membership by id — never a whole-window rebuild.
//! - A geometry refresh runs [`RenderNode::layout`]: it re-reads signals,
//!   re-measures, and re-places the subtree, caching each container's child
//!   frames. A reactive value change that alters a leaf's size therefore reflows
//!   its ancestors with no `body()` rebuild.
//! - [`RenderNode::flush`] records the subtree into the nodes' programs from
//!   the cached placements. Steady-state visual animation frames run only this
//!   step; they do not repeat layout or window-size-limit negotiation.
//!
//! This is the architecture validated by `tests::perf_full_rebuild`: a
//! geometry-static flush of a 160-row screen is ~tens of microseconds (the
//! layout cache is load-bearing), well under the 120fps budget, whereas
//! re-dispatching the same screen from the `View` tree costs ~15ms.

macro_rules! impl_widget_behavior {
    ($state:ty, $render:path, $measure:expr $(, $priority:expr)? $(; prepare: $prepare:ident)? $(; dirty: $dirty:ident)? $(; a11y: $a11y:path)? $(; renders_nothing: $renders_nothing:literal)? $(; surface: $surface:ident)? $(; page: $page:path)? $(; label: $label:ident)?) => {
        impl<E: crate::text::TextEngine> WidgetBehavior<E> for RefCell<$state> {
            $(fn priority(&self) -> i32 { $priority })?

            $(fn renders_nothing(&self) -> bool { $renders_nothing })?

            fn render(
                self: Rc<Self>,
                renderer: &mut HydrolysisRenderer<E>,
                ctx: RenderContext,
                env: &Environment,
                safe_area: Option<safe_area::SafeAreaLayout>,
            ) {
                let mut widget_ctx = WidgetRenderContext::new(renderer, ctx, safe_area);
                $render(&mut widget_ctx, &self, env);
            }

            fn measure(
                &self,
                state: &mut HydroState<E>,
                proposal: ProposalSize,
                env: &Environment,
                theme: &Rc<dyn crate::theme::WidgetTheme>,
            ) -> ViewDimensions {
                ($measure)(&self.borrow(), proposal, state, env, theme)
            }

            $(fn take_layout_dirty(&self) -> bool {
                self.borrow_mut().$dirty()
            })?

            $(fn prepare(&self, renderer: &mut HydrolysisRenderer<E>, env: &Environment) {
                self.borrow_mut().$prepare(renderer, env);
            })?

            $(
                fn claim_page_transition(
                    &self,
                ) -> Option<waterui_structural_transition::TransitionSpec> {
                    $page(&self.borrow())
                }
            )?

            $(
                #[cfg(feature = "accessibility")]
                fn accessibility_label(
                    &self,
                    renderer: &mut SemanticCore<E>,
                    env: &Environment,
                ) -> Option<String> {
                    self.borrow().$label(renderer, env)
                }
            )?

            $(
                fn update_scroll_surface(&self, facts: Option<safe_area::ScrollSurfaceFacts>) {
                    self.borrow().$surface.facts.set(facts);
                }
            )?

            $(
                #[cfg(feature = "accessibility")]
                #[cfg(hydrolysis_cherenkov)]
                fn emit_accessibility(
                    self: Rc<Self>,
                    renderer: &mut SemanticCore<E>,
                    env: &Environment,
                ) {
                    $a11y(renderer, &self, env);
                }
            )?
        }
    };
}

mod build;
mod build_controls;
mod build_views;
mod collection;
mod flush;
#[cfg(feature = "accessibility")]
mod label;
mod layout;
mod nodes;
mod provided;
pub(super) mod safe_area;
mod subview;
pub(super) mod transition;
mod window;

pub use build::backend::held_with_foreground;
pub use collection::*;
#[cfg(all(
    feature = "accessibility",
    hydrolysis_cherenkov,
    hydrolysis_hosted,
    hydrolysis_gpu
))]
pub use provided::HydroProvidedA11yHost;
pub use provided::{HydroProvidedBehavior, HydroProvidedRenderHost, HydroProvidedSlot};

/// A child view held for Hydrolysis to build later: a payload's child in
/// Hydrolysis's child slot.
pub type HeldChild<E> = waterui_backend_core::Child<build::backend::HydroFamily<E>>;
pub use nodes::*;
use subview::NodeSubView;
#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub use window::InitialWindowTree;
pub use window::{PatchOutcome, WindowLayoutState};

// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::renderer::lazy::{
    LazyContainerConfig, LazyGridConfig, LazyStackAxisConfig, VirtualExtentIndex,
    lazy_container_config, place_lazy_grid_cell, place_lazy_stack_item,
};
use crate::renderer::render::{MemoGate, NodeMeasureEntry};
use crate::scroll::{ScrollHandle, ScrollRun, ScrollRunOutcome};
use core::cell::Cell;
use core::ops::Range;
use nami::watcher::BoxWatcherGuard;
use nami::{Binding, Computed};
use std::rc::{Rc, Weak};
use waterui_animation::animation::Animation;
use waterui_backend_core::scroll::animated_row_scroll_approach;
use waterui_core::id::Id as RawId;
use waterui_core::layout::{LayoutPriority, PlacedGeometry, Point, Rect, Size, UnitPoint};
use waterui_core::views::{AnyViews, AnyViewsSnapshot};
use waterui_layout::scroll::{
    Axis as ScrollAxis, ScrollCollectionId, ScrollDriver, ScrollItemTarget, ScrollTarget,
};
use waterui_signal::MainThreadBound;

/// The type-erased item identity used by [`CollectionNode`]'s reconcile.
type CollectionItemId = RawId;

/// A node in the persistent retained render tree. The render-primitive set is
/// closed by the nature of a self-drawn renderer; the open `HydroDispatcher` maps
/// the open universe of `View` types onto this closed set.
pub enum RenderNode<E: crate::text::TextEngine> {
    /// A solid fill of the node's bounds.
    Color(ColorNode<E>),
    /// A styled-text leaf holding its reactive content/alignment.
    Text(Box<TextNode<E>>),
    /// A layout container owning child nodes and their cached frames.
    Container(Box<ContainerNode<E>>),
    /// An animated-opacity layer wrapping a child (layout-transparent).
    Opacity(Box<OpacityNode<E>>),
    /// An animated scale transform wrapping a child (layout-transparent).
    Scale(Box<ScaleNode<E>>),
    /// An animated rotation transform wrapping a child (layout-transparent).
    Rotation(Box<RotationNode<E>>),
    /// An animated offset transform wrapping a child (layout-transparent).
    Offset(Box<OffsetNode<E>>),
    /// Holds a retained guard (e.g. a signal-watcher subscription) alive for its
    /// subtree's lifetime; layout-transparent. Recursing through it (instead of
    /// capturing) lets reactive/effect descendants like `CanvasView` reach their
    /// dedicated nodes.
    Retain(Box<RetainNode<E>>),
    /// A scoped-environment wrapper: carries the environment a subtree was built
    /// under so it is also the environment used at `measure`/`layout`/`flush`.
    /// Env scoping (`.font()` / `.foreground()` / locale / theme) is read every
    /// frame by text shaping and accessibility resolution, so it cannot be
    /// flattened away at build time — it must travel with the node. Layout-transparent.
    Env(Box<EnvNode<E>>),
    /// A scroll view: owns its content as a persistent child, lays it out at the
    /// full content size, and applies the scroll offset as a per-frame transform
    /// (viewport clip + translate). No content cache — the child IS the retained
    /// content, so scrolling re-flushes at the new offset without re-dispatch.
    Scroll(Box<ScrollNode<E>>),
    /// A retained, reactive, non-virtualized collection (an `AbsoluteLayout`/
    /// `ZStack` overlay or a transition collection): renders every item, reconciles
    /// membership changes by id (unchanged items keep their node and state, new ids
    /// are built, removed ids are dropped), and relays out — no whole-window rebuild.
    Collection(Box<CollectionNode<E>>),
    /// A viewport-virtualized lazy stack (a `VStack`/`HStack` `LazyContainer`,
    /// typically inside a scroll): builds, measures, and encodes only the items in
    /// the current visible window, so cost is bounded by visible rows regardless of
    /// total count. Re-resolves the window each flush from the enclosing scroll's
    /// pushed viewport, so scrolling reveals new rows without re-dispatch.
    LazyStack(Box<LazyStackNode<E>>),
    /// A self-drawn `Canvas` leaf owning its concrete [`CanvasRuntime`].
    #[cfg(hydrolysis_canvas)]
    Canvas(Box<CanvasNode<E>>),
    /// A `ShaderPaintView` leaf owning its concrete [`ShaderPaintRuntime`].
    #[cfg(hydrolysis_shader_paint)]
    ShaderPaint(Box<ShaderPaintNode<E>>),
    /// An embedded `GpuView` leaf owning its `GpuContentRuntime`
    /// directly (no cursor-bound slot), composited through an `Rc`-carrying layer.
    #[cfg(hydrolysis_gpu)]
    GpuContent(Box<GpuContentNode<E>>),
    /// An `ExternalFrameView` leaf owning its `ExternalFrameRuntime`,
    /// composited through a keyed engine layer that presents the frames its
    /// source publishes.
    #[cfg(hydrolysis_gpu)]
    ExternalFrame(Box<ExternalFrameNode<E>>),
    /// A `FilteredView` wrapper owning its `FilteredRuntime` (the engine
    /// `Filter`) and recursing into its child node — the child mounts inside
    /// the filtered group so the filter covers the whole subtree.
    #[cfg(waterui_feature = "effects")]
    Filtered(Box<FilteredNode<E>>),
    /// A reactive `Dynamic` host: holds the live `Dynamic` and rebuilds only its
    /// own child subtree when the content changes (incremental patch + relayout).
    /// This is the structural seam that keeps a content swap from resetting the
    /// scene and re-dispatching the whole window, which is visible as a flicker.
    /// Layout-transparent around its child.
    Dynamic(Box<DynamicHostNode<E>>),
    /// A transparent metadata wrapper that applies a visual/interaction effect
    /// every flush and *recurses into* its child node (instead of capturing the
    /// subtree once). This is what keeps reactive descendants inside `.clip()` /
    /// `.border()` / `.shadow()` / `.cursor()` / `.draggable()` / drop-destination
    /// / context-menu live: they reach their own dedicated nodes and keep updating.
    /// Layout-transparent (the effect is pure setup + render child).
    Wrapper(Box<WrapperNode<E>>),
    /// The fill occupying a [`BackgroundLayout`]'s background slot (§7.1):
    /// wraps the slot's paint fill — a `Color` or the gradient leaf, inside
    /// any layout-transparent wrappers — and carries the paint extension
    /// layout records and flush applies. Layout-transparent: it is a paint
    /// marker, not a frame.
    Fill(Box<FillNode<E>>),
    /// A native widget leaf (button, toggle, slider, picker, text field, …) rendered
    /// by its widget behavior **every flush** from a retained,
    /// signal-holding config — never baked. Its `builder` reconstructs the leaf view
    /// (actions retained as `Rc`, label/value signals kept) and the flush re-dispatches
    /// it, so the handler re-reads its live signals and reactive content (a `text!`
    /// label, a bound value) stays live. Re-dispatching a *leaf* is cheap: no body
    /// expansion and no structural rebuild, so the leaf never has to be captured
    /// and replayed to stay affordable.
    Widget(WidgetNode<E>),
}

impl<E: crate::text::TextEngine> RenderNode<E> {
    /// The node's mount core: its cell (marks, parent link), placement
    /// mirror and signal-guard stores. Every node owns one for its whole
    /// lifetime — layer-owning or pass-through alike — so a mark or a
    /// structural edit always has a live owner to attach to.
    pub(crate) fn core(&self) -> &NodeCore<E> {
        match self {
            Self::Color(node) => &node.core,
            Self::Text(node) => &node.core,
            Self::Container(node) => &node.core,
            Self::Opacity(node) => &node.core,
            Self::Scale(node) => &node.core,
            Self::Rotation(node) => &node.core,
            Self::Offset(node) => &node.core,
            Self::Retain(node) => &node.core,
            Self::Env(node) => &node.core,
            Self::Scroll(node) => &node.core,
            Self::Collection(node) => &node.core,
            Self::LazyStack(node) => &node.core,
            #[cfg(hydrolysis_canvas)]
            Self::Canvas(node) => &node.core,
            #[cfg(hydrolysis_shader_paint)]
            Self::ShaderPaint(node) => &node.core,
            #[cfg(hydrolysis_gpu)]
            Self::GpuContent(node) => &node.core,
            #[cfg(hydrolysis_gpu)]
            Self::ExternalFrame(node) => &node.core,
            #[cfg(waterui_feature = "effects")]
            Self::Filtered(node) => &node.core,
            Self::Dynamic(node) => &node.core,
            Self::Wrapper(node) => &node.core,
            Self::Fill(node) => &node.core,
            Self::Widget(node) => &node.core,
        }
    }

    /// Whether this subtree contains a [`WrapperEffect::PopupMenuSurface`]
    /// node that owns drawing its morphing menu panel and content reveal.
    #[cfg(feature = "menu")]
    pub(crate) fn has_popup_menu_surface(&self) -> bool {
        match self {
            Self::Wrapper(wrapper) => {
                matches!(wrapper.effect, WrapperEffect::PopupMenuSurface(_))
                    || wrapper.child.has_popup_menu_surface()
            }
            Self::Env(env) => env.child.has_popup_menu_surface(),
            Self::Retain(retain) => retain.child.has_popup_menu_surface(),
            Self::Container(container) => {
                container.children.iter().any(Self::has_popup_menu_surface)
            }
            _ => false,
        }
    }

    /// Whether this subtree contains an `ExternalFrame` or `GpuContent` leaf
    /// whose engine output or producer has not been mounted yet.
    #[cfg(hydrolysis_gpu_painter)]
    pub(crate) fn has_unmounted_gpu_leaves(&self) -> bool {
        match self {
            Self::ExternalFrame(node) => node.runtime.borrow().receiver.is_none(),
            Self::GpuContent(node) => node.runtime.borrow().producer.is_none(),
            _ => {
                let mut found = false;
                self.for_each_child(&mut |_, child| {
                    if !found && child.has_unmounted_gpu_leaves() {
                        found = true;
                    }
                });
                found
            }
        }
    }

    /// Visits this node's direct structural children in paint order: the
    /// subview nodes it owns inside the render tree (not widget-owned
    /// `RetainedSubview`s, which attach to their owner's cell at
    /// `ensure_built`). `f` receives `(attach_parent, child)` — the core the
    /// child's cell parents to: `self`'s own core for ordinary children, a
    /// [`CollectionEntry`]'s core for an entry's node.
    fn for_each_child(&self, f: &mut impl FnMut(&NodeCore<E>, &Self)) {
        let own = self.core();
        match self {
            Self::Color(_) | Self::Text(_) | Self::Widget(_) => {}
            #[cfg(hydrolysis_canvas)]
            Self::Canvas(_) => {}
            #[cfg(hydrolysis_shader_paint)]
            Self::ShaderPaint(_) => {}
            #[cfg(hydrolysis_gpu)]
            Self::GpuContent(_) | Self::ExternalFrame(_) => {}
            Self::Container(node) => {
                for child in &node.children {
                    f(own, child);
                }
            }
            Self::Collection(node) => {
                for entry in &node.entries {
                    f(&entry.core, &entry.node);
                }
            }
            Self::LazyStack(node) => {
                // Visit materialized items in collection index order — the
                // cache's map order is arbitrary and would scramble both
                // attach order and the test-time `collect_cells` sequence.
                let snapshot = node.snapshot.borrow().clone();
                let cache = node.item_cache.borrow();
                for index in snapshot.range() {
                    let Some(id) = snapshot.get_id(index) else {
                        continue;
                    };
                    if let Some(child) = cache.get(&id).and_then(|subview| subview.node()) {
                        f(own, child);
                    }
                }
            }
            Self::Opacity(node) => f(own, &node.child),
            Self::Scale(node) => f(own, &node.child),
            Self::Rotation(node) => f(own, &node.child),
            Self::Offset(node) => f(own, &node.child),
            Self::Retain(node) => f(own, &node.child),
            Self::Env(node) => f(own, &node.child),
            Self::Scroll(node) => f(own, &node.child),
            #[cfg(waterui_feature = "effects")]
            Self::Filtered(node) => f(own, &node.child),
            Self::Dynamic(node) => {
                let child = node.child.borrow();
                f(own, &child);
            }
            Self::Wrapper(node) => {
                f(own, &node.child);
                if let WrapperEffect::Mask(mask) = &node.effect {
                    f(own, &mask.mask);
                }
            }
            Self::Fill(node) => f(own, &node.child),
        }
    }

    /// Re-roots the cell parent links of a freshly built subtree: every
    /// descendant cell points at its structural attach parent's cell.
    /// Called on a `RenderNode::build` product at the moment it lands in
    /// the tree; the node's own parent is set by its caller.
    pub(crate) fn attach_subtree(&self) {
        self.for_each_child(&mut |parent, child| {
            child.core().cell.set_parent(&parent.cell);
            child.attach_subtree();
        });
    }

    /// Unmounts the subtree's engine layers (§F): drops every
    /// `NodeLayers` below this node and sets `PAINT|COMMIT` on each cell,
    /// keeping the nodes and their retained state. Decision 3 runs it for
    /// content leaving the screen, and the engine-window replacement runs
    /// it on the whole tree before the remount. The cell walk below
    /// reaches widget-attached `RetainedSubview` roots too — navigation
    /// pages, lazy items and overlay content — so nothing keeps a stale
    /// mount.
    #[cfg_attr(hydrolysis_hwui, expect(dead_code))]
    pub(crate) fn unmount(&self) {
        self.core().cell.unmount_subtree();
    }

    /// Pre-order collection of every node's cell in the subtree, in tree
    /// order (a collection entry's own cell precedes its node). Holding the
    /// `Rc`s keeps retired addresses un-reused across a comparison.
    /// Test-only: the acceptance probes compare the whole sequence across
    /// an update (unchanged nodes keep their position and cell).
    #[cfg(test)]
    pub(crate) fn collect_cells(&self, out: &mut Vec<Rc<NodeCell<E>>>) {
        out.push(Rc::clone(&self.core().cell));
        self.for_each_child(&mut |parent, child| {
            if !Rc::ptr_eq(&parent.cell, &self.core().cell) {
                out.push(Rc::clone(&parent.cell));
            }
            child.collect_cells(out);
        });
    }

    /// The retained identity marking where this node's view begins, looked
    /// through the transparent single-child wrappers (env scopes, animation
    /// layers, retained guards, dynamic hosts) to the first node that carries
    /// one. Input ancestry reads it to tell a gesture registered inside the
    /// view from one attached to the view itself; leaves with no children and
    /// no identity have no descendants to tell apart, so they report none.
    pub(crate) fn accessibility_identity(&self) -> Option<Rc<()>> {
        match self {
            Self::Wrapper(node) => Some(node.accessibility_identity.clone()),
            Self::Widget(node) => Some(node.accessibility_identity.clone()),
            Self::Text(node) => Some(node.accessibility_identity.clone()),
            Self::Container(node) => Some(node.accessibility_identity.clone()),
            Self::Scroll(node) => Some(node.accessibility_identity.clone()),
            #[cfg(hydrolysis_canvas)]
            Self::Canvas(node) => Some(node.accessibility_identity.clone()),
            #[cfg(hydrolysis_shader_paint)]
            Self::ShaderPaint(node) => Some(node.accessibility_identity.clone()),
            #[cfg(hydrolysis_gpu)]
            Self::GpuContent(node) => Some(node.accessibility_identity.clone()),
            #[cfg(hydrolysis_gpu)]
            Self::ExternalFrame(node) => Some(node.accessibility_identity.clone()),
            Self::Collection(node) => Some(node.accessibility_identity.clone()),
            Self::LazyStack(node) => Some(node.accessibility_identity.clone()),
            Self::Retain(node) => node.child.accessibility_identity(),
            Self::Env(node) => node.child.accessibility_identity(),
            Self::Opacity(node) => node.child.accessibility_identity(),
            Self::Scale(node) => node.child.accessibility_identity(),
            Self::Rotation(node) => node.child.accessibility_identity(),
            Self::Offset(node) => node.child.accessibility_identity(),
            #[cfg(waterui_feature = "effects")]
            Self::Filtered(node) => node.child.accessibility_identity(),
            Self::Dynamic(node) => node.child.borrow().accessibility_identity(),
            Self::Fill(node) => node.child.accessibility_identity(),
            Self::Color(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn has_lazy_stack(&self) -> bool {
        match self {
            Self::LazyStack(_) => true,
            Self::Scroll(node) => node.child.has_lazy_stack(),
            Self::Env(node) => node.child.has_lazy_stack(),
            Self::Container(node) => node.children.iter().any(Self::has_lazy_stack),
            Self::Retain(node) => node.child.has_lazy_stack(),
            Self::Wrapper(node) => node.child.has_lazy_stack(),
            Self::Fill(node) => node.child.has_lazy_stack(),
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn has_collection(&self) -> bool {
        match self {
            Self::Collection(_) => true,
            Self::Scroll(node) => node.child.has_collection(),
            Self::Env(node) => node.child.has_collection(),
            Self::Container(node) => node.children.iter().any(Self::has_collection),
            Self::Retain(node) => node.child.has_collection(),
            Self::Wrapper(node) => node.child.has_collection(),
            Self::Fill(node) => node.child.has_collection(),
            _ => false,
        }
    }
}
