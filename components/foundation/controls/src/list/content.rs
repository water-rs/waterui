//! Closed-collection trait and ergonomic row helpers for list content.
//!
//! [`ListContent`] mirrors the closed-collection pattern used by `MenuView`
//! (see `components/controls/src/menu.rs`): every value type the user can
//! drop into [`crate::component::list::List::content`] explicitly opts in
//! through this trait. Implementations exist for any `Fn() -> impl View` row
//! builder, the [`Row`] builder produced by [`row`] / [`detail_row`], a
//! [`ForEach`] over a reactive collection, [`super::Section`], tuples up to
//! 15 elements, fixed-size arrays, [`Vec<T>`], and `Option<T>`.
//!
//! Every row keeps its content's type: [`ListContent::Row`] is the one view
//! type all of a content's rows share, and content holding differently typed
//! rows — a tuple — unifies them as nested [`OneOf2`] branches, so a row
//! reaches the backend without erasure.
//!
//! Static rows are *builders*, not finished views, because the list
//! rematerializes a row every time it needs one — write `|| text("...")`, not
//! `text("...")`. A [`ForEach`] keeps its collection's identity and follows it
//! row by row.
//!
//! The scope parameter keeps sections flat: a [`super::Section`] is
//! [`ListContent`] of the list ([`ListScope`]) but not of another section
//! ([`SectionScope`]), so nesting one section in another does not compile.
//!
//! A static row becomes selectable by tagging it with the value that selects
//! it — `(|| text("...")).tag(value)` through
//! [`ViewExt::tag`](crate::ViewExt::tag), or [`Row::tag`] — and a `ForEach`
//! row is selected by its item's id. [`ContentTags`] states, per selection
//! type, which content a list may select by it and whether any of its rows
//! is selected by it; [`TaggedBy`] names content that is.

use alloc::vec::Vec;

use nami::collection::Collection;
use nami::signal::IntoSignal;
use waterui_color::Color;
use waterui_core::backend::{Backend, ChildSlot, MapSlots};
use waterui_core::handler::{AnyViewBuilder, Handler};
use waterui_core::id::TaggedView;
use waterui_core::layout::StretchAxis;
use waterui_core::views::ForEach;
use waterui_core::{AnyView, Environment, Native, NativeView, OneOf2, View};
use waterui_text::{IntoText, Text};

use crate::label::{ControlLabel, IntoLabel, Label, LabelKind};

use super::edits::{StaticOnDelete, static_delete_action};
use super::rows::ListItemSink;

// ============================================================================
// ListContent trait
// ============================================================================

/// Content of the list itself: rows and [`super::Section`]s.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "a marker type that carries no data"
)]
pub struct ListScope;

/// Content of a [`super::Section`]: rows, but no further sections.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "a marker type that carries no data"
)]
pub struct SectionScope;

/// Converts semantic list content into the rows and sections a list shows.
///
/// `Scope` is where the content may appear: [`ListScope`] (the default) for
/// the content of [`List::content`](super::List::content), [`SectionScope`]
/// for the content of a [`super::Section`]. Rows are content in both;
/// a section only in the list's.
///
/// Implementations are limited to building blocks the framework explicitly
/// blesses (see the module docs). This keeps `List::content` a closed
/// surface in the same spirit as the `MenuView` trait, so user code cannot
/// leak arbitrary `View` types into list rows by accident.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not list content",
    label = "a static row is a builder, not a finished view",
    note = "a static row is a builder: write `|| text(\"…\")`; a dynamic part is `ForEach::new(data, |item| ..)`"
)]
pub trait ListContent<Scope = ListScope> {
    /// The content type every row of this content carries.
    type Row: View;

    /// Pushes the rows produced by this content into `sink`, each row's
    /// content passed through `wrap` into the sink's row type.
    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Tagged {}
    impl Sealed for super::Untagged {}
}

/// Whether list content holds a row selected by the list's selection type:
/// [`Tagged`] or [`Untagged`].
pub trait TagPresence: sealed::Sealed {
    /// [`Tagged`] when `Self` or `Other` is: the presence of content that
    /// holds both.
    type Or<Other: TagPresence>: TagPresence;
}

