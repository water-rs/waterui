//! View wrapper that lets arbitrary [`Layout`] implementations
//! participate in the `WaterUI` view tree.

use core::any::Any;
use core::fmt;
use fmt::Debug;

use alloc::{boxed::Box, vec::Vec};
use nami::{Computed, Signal};
use waterui_core::{
    AnyView, Environment, Native, NativeView, View,
    backend::{Backend, ChildSlot, MapSlots},
    layout::{
        HorizontalAlignment, LayoutDirection, LayoutError, LayoutInvalidationCallback,
        PlacedSubview, PlacementInput, Point, ProposalSize, Rect, ResolvedExtent, Size, SubView,
        SubviewPlacement, VerticalAlignment, ViewDimensions, with_memoized_children,
    },
    view::ViewSequence,
    views::{AnyViews, Views},
};

use crate::grid::lazy_grid_config;
use crate::scroll::{Axis as ScrollAxis, ScrollCollectionId, ScrollItemBinder};
use crate::stack::{LazyStackAxis, lazy_stack_axis};
use crate::{Layout, StretchAxis, layout_direction};

struct DirectionalLayout {
    inner: Box<dyn Layout>,
    direction: Computed<LayoutDirection>,
}

impl DirectionalLayout {
    fn new(inner: Box<dyn Layout>, direction: Computed<LayoutDirection>) -> Self {
        Self { inner, direction }
    }

    fn mirror(&self, bounds: Rect, frame: Rect) -> Rect {
        if self.direction.snapshot().is_right_to_left() {
            mirror_rect(bounds, frame)
        } else {
            frame
        }
    }
}

/// `frame` reflected about the vertical centre line of `bounds`. Its own
/// inverse.
#[must_use]
pub fn mirror_rect(bounds: Rect, frame: Rect) -> Rect {
    Rect::new(
        Point::new(bounds.min_x() + bounds.max_x() - frame.max_x(), frame.y()),
        *frame.size(),
    )
}

/// A child seen from inside a mirrored layout: the inner layout computes in
/// logical (left-to-right) coordinates, while the child answers its response
/// query in physical ones. Bounds go out mirrored and the response comes back
/// mirrored, both about the container's bounds, so a response the child
/// already resolved physically is not mirrored a second time.
struct MirroredChild<'a> {
    inner: &'a dyn SubView,
    container: Rect,
}

impl SubView for MirroredChild<'_> {
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.inner.measure(proposal)
    }

    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        let physical = self
            .inner
            .resolve_extent(mirror_rect(self.container, bounds), proposal)?;
        Ok(ResolvedExtent {
            answer: physical.answer,
            rect: mirror_rect(self.container, physical.rect),
        })
    }

    fn stretch_axis(&self) -> StretchAxis {
        self.inner.stretch_axis()
    }

    fn priority(&self) -> i32 {
        self.inner.priority()
    }

    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

/// `layout`'s response under `direction`.
///
/// The layout's own logical rule, mirrored about the bounds for right-to-left,
/// with each child's physical response seen through a mirroring adapter so it
/// is not mirrored twice.
///
/// This is [`Layout::resolve_extent`] for a layout a container wraps for its
/// direction. A lazy container, whose answer comes from its own measurement
/// state, calls it with no children and checks the result with
/// [`ResolvedExtent::checked`].
///
/// # Errors
///
/// Whatever `layout`'s rule reports.
pub fn directional_response(
    layout: &dyn Layout,
    direction: LayoutDirection,
    input: PlacementInput,
    children: &[&dyn SubView],
) -> Result<Rect, LayoutError> {
    if !direction.is_right_to_left() {
        return layout.resolve_extent(input, children);
    }
    let mirrored: Vec<MirroredChild<'_>> = children
        .iter()
        .map(|&inner| MirroredChild {
            inner,
            container: input.bounds,
        })
        .collect();
    let mirrored: Vec<&dyn SubView> = mirrored.iter().map(|child| child as &dyn SubView).collect();
    Ok(mirror_rect(
        input.bounds,
        layout.resolve_extent(input, &mirrored)?,
    ))
}

