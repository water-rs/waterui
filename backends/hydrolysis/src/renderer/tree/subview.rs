//! [`NodeSubView`]: the [`SubView`] adapter that lets a real [`Layout`]
//! measure retained child [`RenderNode`]s on demand, with the resolved-text
//! shaping fast path.

// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::theme::WidgetTheme;
use core::num::NonZeroUsize;
use core::sync::atomic::{AtomicBool, Ordering};
use std::rc::Rc;
use waterui_core::layout::{LayoutError, ResolvedExtent};

/// A [`SubView`] adapter that measures a child [`RenderNode`] **on demand** at
/// whatever proposal the real [`Layout`] passes. A fixed pre-measured size is wrong: layouts re-probe children
/// at refined proposals (e.g. `GridLayout` asks each cell its height at the column
/// width; a `FrameLayout` with no height constraint would otherwise fill the whole
/// proposed height), so the adapter must forward the live proposal.
///
/// A text-leaf subtree is resolved at construction (reading
/// its signals and theme) into a shaping input, and `measure` then shapes it
/// through the content-keyed `TextService` directly. Every other node
/// measures by recursing through the renderer's `HydroState`, shared across one
/// container level's children through a `RefCell`.
pub(super) struct NodeSubView<'a, E: crate::text::TextEngine> {
    node: MainThreadBound<&'a RenderNode<E>>,
    state: MainThreadBound<&'a RefCell<&'a mut HydroState<E>>>,
    env: MainThreadBound<Environment>,
    /// The widget theme widget leaves measure against, forwarded by
    /// `measure` to [`RenderNode::measure`]. Main-thread only, like `state`.
    theme: MainThreadBound<Rc<dyn WidgetTheme>>,
    stretch: StretchAxis,
    priority: i32,
    /// Whether this child draws nothing — the §4.4 membership answer.
    is_empty: bool,
    /// Per-proposal memo for this layout pass (containers probe children with
    /// repeated proposals). Only the recursion path caches here; the text path
    /// memoizes in the content-keyed `TextService` instead.
    measure_cache: MainThreadBound<RefCell<Vec<(ProposalSize, ViewDimensions)>>>,
    /// Present when this child is a resolved text-leaf subtree, letting `measure`
    /// shape it directly instead of recursing.
    resolved_text: Option<ResolvedNodeTextMeasure<E>>,
    /// Whether any answer this child gave carried an explicit alignment guide:
    /// the container measuring it then exports the guides its placement
    /// forms. Atomic because the resolved-text path answers on any thread.
    answered_guides: AtomicBool,
}

/// A text-leaf node resolved on the main thread, ready to be shaped on any thread.
struct ResolvedNodeTextMeasure<E: crate::text::TextEngine> {
    input: ResolvedTextLayoutInput,
    service: std::sync::Arc<TextService<E>>,
    /// Maximum laid-out lines, from the leaf's `TextConfig::line_limit`.
    max_lines: Option<usize>,
}

/// Resolve a node that measures as a pure text leaf into a `Send` shaping input,
/// or `None` for anything else (which then measures on the main thread). Mirrors
/// the layout-transparent delegation arms of [`RenderNode::measure`] so the
/// worker-thread fast path and the main-thread recursion agree on which
/// environment scopes the text.
fn try_resolve_node_text_leaf<E: crate::text::TextEngine>(
    node: &RenderNode<E>,
    env: &Environment,
    state: &RefCell<&mut HydroState<E>>,
) -> Option<(ResolvedTextLayoutInput, Option<usize>)> {
    match node {
        RenderNode::Text(text) => {
            let mut state = state.borrow_mut();
            let line_limit = state
                .measure_signal(&text.line_limit)
                .map(NonZeroUsize::get);
            let content = state.measure_signal(&text.content);
            let alignment = state.measure_signal(&text.alignment);
            Some((
                resolve_text_layout_input_with(&mut **state, &content, alignment, env),
                line_limit,
            ))
        }
        RenderNode::Opacity(node) => try_resolve_node_text_leaf(&node.child, env, state),
        RenderNode::Scale(node) => try_resolve_node_text_leaf(&node.child, env, state),
        RenderNode::Rotation(node) => try_resolve_node_text_leaf(&node.child, env, state),
        RenderNode::Offset(node) => try_resolve_node_text_leaf(&node.child, env, state),
        RenderNode::Retain(node) => try_resolve_node_text_leaf(&node.child, env, state),
        RenderNode::Dynamic(node) => try_resolve_node_text_leaf(&node.child.borrow(), env, state),
        RenderNode::Env(node) => try_resolve_node_text_leaf(&node.child, &node.env, state),
        RenderNode::Wrapper(node) => try_resolve_node_text_leaf(&node.child, &node.env, state),
        _ => None,
    }
}