/// The content holds at least one row selected by the selection type.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "a marker type that carries no data"
)]
pub struct Tagged;

/// The content holds no row selected by the selection type: only untagged
/// rows, which are not selectable.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "a marker type that carries no data"
)]
pub struct Untagged;

impl TagPresence for Tagged {
    type Or<Other: TagPresence> = Self;
}

impl TagPresence for Untagged {
    type Or<Other: TagPresence> = Other;
}

/// A [`TagPresence`] that holds a selectable row: only [`Tagged`].
///
/// A list built by [`List::content`](super::List::content) is selectable
/// by `T` only when its content's [`ContentTags<T>`] presence is `HoldsTag`,
/// so a selection over rows none of which can be selected fails to compile.
#[diagnostic::on_unimplemented(
    message = "this list has no selectable row: every row is untagged",
    label = "a selection over untagged rows could never select one",
    note = "tag a static row with the value that selects it, `.tag(value)` with `value` of the selection's type, or add a `ForEach`, whose rows are selected by their items' ids; an untagged row is not selectable"
)]
pub trait HoldsTag: TagPresence {}

impl HoldsTag for Tagged {}

/// What the rows of list content are selected by, checked against the
/// selection type `T`.
///
/// Content is `ContentTags<T>` when every selectable row in it is selected
/// by `T`: a static row tagged with `.tag(value)` is `ContentTags` of the
/// value's type, a [`ForEach`] row of its item's id type, and an untagged
/// static row of every type, because it is not selectable. Sections, tuples,
/// arrays, vectors and `Option` are `ContentTags<T>` when everything they
/// hold is. [`Presence`](Self::Presence) records whether any row is selected
/// by `T`: a tagged row and a `ForEach` are [`Tagged`], an untagged row is
/// [`Untagged`], and content holding several parts is `Tagged` when any part
/// is.
///
/// A list built by [`List::content`](super::List::content) accepts a
/// selection of `T` only when its content is `ContentTags<T>` with a
/// [`Tagged`] presence (see [`TaggedBy`]), so a selection type the rows do
/// not carry, or rows that carry none, fail to compile.
///
/// An implementation for custom [`ListContent`] must agree with the rows it
/// collects: a row tagged by another type panics when the list's selection
/// is set.
#[diagnostic::on_unimplemented(
    message = "`{Self}` holds rows that are not selected by `{T}`",
    label = "rows not selected by `{T}`",
    note = "a `ForEach` row is selected by its item's id and a static row by the value given to `.tag(…)`; every selectable row of one list is selected by the same type"
)]
pub trait ContentTags<T> {
    /// [`Tagged`] when the content holds a row selected by `T`, otherwise
    /// [`Untagged`].
    type Presence: TagPresence;
}

/// List content a list can select by `T`: every selectable row is selected
/// by `T`, and at least one row is.
///
/// It names such content where its type cannot be spelled, as in
/// `fn album_row(album: Album) -> impl ListContent<SectionScope> + TaggedBy<Album>`;
/// every [`ContentTags<T>`] content with a [`Tagged`] presence is
/// `TaggedBy<T>`.
pub trait TaggedBy<T>: ContentTags<T, Presence = Tagged> {}

impl<T, C: ContentTags<T, Presence = Tagged> + ?Sized> TaggedBy<T> for C {}

// ----------------------------------------------------------------------------
// Leaf impls
// ----------------------------------------------------------------------------

impl<S> ListContent<S> for () {
    type Row = ();

    fn collect_items<R, W>(self, _sink: &mut ListItemSink<R>, _wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
    }
}

impl<T> ContentTags<T> for () {
    type Presence = Untagged;
}

impl<S, C: ListContent<S>> ListContent<S> for Option<C> {
    type Row = C::Row;

    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
        if let Some(content) = self {
            content.collect_items(sink, wrap);
        }
    }
}

impl<T, C: ContentTags<T>> ContentTags<T> for Option<C> {
    type Presence = C::Presence;
}

