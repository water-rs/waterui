//! Standalone reactive tab strip decoupled from any content container.
//!
//! Unlike [`crate::Tabs`], which owns and switches whole content trees
//! per tab, [`TabStrip`] renders only the strip of tabs — with per-tab close
//! affordances, drag-to-reorder, horizontal overflow scrolling, and strip-level
//! leading/trailing action slots (such as a `"+"` new-tab button or profile
//! chip) — leaving content presentation to the application.

use alloc::{rc::Rc, vec, vec::Vec};
use core::fmt::Debug;
use core::marker::PhantomData;
use core::ops::{Range, RangeBounds};

use nami::collection::{Collection, CollectionChange};
use nami::watcher::Context;
use nami::{Binding, Computed, SignalExt as _};
use waterui_controls::{BadgeValue, IntoLabel, LabelKind, SlotBuilder, TitleLabel, label::Label};
use waterui_core::{
    AnyView, Environment, IntoSignal, Native, View,
    backend::{Backend, ChildSlot},
    id::{Id, Mapping},
    views::{AnyViews, ForEach, ViewSnapshot, Views},
};

use crate::tab::{TabItem, TabMove, TabTag, TabsLayout, Untagged};

/// One item in a standalone [`TabStrip`].
///
/// Mirrors [`crate::Tab`] without a coupled content builder: carries a
/// semantic label (title and optional icon), optional reactive badge, reactive
/// enabled state, optional per-tab closable override / close handler, and an
/// optional selection `.tag(...)`.
#[non_exhaustive]
pub struct TabStripItem<L = TitleLabel, Tag = Untagged> {
    label: Label<L>,
    badge: Option<Computed<BadgeValue>>,
    enabled: Computed<bool>,
    closable: Option<Computed<bool>>,
    on_close: Option<Rc<dyn Fn()>>,
    tag: Tag,
}

impl<L: Clone, Tag: Clone> Clone for TabStripItem<L, Tag> {
    fn clone(&self) -> Self {
        Self {
            label: self.label.clone(),
            badge: self.badge.clone(),
            enabled: self.enabled.clone(),
            closable: self.closable.clone(),
            on_close: self.on_close.clone(),
            tag: self.tag.clone(),
        }
    }
}

impl<L, Tag> Debug for TabStripItem<L, Tag> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TabStripItem")
            .field("has_badge", &self.badge.is_some())
            .field("has_closable_override", &self.closable.is_some())
            .field("has_on_close", &self.on_close.is_some())
            .finish_non_exhaustive()
    }
}

impl<L: LabelKind + Clone> TabStripItem<L, Untagged> {
    /// Creates a standalone tab-strip item with a semantic label.
    ///
    /// Chain [`TabStripItem::tag`] to key selection by an application value
    /// `T` without `ForEach` or `SelfId`.
    pub fn new<M, I: IntoLabel<M, Kind = L>>(label: I) -> Self {
        Self {
            label: label.into_label(),
            badge: None,
            enabled: Computed::constant(true),
            closable: None,
            on_close: None,
            tag: Untagged,
        }
    }
}

impl<L: LabelKind, Tag> TabStripItem<L, Tag> {
    /// Whether this tab item's label carries an icon.
    #[must_use]
    pub fn has_icon(&self) -> bool {
        self.label.has_icon()
    }
}

impl<L, Tag> TabStripItem<L, Tag> {
    /// Semantic label of this tab item.
    #[must_use]
    pub const fn label(&self) -> &Label<L> {
        &self.label
    }

    /// Optional reactive badge value.
    #[must_use]
    pub const fn tab_badge(&self) -> Option<&Computed<BadgeValue>> {
        self.badge.as_ref()
    }

    /// Reactive enabled flag.
    #[must_use]
    pub const fn is_enabled(&self) -> &Computed<bool> {
        &self.enabled
    }

    /// Optional reactive closable override (`None` inherits from `on_close`).
    #[must_use]
    pub const fn is_closable_signal(&self) -> Option<&Computed<bool>> {
        self.closable.as_ref()
    }