/// The response of a [`FixedContainer`]'s `layout` as its `body` places it —
/// wrapped for `direction` — for a backend that drives the container without
/// running `body`.
///
/// # Errors
///
/// As [`waterui_core::layout::resolve_layout_extent`].
pub fn resolve_directional_extent(
    layout: &dyn Layout,
    direction: LayoutDirection,
    bounds: Rect,
    proposal: ProposalSize,
    children: &[&dyn SubView],
) -> Result<ResolvedExtent, LayoutError> {
    with_memoized_children(children, |children| {
        let input = PlacementInput {
            bounds,
            proposal,
            answer: layout.size_that_fits(proposal, children),
        };
        let rect = directional_response(layout, direction, input, children)?;
        ResolvedExtent::checked(input, rect)
    })
}

impl Debug for DirectionalLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectionalLayout")
            .field("inner", &self.inner)
            .field("direction", &self.direction.snapshot())
            .finish()
    }
}

impl Layout for DirectionalLayout {
    fn size_that_fits(&self, proposal: ProposalSize, children: &[&dyn SubView]) -> Size {
        self.inner.size_that_fits(proposal, children)
    }

    fn place(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
        children: &[&dyn SubView],
    ) -> Vec<SubviewPlacement> {
        self.inner
            .place(bounds, proposal, children)
            .into_iter()
            .map(|placement| {
                SubviewPlacement::new(self.mirror(bounds, placement.frame), placement.proposal)
            })
            .collect()
    }

    fn resolve_extent(
        &self,
        input: PlacementInput,
        children: &[&dyn SubView],
    ) -> Result<Rect, LayoutError> {
        directional_response(&*self.inner, self.direction.snapshot(), input, children)
    }

    /// A guide is a position inside a real frame: the placed children already
    /// carry their physical (mirrored) frames, so the inner layout resolves
    /// every guide against the frames it actually produced. Unmirroring the
    /// frames and mirroring the answer back is only equivalent for guides at
    /// the frame's midpoint.
    fn explicit_horizontal(
        &self,
        alignment: HorizontalAlignment,
        bounds: Rect,
        children: &[PlacedSubview<'_>],
    ) -> Option<f32> {
        self.inner.explicit_horizontal(alignment, bounds, children)
    }

    fn explicit_vertical(
        &self,
        alignment: VerticalAlignment,
        bounds: Rect,
        children: &[PlacedSubview<'_>],
    ) -> Option<f32> {
        self.inner.explicit_vertical(alignment, bounds, children)
    }

    fn explicit_horizontal_alignments(&self) -> Vec<HorizontalAlignment> {
        self.inner.explicit_horizontal_alignments()
    }

    fn explicit_vertical_alignments(&self) -> Vec<VerticalAlignment> {
        self.inner.explicit_vertical_alignments()
    }

    fn stretch_axis(&self, children: &[StretchAxis]) -> StretchAxis {
        self.inner.stretch_axis(children)
    }

    fn watch_invalidation(
        &self,
        invalidate: LayoutInvalidationCallback,
    ) -> Vec<nami::watcher::BoxWatcherGuard> {
        let mut guards = self.inner.watch_invalidation(invalidate.clone());
        guards.push(self.direction.watch(move |_| invalidate()));
        guards
    }
}

/// A view wrapper that executes an arbitrary [`Layout`]
/// implementation.
///
/// Authored over a [`ViewSequence`] `S`, the container reaches a backend as
/// `FixedContainer<Vec<C>>`, each child in the backend's child slot `C`.
pub struct FixedContainer<S> {
    layout: Box<dyn Layout>,
    contents: S,
}

impl<S: Debug> Debug for FixedContainer<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Container")
            .field("layout", &"Box<dyn Layout>")
            .field("contents", &self.contents)
            .finish()
    }
}