impl<S, C: ListContent<S>> ListContent<S> for Vec<C> {
    type Row = C::Row;

    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
        for item in self {
            item.collect_items(sink, wrap.clone());
        }
    }
}

impl<T, C: ContentTags<T>> ContentTags<T> for Vec<C> {
    type Presence = C::Presence;
}

impl<S, C: ListContent<S>, const N: usize> ListContent<S> for [C; N] {
    type Row = C::Row;

    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
        for item in self {
            item.collect_items(sink, wrap.clone());
        }
    }
}

impl<T, C: ContentTags<T>, const N: usize> ContentTags<T> for [C; N] {
    type Presence = C::Presence;
}

/// Closures that return a fresh view are valid leaf content. The closure is
/// called by the framework whenever the row needs to be (re)materialized, so
/// it must be `Fn`, not `FnOnce`.
impl<S, F, V> ListContent<S> for F
where
    F: Fn() -> V + 'static,
    V: View,
{
    type Row = V;

    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
        sink.push_row(wrapped_builder(self, wrap));
    }
}

/// The builder of a static row whose content `wrap` carries into the sink's
/// row type.
fn wrapped_builder<V, R, W>(build: impl Fn() -> V + 'static, wrap: W) -> AnyViewBuilder<R>
where
    V: View,
    R: View,
    W: Fn(V) -> R + 'static,
{
    AnyViewBuilder::new(move || wrap(build()))
}

/// An untagged row builder is not selectable, so it fits a list selected by
/// any type and gives it nothing to select.
impl<T, F, V> ContentTags<T> for F
where
    F: Fn() -> V + 'static,
    V: View,
{
    type Presence = Untagged;
}

/// A row builder tagged with [`ViewExt::tag`](crate::ViewExt::tag) is
/// selected by its tag: `(|| text("...")).tag(value)`.
impl<S, T, F, V> ListContent<S> for TaggedView<T, F>
where
    T: 'static,
    F: Fn() -> V + 'static,
    V: View,
{
    type Row = V;

    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
        sink.push_tagged(wrapped_builder(self.content, wrap), self.tag, None);
    }
}

impl<T, F, V> ContentTags<T> for TaggedView<T, F>
where
    F: Fn() -> V + 'static,
    V: View,
{
    type Presence = Tagged;
}

/// A [`ForEach`] over a reactive collection contributes one row per item,
/// keyed and selected by the item's id. The rows follow the collection:
/// items it inserts, removes or moves are inserted, removed or moved in
/// place, and inside a [`super::Section`] the header opens whichever row
/// currently leads it.
impl<S, C, F, V> ListContent<S> for ForEach<C, F, V>
where
    C: Collection + Clone + 'static,
    C::Item: Clone,
    F: Fn(C::Item) -> V + 'static,
    V: View,
{
    type Row = V;

    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
        sink.push_rows(self, wrap);
    }
}

impl<C, F, V> ContentTags<C::Id> for ForEach<C, F, V>
where
    C: Collection,
    F: Fn(C::Item) -> V,
    V: View,
{
    type Presence = Tagged;
}

// ----------------------------------------------------------------------------
// Tuple impls (1..=15)
// ----------------------------------------------------------------------------
//
// A tuple's rows are its first element's rows, then the rest's: the row type
// is `OneOf2<first, rest>`, the rest being the same tuple without its first
// element, so every element keeps its own row type.

macro_rules! list_content_tuples {
    ($macro:ident) => {
        $macro!(T0);
        $macro!(T0, T1);
        $macro!(T0, T1, T2);
        $macro!(T0, T1, T2, T3);
        $macro!(T0, T1, T2, T3, T4);
        $macro!(T0, T1, T2, T3, T4, T5);
        $macro!(T0, T1, T2, T3, T4, T5, T6);
        $macro!(T0, T1, T2, T3, T4, T5, T6, T7);
        $macro!(T0, T1, T2, T3, T4, T5, T6, T7, T8);
        $macro!(T0, T1, T2, T3, T4, T5, T6, T7, T8, T9);
        $macro!(T0, T1, T2, T3, T4, T5, T6, T7, T8, T9, T10);
        $macro!(T0, T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11);
        $macro!(T0, T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12);
        $macro!(T0, T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13);
        $macro!(
            T0, T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14
        );
    };
}