    /// Associates a selection value with this tab item for [`TabStrip`].
    #[must_use]
    pub fn tag<T: Ord + Clone + 'static>(self, value: T) -> TabStripItem<L, TabTag<T>> {
        TabStripItem {
            label: self.label,
            badge: self.badge,
            enabled: self.enabled,
            closable: self.closable,
            on_close: self.on_close,
            tag: TabTag(value),
        }
    }

    /// Sets a reactive badge value (`u32`, [`BadgeValue`], or signal; `0` hides).
    #[must_use]
    pub fn badge(mut self, value: impl IntoSignal<BadgeValue>) -> Self {
        self.badge = Some(value.into_signal().computed());
        self
    }

    /// Controls whether this tab can be selected.
    #[must_use]
    pub fn enabled(mut self, enabled: impl IntoSignal<bool>) -> Self {
        self.enabled = enabled.into_signal().computed();
        self
    }

    /// Controls whether this tab displays a close affordance.
    ///
    /// Useful for pinned or permanent tabs inside a strip that has a
    /// strip-level [`TabStrip::on_close`] handler (pass `.closable(false)` or
    /// a reactive signal).
    #[must_use]
    pub fn closable(mut self, closable: impl IntoSignal<bool>) -> Self {
        self.closable = Some(closable.into_signal().computed());
        self
    }

    /// Attaches a per-item close callback.
    ///
    /// When set, this tab displays a close affordance (unless overridden by
    /// `.closable(false)`) and invokes `action` instead of the strip-level
    /// [`TabStrip::on_close`] callback.
    #[must_use]
    pub fn on_close(mut self, action: impl Fn() + 'static) -> Self {
        self.on_close = Some(Rc::new(action));
        self
    }
}

impl<L: LabelKind + Clone, Tag> TabStripItem<L, Tag> {
    fn into_parts_with_tag<S: ChildSlot>(self) -> (TabItem<S>, Tag) {
        let Self {
            label,
            badge,
            enabled,
            closable,
            on_close,
            tag,
        } = self;
        let icon = label.icon_slot::<S>();
        let item = TabItem::from_strip_parts(
            SlotBuilder::new(move || S::from_view(label.clone())),
            icon,
            SlotBuilder::new(|| S::from_view(())),
            badge,
            enabled,
            closable,
            on_close,
        );
        (item, tag)
    }

    fn into_item<S: ChildSlot>(self) -> TabItem<S> {
        self.into_parts_with_tag().0
    }
}

/// Outside a [`TabStrip`], a bare item renders its label.
impl<L: LabelKind, Tag: 'static> View for TabStripItem<L, Tag> {
    fn body(self, _env: &Environment) -> impl View {
        self.label
    }
}

/// The items of a [`TabStrip`]: a `Vec` or array of [`TabStripItem`]s, a
/// reactive [`ForEach`] over a caller-owned collection, or a tuple of items
/// with heterogeneous label types.
pub trait TabStripSet: 'static {
    /// The identity of a tab in the strip, bound by `selection` and passed to
    /// [`TabStrip::on_close`] / [`TabStrip::on_move`].
    type Id: Ord + Clone + 'static;

    /// Lowers the items into the backend child slot `S`, keyed by erased
    /// identity alongside the bidirectional id [`Mapping`].
    #[doc(hidden)]
    fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<Self::Id>);
}

struct SlotStripItem<S>(TabItem<S>);

impl<S: 'static> View for SlotStripItem<S> {
    fn body(self, _env: &Environment) -> impl View {}
}

struct TaggedStripItems<T, S> {
    items: Rc<[(T, TabItem<S>)]>,
}

impl<T, S> Clone for TaggedStripItems<T, S> {
    fn clone(&self) -> Self {
        Self {
            items: Rc::clone(&self.items),
        }
    }
}

impl<T: Ord + Clone + 'static, S: 'static> ViewSnapshot for TaggedStripItems<T, S> {
    type Id = T;
    type View = SlotStripItem<S>;

    fn range(&self) -> Range<usize> {
        0..self.items.len()
    }

    fn get_id(&self, index: usize) -> Option<Self::Id> {
        self.items.get(index).map(|(id, _)| id.clone())
    }

    fn get_view(&self, index: usize) -> Option<Self::View> {
        self.items
            .get(index)
            .map(|(_, item)| SlotStripItem(item.clone()))
    }
}

impl<T: Ord + Clone + 'static, S: 'static> Views for TaggedStripItems<T, S> {
    type Id = T;
    type Guard = ();
    type View = SlotStripItem<S>;
    type Snapshot = Self;

    fn len(&self) -> Computed<usize> {
        Computed::constant(self.items.len())
    }

    fn snapshot(&self) -> Self::Snapshot {
        self.clone()
    }