impl<'a, E: crate::text::TextEngine> NodeSubView<'a, E> {
    pub(super) fn new(
        node: &'a RenderNode<E>,
        state: &'a RefCell<&'a mut HydroState<E>>,
        env: &'a Environment,
        theme: &'a Rc<dyn WidgetTheme>,
    ) -> Self {
        let resolved_text =
            try_resolve_node_text_leaf(node, env, state).map(|(input, max_lines)| {
                ResolvedNodeTextMeasure {
                    input,
                    service: std::sync::Arc::clone(state.borrow_mut().measuring_text()),
                    max_lines,
                }
            });
        Self {
            stretch: node.stretch(),
            priority: node.priority(),
            is_empty: node.is_empty(),
            node: MainThreadBound::new(node),
            state: MainThreadBound::new(state),
            env: MainThreadBound::new(env.clone()),
            theme: MainThreadBound::new(Rc::clone(theme)),
            measure_cache: MainThreadBound::new(RefCell::new(Vec::new())),
            resolved_text,
            answered_guides: AtomicBool::new(false),
        }
    }

    /// Whether any answer this child gave carried an explicit alignment
    /// guide.
    pub(super) fn answered_guides(&self) -> bool {
        self.answered_guides.load(Ordering::Relaxed)
    }

    /// Records whether `dimensions` carries an explicit alignment guide.
    fn note_guides(&self, dimensions: &ViewDimensions) {
        if dimensions.explicit_horizontal_guides().next().is_some()
            || dimensions.explicit_vertical_guides().next().is_some()
        {
            self.answered_guides.store(true, Ordering::Relaxed);
        }
    }

    /// Apply this child's stretch axis to a measured size against the proposal.
    const fn apply_stretch(
        &self,
        mut dimensions: ViewDimensions,
        proposal: ProposalSize,
    ) -> ViewDimensions {
        if self.stretch.stretches_horizontal()
            && let Some(width) = proposal.width
        {
            dimensions.size.width = dimensions.size.width.max(width);
        }
        if self.stretch.stretches_vertical()
            && let Some(height) = proposal.height
        {
            dimensions.size.height = dimensions.size.height.max(height);
        }
        dimensions
    }
}

impl<E: crate::text::TextEngine> SubView for NodeSubView<'_, E> {
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        // Worker-safe path: shaping a resolved text leaf touches no
        // `MainThreadBound` state, so it may run on any thread.
        if let Some(resolved) = &self.resolved_text {
            let layout =
                resolved
                    .service
                    .shape_limited(&resolved.input, proposal.width, resolved.max_lines);
            let dimensions = resolved.service.dimensions(&layout, resolved.max_lines);
            self.note_guides(&dimensions);
            return self.apply_stretch(dimensions, proposal);
        }
        if let Some((_, dimensions)) = self
            .measure_cache
            .borrow()
            .iter()
            .find(|(cached, _)| *cached == proposal)
        {
            return dimensions.clone();
        }
        let dimensions = {
            let mut state = self.state.borrow_mut();
            self.node
                .measure(&mut state, &self.env, &self.theme, proposal)
        };
        let dimensions = self.apply_stretch(dimensions, proposal);
        self.note_guides(&dimensions);
        self.measure_cache
            .borrow_mut()
            .push((proposal, dimensions.clone()));
        dimensions
    }
    /// Dispatches through [`RenderNode::resolve_extent`], so containers answer
    /// their layout's rule over their retained children and wrappers forward.
    /// A leaf (and a resolved text subtree, which must stay worker-safe)
    /// answers its stretch-applied [`Self::measure`] centred in `bounds`.
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        if self.resolved_text.is_none() {
            let resolved = {
                let mut state = self.state.borrow_mut();
                self.node
                    .resolve_extent(&mut state, &self.env, &self.theme, bounds, proposal)?
            };
            if let Some(resolved) = resolved {
                return Ok(resolved);
            }
        }
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }
    fn stretch_axis(&self) -> StretchAxis {
        self.stretch
    }
    fn priority(&self) -> i32 {
        self.priority
    }
    fn is_empty(&self) -> bool {
        self.is_empty
    }
}