impl<S> FixedContainer<S> {
    /// Wraps the supplied layout object and sequence of child views into a
    /// container view.
    pub fn new(layout: impl Layout + 'static, contents: S) -> Self {
        Self {
            layout: Box::new(layout),
            contents,
        }
    }

    /// Returns the boxed layout object together with the children.
    #[must_use]
    pub fn into_inner(self) -> (Box<dyn Layout>, S) {
        (self.layout, self.contents)
    }

    /// Creates a fixed container from pre-built layout and children parts.
    #[must_use]
    pub fn from_parts(layout: Box<dyn Layout>, contents: S) -> Self {
        Self { layout, contents }
    }

    /// Returns borrowed access to the boxed layout and the children.
    #[must_use = "this borrows the container's parts without consuming it"]
    pub fn as_parts(&self) -> (&dyn Layout, &S) {
        (self.layout.as_ref(), &self.contents)
    }

    /// The layout in the layout direction `env` declares.
    fn directional(self, env: &waterui_core::Environment) -> Self {
        Self {
            layout: Box::new(DirectionalLayout::new(self.layout, layout_direction(env))),
            contents: self.contents,
        }
    }

    /// The child the §7.1 fill rule extends as a background: `Some(0)` when
    /// this container lays out a [`BackgroundLayout`](crate::BackgroundLayout),
    /// before or after `body` applies the layout direction.
    #[must_use]
    pub fn background_slot(&self) -> Option<usize> {
        let layout: &dyn Any = self.layout.as_ref();
        let layout: &dyn Any = layout
            .downcast_ref::<DirectionalLayout>()
            .map_or(layout, |directional| directional.inner.as_ref());
        layout.is::<crate::BackgroundLayout>().then_some(0)
    }
}

/// A container's axis is its layout's answer over its realized children,
/// so backends answer it from the realized node.
impl<C: 'static> NativeView for FixedContainer<Vec<C>> {}

impl<S: ViewSequence> View for FixedContainer<S> {
    /// The erased form, for code that expands views by hand.
    fn body(self, env: &waterui_core::Environment) -> impl View {
        let Self { layout, contents } = self;
        Native::new(
            FixedContainer::<Vec<AnyView>>::from_parts(layout, contents.into_slots())
                .directional(env),
        )
    }

    /// Reaches the backend with each child in the backend's child slot.
    fn dispatch<B: Backend>(
        self,
        backend: &mut B,
        env: &waterui_core::Environment,
        cx: B::Ctx,
    ) -> B::Output {
        let Self { layout, contents } = self;
        backend.native(
            FixedContainer::<Vec<B::Slot>>::from_parts(layout, contents.into_slots())
                .directional(env),
            env,
            cx,
        )
    }
}

type ScrollBindFn = Box<dyn FnOnce(&Environment) -> Option<ScrollCollectionId>>;

/// A view wrapper that executes an arbitrary [`Layout`] implementation
/// with reconstructable views, which can support lazy layouting.
///
/// Unlike [`FixedContainer`], this container stores views as an [`AnyViews`]
/// collection, allowing backends to reconstruct views on-demand for efficient
/// rendering of large lists. The collection keeps its item view type `V`,
/// and a backend receives each item in its own child slot.
pub struct LazyContainer<V> {
    layout: Box<dyn Layout>,
    contents: AnyViews<V>,
    direction: Computed<LayoutDirection>,
    virtualize_axes: Option<ScrollAxis>,
    bind_scroll: Option<ScrollBindFn>,
    scroll_collection: Option<ScrollCollectionId>,
}

impl<V> fmt::Debug for LazyContainer<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LazyContainer")
            .field("layout", &self.layout)
            .field("contents", &self.contents)
            .field("direction", &self.direction)
            .field("virtualize_axes", &self.virtualize_axes)
            .field("scroll_collection", &self.scroll_collection)
            .finish_non_exhaustive()
    }
}