    fn watch(
        &self,
        _range: impl RangeBounds<usize>,
        _watcher: impl Fn(Context<Self::Snapshot>, &CollectionChange) + 'static,
    ) -> Self::Guard {
    }
}

struct TaggedStripViews<V, L, T, S> {
    inner: V,
    _marker: PhantomData<fn(L, T) -> S>,
}

struct TaggedStripViewsSnapshot<Snap, L, T, S> {
    inner: Snap,
    _marker: PhantomData<fn(L, T) -> S>,
}

impl<Snap: Clone, L, T, S> Clone for TaggedStripViewsSnapshot<Snap, L, T, S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            _marker: PhantomData,
        }
    }
}

impl<Snap, L, T, S> ViewSnapshot for TaggedStripViewsSnapshot<Snap, L, T, S>
where
    Snap: ViewSnapshot<View = TabStripItem<L, TabTag<T>>>,
    L: LabelKind + Clone,
    T: Ord + Clone + 'static,
    S: ChildSlot,
{
    type Id = T;
    type View = SlotStripItem<S>;

    fn range(&self) -> Range<usize> {
        self.inner.range()
    }

    fn get_id(&self, index: usize) -> Option<Self::Id> {
        self.inner.get_view(index).map(|item| item.tag.0)
    }

    fn get_view(&self, index: usize) -> Option<Self::View> {
        self.inner
            .get_view(index)
            .map(|item| SlotStripItem(item.into_item::<S>()))
    }
}

impl<V, L, T, S> Views for TaggedStripViews<V, L, T, S>
where
    V: Views<View = TabStripItem<L, TabTag<T>>> + 'static,
    L: LabelKind + Clone,
    T: Ord + Clone + 'static,
    S: ChildSlot,
{
    type Id = T;
    type Guard = V::Guard;
    type View = SlotStripItem<S>;
    type Snapshot = TaggedStripViewsSnapshot<V::Snapshot, L, T, S>;

    fn len(&self) -> Computed<usize> {
        self.inner.len()
    }

    fn snapshot(&self) -> Self::Snapshot {
        TaggedStripViewsSnapshot {
            inner: self.inner.snapshot(),
            _marker: PhantomData,
        }
    }

    fn watch(
        &self,
        range: impl RangeBounds<usize>,
        watcher: impl Fn(Context<Self::Snapshot>, &CollectionChange) + 'static,
    ) -> Self::Guard {
        self.inner.watch(range, move |ctx, change| {
            watcher(
                ctx.map(|inner| TaggedStripViewsSnapshot {
                    inner,
                    _marker: PhantomData,
                }),
                change,
            );
        })
    }
}

fn tagged_strip_items<T, S>(items: Vec<(T, TabItem<S>)>) -> (AnyViews<TabItem<S>>, Mapping<T>)
where
    T: Ord + Clone + 'static,
    S: 'static,
{
    let (items, ids) = AnyViews::new_with_ids(TaggedStripItems {
        items: Rc::from(items),
    });
    (items.map_views(|SlotStripItem(item)| item), ids)
}

fn collection_strip_items<V, S, L>(items: V) -> (AnyViews<TabItem<S>>, Mapping<V::Id>)
where
    V: Views<View = TabStripItem<L, Untagged>> + 'static,
    S: ChildSlot,
    L: LabelKind + Clone,
{
    let (items, ids) = AnyViews::new_with_ids(items);
    (items.map_views(TabStripItem::into_item::<S>), ids)
}

impl<L: LabelKind + Clone> TabStripSet for Vec<TabStripItem<L, Untagged>> {
    type Id = usize;

    fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<usize>) {
        collection_strip_items(self)
    }
}

impl<L: LabelKind + Clone, T: Ord + Clone + 'static> TabStripSet
    for Vec<TabStripItem<L, TabTag<T>>>
{
    type Id = T;

    fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<T>) {
        let pairs = self
            .into_iter()
            .map(|item| {
                let (lowered, TabTag(tag)) = item.into_parts_with_tag::<S>();
                (tag, lowered)
            })
            .collect();
        tagged_strip_items(pairs)
    }
}

impl<L: LabelKind + Clone, const N: usize> TabStripSet for [TabStripItem<L, Untagged>; N] {
    type Id = usize;

    fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<usize>) {
        collection_strip_items(self)
    }
}