macro_rules! impl_tuple_list_content {
    ($T:ident) => {
        impl<S, $T: ListContent<S>> ListContent<S> for ($T,) {
            type Row = $T::Row;

            fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
            where
                R: View,
                W: Fn(Self::Row) -> R + Clone + 'static,
            {
                self.0.collect_items(sink, wrap);
            }
        }

        impl<Tag, $T: ContentTags<Tag>> ContentTags<Tag> for ($T,) {
            type Presence = $T::Presence;
        }
    };
    ($First:ident, $($T:ident),+) => {
        #[allow(non_snake_case)]
        impl<S, $First: ListContent<S>, $($T: ListContent<S>),+> ListContent<S> for ($First, $($T,)+) {
            type Row = OneOf2<$First::Row, <($($T,)+) as ListContent<S>>::Row>;

            fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
            where
                R: View,
                W: Fn(Self::Row) -> R + Clone + 'static,
            {
                let ($First, $($T,)+) = self;
                $First.collect_items(sink, {
                    let wrap = wrap.clone();
                    move |row| wrap(OneOf2::A(row))
                });
                ($($T,)+).collect_items(sink, move |row| wrap(OneOf2::B(row)));
            }
        }

        impl<Tag, $First: ContentTags<Tag>, $($T: ContentTags<Tag>),+> ContentTags<Tag> for ($First, $($T,)+) {
            type Presence = any_tagged!(Tag; $First, $($T),+);
        }
    };
}

/// The [`TagPresence`] of a tuple of `$T`s selected by `$Tag`: [`Tagged`]
/// when any element is.
macro_rules! any_tagged {
    ($Tag:ident; $T:ident) => {
        <$T as ContentTags<$Tag>>::Presence
    };
    ($Tag:ident; $T:ident, $($rest:ident),+) => {
        <<$T as ContentTags<$Tag>>::Presence as TagPresence>::Or<any_tagged!($Tag; $($rest),+)>
    };
}

list_content_tuples!(impl_tuple_list_content);

// ============================================================================
// Row helpers
// ============================================================================

/// Visual layout chosen for a [`Row`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RowLayout {
    /// `label …………… value` on one line. Default for [`row`].
    Inline,
    /// Two-line layout: `label` on top, full-width `value` underneath.
    /// Default for [`detail_row`].
    Detail,
}

/// Builder produced by [`row`] / [`detail_row`].
///
/// Realized by each backend through [`ListRowConfig`] without adding extra
/// outer insets on top of the enclosing list's row padding, and exposes a
/// small fluent surface for the customizations callers need (value foreground
/// color, layout switch, deletability).
#[derive(Clone)]
pub struct Row<L> {
    label: Label<L>,
    value: Text,
    layout: RowLayout,
    value_color: Option<Color>,
    deletable: Option<bool>,
    on_delete: Option<StaticOnDelete>,
    swipe_actions: Option<super::ListRowSwipeActions>,
}

impl<L> core::fmt::Debug for Row<L> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Row")
            .field("layout", &self.layout)
            .field("has_value_color", &self.value_color.is_some())
            .field("deletable_override", &self.deletable)
            .field("has_delete_handler", &self.on_delete.is_some())
            .finish_non_exhaustive()
    }
}

impl<L> Row<L> {
    /// Switches this row to the two-line [`RowLayout::Detail`] layout, where
    /// the value renders below the label and stretches to the full row width.
    #[must_use]
    pub const fn detail(mut self) -> Self {
        self.layout = RowLayout::Detail;
        self
    }

    /// Switches this row back to the single-line [`RowLayout::Inline`] layout.
    #[must_use]
    pub const fn inline(mut self) -> Self {
        self.layout = RowLayout::Inline;
        self
    }

