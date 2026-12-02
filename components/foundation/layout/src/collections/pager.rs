//! Paging container with identity-keyed selection, snapping, and an optional page indicator.

use alloc::{rc::Rc, vec, vec::Vec};
use core::{
    cell::RefCell,
    fmt::Debug,
    ops::{Range, RangeBounds},
};

use nami::{
    Binding, Computed,
    collection::{Collection, CollectionChange},
    watcher::Context,
};
use waterui_core::{
    AnyView, Environment, Native, NativeView, View,
    backend::{Backend, ChildSlot, MapSlots},
    contract_violation,
    id::{Id, Mapping, TaggedView},
    layout::StretchAxis,
    views::{AnyViews, ForEach, ViewSnapshot, Views},
};

/// Native paging container consumed by platform backends, with each page built
/// in the backend's child slot `S`.
///
/// Application code constructs a [`Pager`], which keeps the caller's own page
/// identifier type. Identity is erased to [`Id`] here; `pages` is a reactive
/// collection so backends mount its snapshot once and watch insertions,
/// removals, and moves by id.
#[derive(Debug)]
#[non_exhaustive]
pub struct PagerConfig<S> {
    selection: Binding<Id>,
    pages: AnyViews<S>,
    show_page_indicator: bool,
}

impl<S> PagerConfig<S> {
    /// Currently selected page identifier.
    #[must_use]
    pub const fn selection(&self) -> &Binding<Id> {
        &self.selection
    }

    /// Reactive collection of pages, keyed by erased page identity.
    #[must_use]
    pub const fn pages(&self) -> &AnyViews<S> {
        &self.pages
    }

    /// Whether the platform page indicator is displayed.
    #[must_use]
    pub const fn show_page_indicator(&self) -> bool {
        self.show_page_indicator
    }

    /// Decomposes the configuration into `(selection, pages, show_page_indicator)`.
    #[must_use]
    pub fn into_parts(self) -> (Binding<Id>, AnyViews<S>, bool) {
        (self.selection, self.pages, self.show_page_indicator)
    }
}

impl<S: 'static> PagerConfig<S> {
    /// Maps every page's child slot through `f`.
    #[must_use]
    pub fn map_slots<T: 'static>(self, f: impl Fn(S) -> T + Clone + 'static) -> PagerConfig<T> {
        let Self {
            selection,
            pages,
            show_page_indicator,
        } = self;
        PagerConfig {
            selection,
            pages: pages.map_views(f),
            show_page_indicator,
        }
    }
}

impl<S: 'static> MapSlots<S> for PagerConfig<S> {
    type With<T: 'static> = PagerConfig<T>;

    fn map_slots<T: 'static>(self, f: impl Fn(S) -> T + Clone + 'static) -> PagerConfig<T> {
        Self::map_slots(self, f)
    }
}

impl<S: 'static> NativeView for PagerConfig<S> {
    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Both
    }
}

/// The pages of a [`Pager`]: a tuple of `.tag(...)` views or plain views, a
/// `Vec` or array of pages, or a [`ForEach`] over a reactive collection.
pub trait PagerPages: 'static {
    /// The identity type of a page in this set, which the pager's selection
    /// binding carries.
    type Id: Ord + Clone + 'static;

    /// Lowers the page set into a backend child-slot collection keyed by erased
    /// [`Id`] together with the bidirectional [`Mapping`] for [`Self::Id`].
    #[doc(hidden)]
    fn into_pages<S: ChildSlot>(self) -> (AnyViews<S>, Mapping<Self::Id>);
}

/// View wrapper carrying an already-lowered child slot `S` through
/// [`AnyViews::new_with_ids`].
struct SlotPage<S>(S);

impl<S: 'static> View for SlotPage<S> {
    fn body(self, _env: &Environment) -> impl View {}
}

/// Fixed collection of tagged pages whose move-only child slots materialize
/// once on mount.
struct FixedTaggedPages<T, S> {
    pages: Rc<[(T, RefCell<Option<S>>)]>,
}

impl<T, S> Clone for FixedTaggedPages<T, S> {
    fn clone(&self) -> Self {
        Self {
            pages: Rc::clone(&self.pages),
        }
    }
}

impl<T: Ord + Clone + 'static, S: 'static> ViewSnapshot for FixedTaggedPages<T, S> {
    type Id = T;
    type View = SlotPage<S>;

    fn range(&self) -> Range<usize> {
        0..self.pages.len()
    }

    fn get_id(&self, index: usize) -> Option<Self::Id> {
        self.pages.get(index).map(|(id, _)| id.clone())
    }

    fn get_view(&self, index: usize) -> Option<Self::View> {
        let (_, slot) = self.pages.get(index)?;
        let Some(view) = slot.borrow_mut().take() else {
            contract_violation!(
                "Pager fixed page {index} was materialized more than once; skipping duplicate read"
            );
            return None;
        };
        Some(SlotPage(view))
    }
}