impl<L: LabelKind + Clone, T: Ord + Clone + 'static, const N: usize> TabStripSet
    for [TabStripItem<L, TabTag<T>>; N]
{
    type Id = T;

    fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<T>) {
        let pairs = self
            .into_iter()
            .map(|item| {
                let (lowered, TabTag(tag)) = item.into_parts_with_tag::<S>();
                (tag, lowered)
            })
            .collect();
        tagged_strip_items(pairs)
    }
}

impl<D, F, L> TabStripSet for ForEach<D, F, TabStripItem<L, Untagged>>
where
    Self: Views<View = TabStripItem<L, Untagged>> + 'static,
    D: Collection,
    F: Fn(D::Item) -> TabStripItem<L, Untagged>,
    L: LabelKind + Clone,
{
    type Id = <Self as Views>::Id;

    fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<Self::Id>) {
        collection_strip_items(self)
    }
}

impl<D, F, L, T> TabStripSet for ForEach<D, F, TabStripItem<L, TabTag<T>>>
where
    Self: Views<View = TabStripItem<L, TabTag<T>>> + 'static,
    D: Collection,
    F: Fn(D::Item) -> TabStripItem<L, TabTag<T>>,
    L: LabelKind + Clone,
    T: Ord + Clone + 'static,
{
    type Id = T;

    fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<T>) {
        let (items, ids) = AnyViews::new_with_ids(TaggedStripViews::<_, L, T, S> {
            inner: self,
            _marker: PhantomData,
        });
        (items.map_views(|SlotStripItem(item)| item), ids)
    }
}

macro_rules! tuple_tab_strip_sets {
    ($(($($label:ident),+))+) => {$(
        impl<$($label),+> TabStripSet for ($(TabStripItem<$label, Untagged>,)+)
        where
            $($label: LabelKind + Clone,)+
        {
            type Id = usize;

            #[allow(non_snake_case, reason = "the bindings mirror the tuple's type parameters")]
            fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<usize>) {
                let ($($label,)+) = self;
                AnyViews::from_items(vec![$($label.into_item::<S>()),+])
            }
        }

        impl<T, $($label),+> TabStripSet for ($(TabStripItem<$label, TabTag<T>>,)+)
        where
            T: Ord + Clone + 'static,
            $($label: LabelKind + Clone,)+
        {
            type Id = T;

            #[allow(non_snake_case, reason = "the bindings mirror the tuple's type parameters")]
            fn into_items<S: ChildSlot>(self) -> (AnyViews<TabItem<S>>, Mapping<T>) {
                let ($($label,)+) = self;
                let pairs = vec![$({
                    let (item, TabTag(tag)) = $label.into_parts_with_tag::<S>();
                    (tag, item)
                }),+];
                tagged_strip_items(pairs)
            }
        }
    )+};
}

tuple_tab_strip_sets! {
    (L0)
    (L0, L1)
    (L0, L1, L2)
    (L0, L1, L2, L3)
    (L0, L1, L2, L3, L4)
    (L0, L1, L2, L3, L4, L5)
    (L0, L1, L2, L3, L4, L5, L6)
    (L0, L1, L2, L3, L4, L5, L6, L7)
    (L0, L1, L2, L3, L4, L5, L6, L7, L8)
    (L0, L1, L2, L3, L4, L5, L6, L7, L8, L9)
    (L0, L1, L2, L3, L4, L5, L6, L7, L8, L9, L10)
    (L0, L1, L2, L3, L4, L5, L6, L7, L8, L9, L10, L11)
}

type TabMoveHandler<Id> = Rc<dyn Fn(TabMove<Id>)>;

/// Standalone horizontal tab strip over a caller-owned collection.
///
/// Decouples the tab strip chrome from the content container: selection is a
/// caller-owned `Binding<T::Id>`, tabs can expose per-tab close affordances and
/// drag-to-reorder callbacks, overflowing tabs scroll horizontally while
/// keeping optional leading and trailing action views pinned at the strip's
/// edges.
#[must_use]
pub struct TabStrip<T: TabStripSet, Leading = (), Trailing = ()> {
    selection: Binding<T::Id>,
    set: T,
    leading: Option<Leading>,
    trailing: Option<Trailing>,
    on_close: Option<Rc<dyn Fn(T::Id)>>,
    on_move: Option<TabMoveHandler<T::Id>>,
}