    /// Sets the foreground color applied to the value view.
    ///
    /// Accepts any [`IntoSignal<Color>`]: a constant colour, a theme token such
    /// as `Accent` or `MutedForeground`, or a reactive colour signal.
    #[must_use]
    pub fn value_color(mut self, color: impl IntoSignal<Color>) -> Self {
        self.value_color = Some(Color::from_signal(color));
        self
    }

    /// Attaches a delete handler to this static row, opting it in to deletion.
    ///
    /// Static rows are not deletable unless asked for through this method.
    #[must_use]
    pub fn on_delete<H, Args>(mut self, handler: H) -> Self
    where
        H: Handler<Args, ()>,
    {
        self.on_delete = Some(static_delete_action(handler));
        self
    }

    /// Overrides the deletability of this row when it has an [`Row::on_delete`]
    /// handler.
    #[must_use]
    pub const fn deletable(mut self, deletable: bool) -> Self {
        self.deletable = Some(deletable);
        self
    }

    /// Attaches custom swipe actions to `edge` of this static row.
    #[must_use]
    pub fn swipe_actions(
        mut self,
        edge: super::SwipeEdge,
        actions: impl super::IntoSwipeActions,
    ) -> Self {
        self.swipe_actions
            .get_or_insert_with(super::ListRowSwipeActions::default)
            .set_edge(edge, actions.into_swipe_actions());
        self
    }

    /// Makes the row selectable by `tag`: a list whose selection holds `tag`
    /// shows this row selected, and selecting the row writes `tag`.
    #[must_use]
    pub const fn tag<T>(self, tag: T) -> TaggedView<T, Self> {
        TaggedView { tag, content: self }
    }
}

impl<L: LabelKind> Row<L> {
    /// The row view the list builds whenever it realizes this one.
    fn build_content(&self) -> RowContent<L> {
        RowContent {
            label: self.label.clone(),
            value: self.value.clone(),
            layout: self.layout,
            value_color: self.value_color.clone(),
            deletable: self.deletable,
            swipe_actions: self.swipe_actions.clone(),
        }
    }
}

/// Resolved configuration passed to [`Backend`](waterui_core::backend::Backend)
/// for a key/value [`Row`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ListRowConfig<S> {
    label: ControlLabel<S>,
    value: Text,
    layout: RowLayout,
    value_color: Option<Color>,
}

impl<S> ListRowConfig<S> {
    /// Returns the row's label control.
    #[must_use]
    pub const fn label(&self) -> &ControlLabel<S> {
        &self.label
    }

    /// Returns the row's value text.
    #[must_use]
    pub const fn value(&self) -> &Text {
        &self.value
    }

    /// Returns the layout variant chosen for the row.
    #[must_use]
    pub const fn layout(&self) -> RowLayout {
        self.layout
    }

    /// Returns the optional foreground override for the value view.
    #[must_use]
    pub const fn value_color(&self) -> Option<&Color> {
        self.value_color.as_ref()
    }

    /// Deconstructs the configuration into its label, value, layout, and value color.
    pub fn into_parts(self) -> (ControlLabel<S>, Text, RowLayout, Option<Color>) {
        (self.label, self.value, self.layout, self.value_color)
    }
}

impl<S: 'static> MapSlots<S> for ListRowConfig<S> {
    type With<T: 'static> = ListRowConfig<T>;

    fn map_slots<T: 'static>(self, f: impl Fn(S) -> T + Clone + 'static) -> ListRowConfig<T> {
        ListRowConfig {
            label: self.label.map_slots(f),
            value: self.value,
            layout: self.layout,
            value_color: self.value_color,
        }
    }
}

impl<S: 'static> NativeView for ListRowConfig<S> {
    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Horizontal
    }
}

/// The content of a [`Row`]: its label and value laid out as its
/// [`RowLayout`] says.
#[derive(Debug, Clone)]
pub struct RowContent<L> {
    label: Label<L>,
    value: Text,
    layout: RowLayout,
    value_color: Option<Color>,
    deletable: Option<bool>,
    swipe_actions: Option<super::ListRowSwipeActions>,
}