impl<T: Ord + Clone + 'static, S: 'static> Views for FixedTaggedPages<T, S> {
    type Id = T;
    type Guard = ();
    type View = SlotPage<S>;
    type Snapshot = Self;

    fn len(&self) -> Computed<usize> {
        Computed::constant(self.pages.len())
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

fn fixed_tagged_pages<T, S>(entries: Vec<(T, S)>) -> (AnyViews<S>, Mapping<T>)
where
    T: Ord + Clone + 'static,
    S: 'static,
{
    let pages: Rc<[(T, RefCell<Option<S>>)]> = entries
        .into_iter()
        .map(|(id, slot)| (id, RefCell::new(Some(slot))))
        .collect();
    let (views, ids) = AnyViews::new_with_ids(FixedTaggedPages { pages });
    (views.map_views(|SlotPage(slot)| slot), ids)
}

impl<T, V> PagerPages for Vec<TaggedView<T, V>>
where
    T: Ord + Clone + 'static,
    V: View,
{
    type Id = T;

    fn into_pages<S: ChildSlot>(self) -> (AnyViews<S>, Mapping<T>) {
        let entries = self
            .into_iter()
            .map(|item| (item.tag, S::from_view(item.content)))
            .collect();
        fixed_tagged_pages(entries)
    }
}

impl<T, V, const N: usize> PagerPages for [TaggedView<T, V>; N]
where
    T: Ord + Clone + 'static,
    V: View,
{
    type Id = T;

    fn into_pages<S: ChildSlot>(self) -> (AnyViews<S>, Mapping<T>) {
        let entries = self
            .into_iter()
            .map(|item| (item.tag, S::from_view(item.content)))
            .collect();
        fixed_tagged_pages(entries)
    }
}

impl<C, F, V> PagerPages for ForEach<C, F, V>
where
    C: Collection + Clone + 'static,
    C::Item: Clone,
    C::Id: Ord + Clone + 'static,
    F: Fn(C::Item) -> V + 'static,
    V: View,
{
    type Id = C::Id;

    fn into_pages<S: ChildSlot>(self) -> (AnyViews<S>, Mapping<C::Id>) {
        let (views, ids) = AnyViews::new_with_ids(self);
        (views.map_views(S::from_view), ids)
    }
}

macro_rules! tuple_pager_pages {
    ($(($($view:ident),+))+) => {$(
        impl<T, $($view),+> PagerPages for ($(TaggedView<T, $view>,)+)
        where
            T: Ord + Clone + 'static,
            $($view: View,)+
        {
            type Id = T;

            #[allow(non_snake_case, reason = "tuple destructuring bindings mirror type parameters")]
            fn into_pages<S: ChildSlot>(self) -> (AnyViews<S>, Mapping<T>) {
                let ($($view,)+) = self;
                fixed_tagged_pages(vec![$(( $view.tag, S::from_view($view.content) )),+])
            }
        }
    )+};
}

tuple_pager_pages! {
    (V0)
    (V0, V1)
    (V0, V1, V2)
    (V0, V1, V2, V3)
    (V0, V1, V2, V3, V4)
    (V0, V1, V2, V3, V4, V5)
    (V0, V1, V2, V3, V4, V5, V6)
    (V0, V1, V2, V3, V4, V5, V6, V7)
    (V0, V1, V2, V3, V4, V5, V6, V7, V8)
    (V0, V1, V2, V3, V4, V5, V6, V7, V8, V9)
    (V0, V1, V2, V3, V4, V5, V6, V7, V8, V9, V10)
    (V0, V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11)
}

/// A horizontal paging container with page snapping and an optional page indicator.
///
/// Pages are addressed by identity (matching `Tabs` and `List` selection):
/// either `.tag(...)` values on a fixed tuple/list of pages, or the
/// [`Identifiable`](waterui_core::id::Identifiable) ids of a reactive
/// collection via [`Pager::for_each`]. The page indicator is shown by default;
/// call [`Pager::hide_page_indicator`] to omit it.
#[must_use]
pub struct Pager<P: PagerPages> {
    selection: Binding<P::Id>,
    pages: P,
    show_page_indicator: bool,
}

impl<P: PagerPages> Debug for Pager<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Pager")
            .field("show_page_indicator", &self.show_page_indicator)
            .finish_non_exhaustive()
    }
}

impl<P: PagerPages> Pager<P> {
    /// Creates a pager bound to `selection` over `pages`.
    ///
    /// Pass a tuple of `.tag(...)` views for heterogeneous static pages, a
    /// `Vec` or array of pages, or a [`ForEach`] over a reactive collection.
    pub fn new(selection: &Binding<P::Id>, pages: P) -> Self {
        Self {
            selection: selection.clone(),
            pages,
            show_page_indicator: true,
        }
    }