impl<T: TabStripSet, Leading, Trailing> Debug for TabStrip<T, Leading, Trailing> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TabStrip")
            .field("has_leading", &self.leading.is_some())
            .field("has_trailing", &self.trailing.is_some())
            .field("has_on_close", &self.on_close.is_some())
            .field("has_on_move", &self.on_move.is_some())
            .finish_non_exhaustive()
    }
}

impl<T: TabStripSet> TabStrip<T, (), ()> {
    /// Creates a standalone tab strip driven by a caller-owned `selection`
    /// binding and `items` collection.
    pub fn new(selection: &Binding<T::Id>, items: T) -> Self {
        Self {
            selection: selection.clone(),
            set: items,
            leading: None,
            trailing: None,
            on_close: None,
            on_move: None,
        }
    }
}

impl<T: TabStripSet, Leading, Trailing> TabStrip<T, Leading, Trailing> {
    /// Places a strip-level action view pinned at the leading edge (before the
    /// scrollable tab track).
    pub fn leading<V: View>(self, view: V) -> TabStrip<T, V, Trailing> {
        TabStrip {
            selection: self.selection,
            set: self.set,
            leading: Some(view),
            trailing: self.trailing,
            on_close: self.on_close,
            on_move: self.on_move,
        }
    }

    /// Places a strip-level action view pinned at the trailing edge (after the
    /// scrollable tab track — e.g. a `"+"` new-tab button or profile chip).
    pub fn trailing<V: View>(self, view: V) -> TabStrip<T, Leading, V> {
        TabStrip {
            selection: self.selection,
            set: self.set,
            leading: self.leading,
            trailing: Some(view),
            on_close: self.on_close,
            on_move: self.on_move,
        }
    }

    /// Handles closing a tab by its application identity.
    ///
    /// Every tab in the strip gains a close affordance unless individually
    /// opted out with [`TabStripItem::closable(false)`](TabStripItem::closable).
    pub fn on_close(mut self, handler: impl Fn(T::Id) + 'static) -> Self {
        self.on_close = Some(Rc::new(handler));
        self
    }

    /// Enables drag-to-reorder and handles moved tabs with a [`TabMove<T::Id>`].
    pub fn on_move(mut self, handler: impl Fn(TabMove<T::Id>) + 'static) -> Self {
        self.on_move = Some(Rc::new(handler));
        self
    }
}

impl<T: TabStripSet, Leading: View, Trailing: View> TabStrip<T, Leading, Trailing> {
    /// Lowers the strip into a standalone [`TabsLayout`] in child slot `S`.
    #[doc(hidden)]
    #[must_use]
    pub fn into_layout<S: ChildSlot>(self) -> TabsLayout<S> {
        let (tabs, ids) = self.set.into_items::<S>();
        let on_close = self.on_close.map(|handler| {
            let mapping = ids.clone();
            Rc::new(move |raw_id: Id| {
                if let Some(app_id) = mapping.to_data(raw_id) {
                    handler(app_id);
                }
            }) as Rc<dyn Fn(Id)>
        });
        let on_move = self.on_move.map(|handler| {
            let mapping = ids.clone();
            Rc::new(move |movement: TabMove<Id>| {
                if let (Some(app_id), Some(app_target)) = (
                    mapping.to_data(*movement.id()),
                    mapping.to_data(*movement.target()),
                ) {
                    handler(TabMove::new(
                        app_id,
                        app_target,
                        movement.from(),
                        movement.to(),
                    ));
                }
            }) as Rc<dyn Fn(TabMove<Id>)>
        });
        TabsLayout::standalone_strip(
            ids.binding(&self.selection),
            tabs,
            self.leading.map(S::from_view),
            self.trailing.map(S::from_view),
            on_close,
            on_move,
        )
    }
}

impl<T: TabStripSet, Leading: View, Trailing: View> View for TabStrip<T, Leading, Trailing> {
    fn body(self, _env: &Environment) -> impl View {
        Native::new(self.into_layout::<AnyView>())
    }