impl<L: LabelKind> RowContent<L> {
    fn into_config<S: ChildSlot>(self, env: &Environment) -> ListRowConfig<S> {
        ListRowConfig {
            label: self.label.into_control_label::<S>(env),
            value: self.value,
            layout: self.layout,
            value_color: self.value_color,
        }
    }
}

impl<L: LabelKind> View for RowContent<L> {
    fn body(self, env: &Environment) -> impl View {
        let deletable = self.deletable;
        let swipe_actions = self.swipe_actions.clone();
        let native = Native::new(self.into_config::<AnyView>(env));
        if deletable.is_some() || swipe_actions.is_some() {
            let mut next_env = env.clone();
            if let Some(deletable) = deletable {
                next_env.insert(super::ListRowDeletable(deletable.into_computed()));
            }
            if let Some(swipe_actions) = swipe_actions {
                next_env.insert(swipe_actions);
            }
            OneOf2::A(waterui_core::Metadata::new(native, next_env))
        } else {
            OneOf2::B(native)
        }
    }

    fn dispatch<B: Backend>(self, backend: &mut B, env: &Environment, cx: B::Ctx) -> B::Output {
        let deletable = self.deletable;
        let swipe_actions = self.swipe_actions.clone();
        let config = self.into_config::<B::Slot>(env);
        if deletable.is_some() || swipe_actions.is_some() {
            let mut next_env = env.clone();
            if let Some(deletable) = deletable {
                next_env.insert(super::ListRowDeletable(deletable.into_computed()));
            }
            if let Some(swipe_actions) = swipe_actions {
                next_env.insert(swipe_actions);
            }
            waterui_core::Metadata::new(Native::new(config), next_env).dispatch(backend, env, cx)
        } else {
            backend.native(config, env, cx)
        }
    }
}

impl<S, L: LabelKind> ListContent<S> for Row<L> {
    type Row = RowContent<L>;

    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
        let on_delete = self.on_delete.clone();
        sink.push_row_with_delete(
            wrapped_builder(move || self.build_content(), wrap),
            on_delete,
        );
    }
}

/// An untagged [`Row`] is not selectable, so it fits a list selected by any
/// type and gives it nothing to select.
impl<T, L> ContentTags<T> for Row<L> {
    type Presence = Untagged;
}

/// A [`Row`] tagged with [`Row::tag`] is selected by its tag.
impl<S, T: 'static, L: LabelKind> ListContent<S> for TaggedView<T, Row<L>> {
    type Row = RowContent<L>;

    fn collect_items<R, W>(self, sink: &mut ListItemSink<R>, wrap: W)
    where
        R: View,
        W: Fn(Self::Row) -> R + Clone + 'static,
    {
        let row = self.content;
        let on_delete = row.on_delete.clone();
        sink.push_tagged(
            wrapped_builder(move || row.build_content(), wrap),
            self.tag,
            on_delete,
        );
    }
}

impl<T, L> ContentTags<T> for TaggedView<T, Row<L>> {
    type Presence = Tagged;
}

/// Builds a single-line key/value [`Row`].
///
/// The label uses [`IntoLabel`] so string literals enter the i18n pipeline
/// and accessibility tree as semantic labels (see
/// `components/controls/src/label.rs`); the value uses [`IntoText`] so it
/// participates in the same translation / styling story. Use
/// [`Row::value_color`] to tint the value with a theme token, and
/// [`Row::detail`] to switch to the multi-line layout used for free-form
/// payloads such as truncating timestamps or backtraces.
#[must_use]
pub fn row<M, L: IntoLabel<M>>(label: L, value: impl IntoText) -> Row<L::Kind> {
    Row {
        label: label.into_label(),
        value: value.into_text(),
        layout: RowLayout::Inline,
        value_color: None,
        deletable: None,
        on_delete: None,
        swipe_actions: None,
    }
}

/// Builds a two-line [`Row`] with the value stacked below the label and
/// stretched to the full row width. Equivalent to [`Row::detail`].
#[must_use]
pub fn detail_row<M, L: IntoLabel<M>>(label: L, value: impl IntoText) -> Row<L::Kind> {
    row(label, value).detail()
}