impl<V: View> LazyContainer<V> {
    /// Wraps the supplied layout object and views into a lazy container view.
    pub fn new<C>(layout: impl Layout + 'static, contents: C) -> Self
    where
        C: Views<View = V> + 'static,
    {
        let layout: Box<dyn Layout> = Box::new(layout);
        let virtualize_axes = lazy_stack_axis(layout.as_ref())
            .map(|axis| match axis {
                LazyStackAxis::Vertical { .. } => ScrollAxis::Vertical,
                LazyStackAxis::Horizontal { .. } => ScrollAxis::Horizontal,
            })
            .or_else(|| lazy_grid_config(layout.as_ref()).map(|_| ScrollAxis::Vertical));
        let (contents, mapping) = AnyViews::new_with_ids(contents);
        let bind_scroll: ScrollBindFn = Box::new(move |env: &Environment| {
            env.get::<ScrollItemBinder<C::Id>>()
                .map(|binder| binder.bind(mapping))
        });
        Self {
            layout,
            contents,
            direction: Computed::constant(LayoutDirection::default()),
            virtualize_axes,
            bind_scroll: Some(bind_scroll),
            scroll_collection: None,
        }
    }

    /// Sets the axes along which this container may virtualize its children.
    ///
    /// `None` forces eager materialization of all items; `Some(axis)` allows
    /// backends to virtualize along the matching stack or grid axis.
    #[must_use]
    pub const fn virtualize(mut self, axes: Option<ScrollAxis>) -> Self {
        self.virtualize_axes = axes;
        self
    }

    /// The same container under `env`'s layout direction, each item in the
    /// child slot `S`.
    fn resolved<S: ChildSlot>(self, env: &Environment) -> LazyContainer<S> {
        let scroll_collection = self
            .bind_scroll
            .and_then(|bind| bind(env))
            .or(self.scroll_collection);
        // Keep the concrete stack layout visible to backends: lazy-stack
        // virtualization identifies its axis from that type. Direction is a
        // separate signal so placement can mirror without materializing items.
        LazyContainer {
            layout: self.layout,
            #[cfg(feature = "erased-dispatch")]
            contents: self
                .contents
                .map_views(|view| S::from_view(AnyView::new(view))),
            #[cfg(not(feature = "erased-dispatch"))]
            contents: self.contents.map_views(S::from_view),
            direction: layout_direction(env),
            virtualize_axes: self.virtualize_axes,
            bind_scroll: None,
            scroll_collection,
        }
    }
}

impl<V> LazyContainer<V> {
    /// Returns the boxed layout object together with the collected child views.
    #[must_use]
    pub fn into_inner(self) -> (Box<dyn Layout>, AnyViews<V>) {
        (self.layout, self.contents)
    }

    /// Returns borrowed access to the boxed layout and lazy child collection.
    #[must_use]
    pub fn as_parts(&self) -> (&dyn Layout, &AnyViews<V>) {
        (self.layout.as_ref(), &self.contents)
    }

    /// Returns the resolved logical layout direction for lazy placement.
    #[must_use]
    pub fn direction(&self) -> Computed<LayoutDirection> {
        self.direction.clone()
    }

    /// Returns the virtualization axes configured for this container (`None` = eager).
    #[must_use]
    pub const fn virtualize_axes(&self) -> Option<ScrollAxis> {
        self.virtualize_axes
    }

    /// Returns the scroll-collection identity binding this container to an
    /// enclosing identity-controlled [`ScrollView`](crate::scroll::ScrollView),
    /// if one matched its item identity type.
    #[must_use]
    pub const fn scroll_collection(&self) -> Option<ScrollCollectionId> {
        self.scroll_collection
    }

    /// A lazy container cannot enumerate its children without materializing the
    /// collection, which is the one thing it exists to avoid, so its layout
    /// answers with no children. Every layout that virtualizes — the two stacks
    /// and vertical grids — is measured from its own sampled state.
    const fn child_stretch_axes() -> &'static [StretchAxis] {
        &[]
    }
}