    fn dispatch<B: Backend>(self, backend: &mut B, env: &Environment, cx: B::Ctx) -> B::Output {
        backend.native(self.into_layout::<B::Slot>(), env, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use core::cell::RefCell;
    use nami::Signal as _;
    use nami::collection::BindingList;
    use nami::id::SelfId;
    use waterui_core::layout::StretchAxis;
    use waterui_core::{NativeView as _, Str};

    #[test]
    fn standalone_strip_stretches_horizontally_and_maps_reactive_collection() {
        let selection = Binding::container(10u32);
        let docs = BindingList::from(vec![SelfId::new(10u32), SelfId::new(20u32)]);
        let strip = TabStrip::new(
            &selection,
            ForEach::new(docs, |doc: SelfId<u32>| {
                TabStripItem::new(if *doc == 10 { "main.rs" } else { "lib.rs" })
            }),
        );

        let layout = strip.into_layout::<AnyView>();
        assert!(layout.is_strip_only());
        assert_eq!(layout.stretch_axis(), StretchAxis::Horizontal);
        let snap = layout.tabs().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(layout.selection().snapshot(), snap.get_id(0).unwrap());

        layout.selection().set(snap.get_id(1).unwrap());
        assert_eq!(selection.snapshot(), 20);
    }

    #[test]
    fn strip_and_item_close_callbacks_and_reactive_closable_override() {
        let closed_strip = Rc::new(RefCell::new(Vec::new()));
        let closed_item = Rc::new(RefCell::new(false));
        let pinned = Binding::container(true);

        let selection = Binding::container(0usize);
        let strip = TabStrip::new(
            &selection,
            vec![
                TabStripItem::new("Pinned").closable(pinned.map(|p| !p)),
                TabStripItem::new("Doc"),
                TabStripItem::new("Custom").on_close({
                    let closed_item = Rc::clone(&closed_item);
                    move || *closed_item.borrow_mut() = true
                }),
            ],
        )
        .on_close({
            let closed_strip = Rc::clone(&closed_strip);
            move |id| closed_strip.borrow_mut().push(id)
        });

        let layout = strip.into_layout::<AnyView>();
        let snap = layout.tabs().snapshot();
        let has_strip = layout.on_close().is_some();

        // Tab 0 starts pinned (`closable = false`), then becomes closable reactively.
        let tab0 = snap.get_view(0).unwrap();
        assert!(!tab0.is_closable(has_strip));
        pinned.set(false);
        assert!(tab0.is_closable(has_strip));

        // Tab 1 uses strip-level `on_close`.
        let tab1 = snap.get_view(1).unwrap();
        assert!(tab1.is_closable(has_strip));
        tab1.invoke_close(snap.get_id(1).unwrap(), layout.on_close());
        assert_eq!(*closed_strip.borrow(), vec![1usize]);

        // Tab 2 prefers its per-item `on_close`.
        let tab2 = snap.get_view(2).unwrap();
        assert!(tab2.is_closable(has_strip));
        tab2.invoke_close(snap.get_id(2).unwrap(), layout.on_close());
        assert!(*closed_item.borrow());
        assert_eq!(*closed_strip.borrow(), vec![1usize]);
    }

    #[test]
    fn on_move_translates_erased_ids_back_to_app_ids() {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Doc {
            Alpha,
            Beta,
            Gamma,
        }

        let moves = Rc::new(RefCell::new(Vec::new()));
        let active = Binding::container(Doc::Alpha);
        let strip = TabStrip::new(
            &active,
            [
                TabStripItem::new("Alpha").tag(Doc::Alpha),
                TabStripItem::new("Beta").tag(Doc::Beta),
                TabStripItem::new("Gamma").tag(Doc::Gamma),
            ],
        )
        .on_move({
            let moves = Rc::clone(&moves);
            move |m| moves.borrow_mut().push(m)
        });

        let layout = strip.into_layout::<AnyView>();
        let snap = layout.tabs().snapshot();
        let id0 = snap.get_id(0).unwrap();
        let id2 = snap.get_id(2).unwrap();
        layout.on_move().unwrap()(TabMove::new(id0, id2, 0, 2));

        assert_eq!(
            *moves.borrow(),
            vec![TabMove::new(Doc::Alpha, Doc::Gamma, 0, 2)]
        );
    }

    #[test]
    fn leading_and_trailing_actions_survive_map_slots() {
        let active = Binding::container(0usize);
        let strip = TabStrip::new(
            &active,
            (TabStripItem::new("One"), TabStripItem::new("Two")),
        )
        .leading(Str::from("Menu"))
        .trailing(Str::from("+"));

        let layout = strip.into_layout::<AnyView>();
        assert!(layout.leading_actions().is_some());
        assert!(layout.trailing_actions().is_some());

        let mapped = layout.map_slots(|view| view);
        assert!(mapped.is_strip_only());
        assert!(mapped.leading_actions().is_some());
        assert!(mapped.trailing_actions().is_some());
    }
}