    /// Hides the page indicator.
    pub const fn hide_page_indicator(mut self) -> Self {
        self.show_page_indicator = false;
        self
    }

    /// Lowers the pager into the erased [`PagerConfig`] consumed by backends.
    #[doc(hidden)]
    #[must_use]
    pub fn into_config<S: ChildSlot>(self) -> PagerConfig<S> {
        let (pages, ids) = self.pages.into_pages::<S>();
        PagerConfig {
            selection: ids.binding(&self.selection),
            pages,
            show_page_indicator: self.show_page_indicator,
        }
    }
}

impl<C, F, V> Pager<ForEach<C, F, V>>
where
    C: Collection + Clone + 'static,
    C::Item: Clone,
    C::Id: Ord + Clone + 'static,
    F: Fn(C::Item) -> V + 'static,
    V: View,
{
    /// Creates a pager whose pages come from a reactive collection, addressed
    /// by each item's identity.
    pub fn for_each(selection: &Binding<C::Id>, data: C, generator: F) -> Self {
        Self::new(selection, ForEach::new(data, generator))
    }
}

impl<P: PagerPages> View for Pager<P> {
    fn body(self, _env: &Environment) -> impl View {
        Native::new(self.into_config::<AnyView>())
    }

    fn dispatch<B: Backend>(self, backend: &mut B, env: &Environment, cx: B::Ctx) -> B::Output {
        backend.native(self.into_config::<B::Slot>(), env, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use nami::{Signal as _, binding, collection::BindingList, id::SelfId};
    use waterui_core::Str;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Step {
        Welcome,
        Sync,
        Done,
    }

    #[test]
    fn tagged_tuple_maps_selection_both_ways() {
        let selected = binding(Step::Welcome);
        let pager = Pager::new(
            &selected,
            (
                TaggedView::new(Step::Welcome, Str::from("Welcome")),
                TaggedView::new(Step::Sync, ()),
                TaggedView::new(Step::Done, Str::from("Done")),
            ),
        );
        let config = pager.into_config::<AnyView>();
        assert!(config.show_page_indicator());
        let snapshot = config.pages().snapshot();
        assert_eq!(snapshot.len(), 3);
        assert_eq!(
            config.selection().snapshot(),
            snapshot.get_id(0).expect("page 0 id")
        );

        selected.set(Step::Done);
        assert_eq!(
            config.selection().snapshot(),
            snapshot.get_id(2).expect("page 2 id")
        );

        config
            .selection()
            .set(snapshot.get_id(1).expect("page 1 id"));
        assert_eq!(selected.snapshot(), Step::Sync);
    }

    #[test]
    fn for_each_maps_identities_across_dynamic_insertions() {
        let selected = binding(2_i32);
        let mut cards = BindingList::from(vec![SelfId::new(1_i32), SelfId::new(2_i32)]);
        let pager = Pager::for_each(&selected, cards.clone(), |card: SelfId<i32>| {
            Str::from(match *card {
                1 => "First",
                2 => "Second",
                _ => "Inserted",
            })
        })
        .hide_page_indicator();
        let config = pager.into_config::<AnyView>();
        assert!(!config.show_page_indicator());

        let initial_snap = config.pages().snapshot();
        let id_two = initial_snap.get_id(1).expect("card 2 id");
        assert_eq!(config.selection().snapshot(), id_two);

        // Prepending shifts index 1 -> 2, while card 2 keeps the same erased Id.
        cards.insert(0, SelfId::new(0_i32));
        let after_snap = config.pages().snapshot();
        assert_eq!(after_snap.len(), 3);
        assert_eq!(after_snap.get_id(2), Some(id_two));
        assert_eq!(config.selection().snapshot(), id_two);
        assert_eq!(selected.snapshot(), 2);

        config
            .selection()
            .set(after_snap.get_id(0).expect("card 0 id"));
        assert_eq!(selected.snapshot(), 0);
    }

    #[test]
    fn tagged_array_and_empty_vec_are_valid() {
        let selected = binding(Step::Sync);
        let config = Pager::new(
            &selected,
            [
                TaggedView::new(Step::Welcome, Str::from("A")),
                TaggedView::new(Step::Sync, Str::from("B")),
            ],
        )
        .into_config::<AnyView>();
        let snap = config.pages().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(config.selection().snapshot(), snap.get_id(1).expect("id"));

        let empty_sel = binding(Step::Welcome);
        let empty =
            Pager::new(&empty_sel, Vec::<TaggedView<Step, Str>>::new()).into_config::<AnyView>();
        assert_eq!(empty.pages().snapshot().len(), 0);
    }
}