impl<S: 'static> NativeView for LazyContainer<S> {
    fn stretch_axis(&self) -> StretchAxis {
        self.layout.stretch_axis(Self::child_stretch_axes())
    }
}

impl<V: View> View for LazyContainer<V> {
    /// The erased form, for code that expands views by hand.
    fn body(self, env: &Environment) -> impl View {
        Native::new(self.resolved::<AnyView>(env))
    }

    /// Reaches the backend with each item in the backend's child slot.
    fn dispatch<B: Backend>(self, backend: &mut B, env: &Environment, cx: B::Ctx) -> B::Output {
        backend.native(self.resolved::<B::Slot>(env), env, cx)
    }
}

impl<C> MapSlots<C> for FixedContainer<Vec<C>> {
    type With<T: 'static> = FixedContainer<Vec<T>>;

    fn map_slots<T: 'static>(self, f: impl Fn(C) -> T + Clone + 'static) -> FixedContainer<Vec<T>> {
        let Self { layout, contents } = self;
        FixedContainer::from_parts(layout, contents.into_iter().map(f).collect())
    }
}

impl<C: 'static> MapSlots<C> for LazyContainer<C> {
    type With<T: 'static> = LazyContainer<T>;

    fn map_slots<T: 'static>(self, f: impl Fn(C) -> T + Clone + 'static) -> LazyContainer<T> {
        LazyContainer {
            layout: self.layout,
            contents: self.contents.map_views(f),
            direction: self.direction,
            virtualize_axes: self.virtualize_axes,
            bind_scroll: self.bind_scroll,
            scroll_collection: self.scroll_collection,
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::UnitPoint;
    use crate::ViewDimensions;
    use waterui_core::layout::Point;

    #[derive(Debug)]
    struct OffsetLayout;

    impl Layout for OffsetLayout {
        fn resolve_extent(
            &self,
            input: PlacementInput,
            _children: &[&dyn SubView],
        ) -> Result<Rect, LayoutError> {
            Ok(input.bounds.align(input.extent()?, UnitPoint::TOP_LEADING))
        }

        fn size_that_fits(&self, _proposal: ProposalSize, _children: &[&dyn SubView]) -> Size {
            Size::new(100.0, 40.0)
        }

        fn place(
            &self,
            _bounds: Rect,
            proposal: ProposalSize,
            _children: &[&dyn SubView],
        ) -> Vec<SubviewPlacement> {
            vec![SubviewPlacement::new(
                Rect::new(Point::new(10.0, 4.0), Size::new(20.0, 12.0)),
                proposal,
            )]
        }
    }

    #[test]
    fn the_background_slot_survives_the_direction_wrap() {
        let background = FixedContainer::new(crate::BackgroundLayout, ((), ()));
        assert_eq!(background.background_slot(), Some(0));
        let body = AnyView::new(background.body(&waterui_core::Environment::new()));
        let native = body
            .downcast::<Native<FixedContainer<Vec<AnyView>>>>()
            .expect("FixedContainer::body produces Native<FixedContainer<Vec<AnyView>>>");
        assert_eq!(native.as_inner().background_slot(), Some(0));

        let plain = FixedContainer::new(OffsetLayout, ((),));
        assert_eq!(plain.background_slot(), None);
    }

    /// A leaf that reports a fixed size and an explicit leading guide at a
    /// local x that may sit outside its own bounds.
    struct GuidedLeaf {
        size: Size,
        guide: f32,
    }

    impl SubView for GuidedLeaf {
        fn resolve_extent(
            &self,
            bounds: Rect,
            proposal: ProposalSize,
        ) -> Result<ResolvedExtent, LayoutError> {
            ResolvedExtent::centred(bounds, self.measure(proposal).size)
        }
        fn measure(&self, _proposal: ProposalSize) -> ViewDimensions {
            ViewDimensions::new(self.size).with_horizontal(HorizontalAlignment::Leading, self.guide)
        }
        fn stretch_axis(&self) -> StretchAxis {
            StretchAxis::None
        }
        fn priority(&self) -> i32 {
            0
        }
    }

    #[test]
    fn rtl_exported_guide_equals_placed_child_guide() {
        // Directional > nested Padding(leading 10, trailing 6) > leaf with a
        // negative local guide, at a nonzero origin. A guide is a position
        // inside a real frame, so it must be resolved from the frame the
        // child was actually placed in — mirroring the frame and separately
        // mirroring an aggregate guide disagree for any guide that is not
        // the width's midpoint.
        let leaf = GuidedLeaf {
            size: Size::new(20.0, 10.0),
            guide: -7.0,
        };
        let children: Vec<&dyn SubView> = vec![&leaf];
        let bounds = Rect::new(Point::new(40.0, 30.0), Size::new(36.0, 10.0));
        let proposal = ProposalSize::new(Some(36.0), Some(10.0));

        let padding = || {
            Box::new(crate::padding::PaddingLayout {
                edges: Computed::constant(crate::padding::EdgeInsets::new(0.0, 10.0, 0.0, 6.0)),
            }) as Box<dyn Layout>
        };

        // LTR: leaf at (50,30,20,10); the exported guide is 50 - 7 = 43.
        let ltr =
            DirectionalLayout::new(padding(), Computed::constant(LayoutDirection::LeftToRight));
        assert_eq!(
            ltr.size_that_fits(proposal, &children),
            Size::new(36.0, 10.0)
        );
        let ltr_placements = ltr.place(bounds, proposal, &children);
        assert_eq!(
            ltr_placements[0].frame,
            Rect::new(Point::new(50.0, 30.0), Size::new(20.0, 10.0))
        );
        let ltr_placed: Vec<PlacedSubview> = children
            .iter()
            .zip(&ltr_placements)
            .map(|(child, placement)| PlacedSubview::new(*child, *placement))
            .collect();
        assert_eq!(
            ltr.explicit_horizontal(HorizontalAlignment::Leading, bounds, &ltr_placed),
            Some(43.0)
        );

        // RTL: the same leaf lands at (46,30,20,10), so the exported guide
        // must be the placed child's own resolved guide, 46 - 7 = 39 —
        // not 76 - 43 = 33, which a second mirroring would report.
        let rtl =
            DirectionalLayout::new(padding(), Computed::constant(LayoutDirection::RightToLeft));
        assert_eq!(
            rtl.size_that_fits(proposal, &children),
            Size::new(36.0, 10.0)
        );
        let rtl_placements = rtl.place(bounds, proposal, &children);
        assert_eq!(
            rtl_placements[0].frame,
            Rect::new(Point::new(46.0, 30.0), Size::new(20.0, 10.0))
        );
        let rtl_placed: Vec<PlacedSubview> = children
            .iter()
            .zip(&rtl_placements)
            .map(|(child, placement)| PlacedSubview::new(*child, *placement))
            .collect();
        let exported = rtl.explicit_horizontal(HorizontalAlignment::Leading, bounds, &rtl_placed);
        assert_eq!(
            exported,
            rtl_placed[0].explicit_horizontal(HorizontalAlignment::Leading),
            "the exported guide must equal the placed child's guide"
        );
        assert_eq!(exported, Some(39.0));
    }

    #[test]
    fn right_to_left_direction_mirrors_horizontal_placement_bounded_proposal() {
        let layout = DirectionalLayout::new(
            Box::new(OffsetLayout),
            Computed::constant(LayoutDirection::RightToLeft),
        );
        let bounds = Rect::new(Point::new(0.0, 0.0), Size::new(100.0, 40.0));
        let proposal = ProposalSize::new(Some(bounds.width()), Some(bounds.height()));
        let placements = layout.place(bounds, proposal, &[]);

        assert_eq!(
            placements,
            vec![SubviewPlacement::new(
                Rect::new(Point::new(70.0, 4.0), Size::new(20.0, 12.0)),
                proposal,
            )]
        );
    }
}
