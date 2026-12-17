//! `<For>`: a dynamic set of views, reconciled by identity.
//!
//! A child position whose *membership* changes is a collection, never a
//! watched subtree: a `ForEach` over a reactive collection patches the items
//! that moved, arrived or left, while replacing the subtree would tear down
//! every item's state on every change. That is why this module exists at all,
//! and why `<For>` is not built on the reactive child slot.
//!
//! Identity is the whole mechanism, so it has to survive the boundary. A
//! JavaScript object's referential identity does not: an object crosses as
//! data, and Rust sees a copy. `by` is therefore required for anything but a
//! primitive item, and its absence is an error naming the fix rather than a
//! reconciliation that quietly treats two equal-looking rows as one.

use core::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use nami::collection::{Collection as NamiCollection, SignalCollection};
use nami::{Binding, Computed, Signal, SignalExt as _};
use suiteki::Str;
use waterui_core::dynamic::DynamicHandler;
use waterui_core::id::Identifiable;
use waterui_core::layout::{Alignment, HorizontalAlignment, VerticalAlignment};
use waterui_core::views::ForEach;
use waterui_core::{AnyView, Dynamic, Environment, Metadata, Retain, View};
use waterui_layout::stack::{HStack, VStack, ZStack};

use waterui_controls::list::{List, ListDelete, ListMove, Section};
use waterui_text::Text;

use crate::catalog::{ListAttributes, SectionAttributes, TextContent};
use waterui_ts::engine::{JsError, JsFunction, JsValue};

use super::control_flow::Branch;
use waterui_ts::{Bridge, ScopeOwner, WeakBridge};

/// The identity of one item, as `by` or the item itself answered it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemKey {
    /// A boolean key.
    Bool(bool),
    /// An integer key, from a `bigint` or a whole `number`.
    Integer(i64),
    /// A fractional key, by its bit pattern, so two keys are the same key
    /// exactly when JavaScript says the numbers are.
    Number(u64),
    /// A string key.
    Text(Str),
}

impl core::fmt::Display for ItemKey {
    /// The key as the author wrote it, for the error two equal keys raise.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Bool(value) => write!(f, "{value}"),
            Self::Integer(value) => write!(f, "{value}"),
            Self::Number(bits) => write!(f, "{}", f64::from_bits(*bits)),
            Self::Text(value) => write!(f, "`{value}`"),
        }
    }
}

impl Identifiable for ItemKey {
    type Id = Self;

    fn id(&self) -> Self::Id {
        self.clone()
    }
}

/// The `f64` values that are exactly an `i64`: whole, and inside ±2^63.
///
/// The bound is what keeps a large number a number. `1e21` and `2e21` are both
/// whole and both far past `i64::MAX`, so a cast saturates them — to the same
/// `i64::MAX` — and two rows JavaScript tells apart would arrive here as one
/// key, which reads as an authoring mistake nobody made. Outside this range a
/// number keeps its bits instead, which is what [`ItemKey::Number`] already
/// does for a fraction.
const INTEGER_KEYS: core::ops::Range<f64> =
    -9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0;

impl ItemKey {
    /// The key a value carries, or an error explaining what has to be given
    /// instead.
    fn of(value: &JsValue, keyed: bool) -> Result<Self, JsError> {
        match value {
            JsValue::Bool(value) => Ok(Self::Bool(*value)),
            JsValue::BigInt(_) => value
                .as_i64()
                .map(Self::Integer)
                .ok_or_else(|| JsError::conversion("a key past the range of a 64-bit integer")),
            // Infinities and `NaN` are outside the range, so they take the
            // same path a fraction does and keep their bits.
            JsValue::Number(number) => {
                Ok(if INTEGER_KEYS.contains(number) && number.fract() == 0.0 {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "the value is whole and inside the i64 range, so the cast is exact"
                    )]
                    Self::Integer(*number as i64)
                } else {
                    Self::Number(number.to_bits())
                })
            }
            JsValue::String(text) => Ok(Self::Text(Str::from(text.clone()))),
            other if keyed => Err(JsError::conversion(format!(
                "<For by={{…}}> answered {}, which cannot be a key: return a string, a number, \
                 a bigint or a boolean",
                waterui_ts::kind_of(other)
            ))),
            other => Err(JsError::conversion(format!(
                "<For each={{…}}> was given items of {}, whose identity cannot cross into the \
                 native side: an object crosses as data, so two references Rust sees are two \
                 values. Give <For> a `by` that answers a stable key",
                waterui_ts::kind_of(other)
            ))),
        }
    }
}

/// One item: the value the render callback receives, its live index, and the
/// branch it built.
struct Item {
    /// The item as JavaScript last sent it.
    value: JsValue,
    /// The item's position, which a move updates in place.
    index: Binding<u32>,
    /// The accessor the render callback was handed for that position.
    accessor: JsValue,
    /// The branch this item is currently presented through, disposed when the
    /// item leaves or is replaced on update.
    branch: Option<Branch>,
    /// The dynamic view slot presenting this item's current branch once realized.
    slot: Option<DynamicHandler<AnyView>>,
    /// The index accessor this item exported into JavaScript.
    ///
    /// The item owns it rather than the mount: a list that churns adds and
    /// removes rows for as long as it is on screen, and exports that belonged
    /// to the mount's scope would accumulate one signal and one cell per
    /// departed row until the whole module was disposed. What the item's
    /// *render callback* exports belongs to the [`Branch`] it built, which is
    /// shorter-lived still — an item realized again replaces its branch.
    #[expect(
        dead_code,
        reason = "the scope is held, not read: what the item exported lives exactly as long as it"
    )]
    exports: ScopeOwner,
}

/// Everything one `<For>` owns.
struct EachState {
    bridge: WeakBridge,
    render: JsFunction,
    by: Option<JsFunction>,
    items: RefCell<BTreeMap<ItemKey, Item>>,
}

impl EachState {
    /// The key of one item, through `by` when there is one.
    fn key(&self, bridge: &Bridge, value: &JsValue) -> Result<ItemKey, JsError> {
        match &self.by {
            Some(by) => ItemKey::of(&bridge.call(by, core::slice::from_ref(value))?, true),
            None => ItemKey::of(value, false),
        }
    }

    /// Takes one snapshot of the list: new keys gain an item, retained keys
    /// learn their new index and re-render in place when their item value
    /// changed, and departed keys lose theirs — which disposes the branch they
    /// were presented through.
    fn reconcile(&self, bridge: &Bridge, snapshot: &[JsValue]) -> Result<Vec<ItemKey>, JsError> {
        let mut entries: Vec<(ItemKey, u32, &JsValue)> = Vec::with_capacity(snapshot.len());
        let mut keys: Vec<ItemKey> = Vec::with_capacity(snapshot.len());
        for (position, value) in snapshot.iter().enumerate() {
            let key = self.key(bridge, value)?;
            if keys.contains(&key) {
                return Err(JsError::conversion(format!(
                    "two items of this <For> have the key {key}. A key is what tells one row from \
                     another, so two rows sharing one is a list that cannot be reconciled: give \
                     `by` something unique, or make the items themselves distinct"
                )));
            }
            let index = u32::try_from(position).map_err(|_| {
                JsError::conversion("a <For> list longer than a 32-bit index can address")
            })?;
            keys.push(key.clone());
            entries.push((key, index, value));
        }

        // Export index accessors for new keys before mutating `self.items`, so
        // an export error leaves the current rows intact and no `RefCell`
        // borrow spans a bridge call.
        let mut new_items: Vec<(ItemKey, Item)> = Vec::new();
        for &(ref key, index, value) in &entries {
            if self.items.borrow().contains_key(key) {
                continue;
            }
            let binding = Binding::container(index);
            // The scope is opened around this item's export and closed again
            // straight away, so nothing else lands in it; what it owns lives as
            // long as the item does and is released with it. The render
            // callback runs later and under the branch's own scope.
            let scope = bridge.open_scope();
            let accessor = bridge.export_computed(&binding.computed())?;
            new_items.push((
                key.clone(),
                Item {
                    value: value.clone(),
                    index: binding,
                    accessor,
                    branch: None,
                    slot: None,
                    exports: scope.close(),
                },
            ));
        }

        let (departed, rerender) = {
            let mut items = self.items.borrow_mut();
            let mut rerender: Vec<(ItemKey, JsValue, JsValue, DynamicHandler<AnyView>)> =
                Vec::new();
            for (key, index, value) in entries {
                if let Some(item) = items.get_mut(&key) {
                    item.index.set(index);
                    if item.value != *value {
                        item.value = value.clone();
                        if let Some(slot) = item.slot.clone() {
                            rerender.push((key, value.clone(), item.accessor.clone(), slot));
                        }
                    }
                }
            }
            for (key, item) in new_items {
                items.insert(key, item);
            }
            let mut departed: Vec<Item> = Vec::new();
            for (key, item) in core::mem::take(&mut *items) {
                if keys.contains(&key) {
                    items.insert(key, item);
                } else {
                    departed.push(item);
                }
            }
            (departed, rerender)
        };
        drop(departed);

        for (key, value, accessor, slot) in rerender {
            match Branch::render(bridge, &self.render, &[value, accessor]) {
                Ok((view, branch)) => {
                    let old_branch = self
                        .items
                        .borrow_mut()
                        .get_mut(&key)
                        .and_then(|item| item.branch.replace(branch));
                    drop(old_branch);
                    slot.set(view);
                }
                Err(error) => waterui_core::contract_violation!(
                    "a <For> item could not be rendered, so it keeps its last view: {error}"
                ),
            }
        }
        Ok(keys)
    }

    /// Renders one item into a fresh `Dynamic` slot, replacing whatever branch
    /// it had.
    fn realize(&self, key: &ItemKey) -> Result<AnyView, JsError> {
        let bridge = self.bridge.upgrade().ok_or_else(|| {
            JsError::new(
                "Error",
                "a <For> item was realized after the TypeScript runtime was dropped",
            )
        })?;
        // The borrow is released before JavaScript runs: a render callback
        // reaches back into the host, and a live borrow would meet it there.
        let arguments = {
            let items = self.items.borrow();
            let item = items.get(key).ok_or_else(|| {
                JsError::new("Error", "a <For> item was realized after it left the list")
            })?;
            [item.value.clone(), item.accessor.clone()]
        };
        let (view, branch) = Branch::render(&bridge, &self.render, &arguments)?;
        let (handler, dynamic) = Dynamic::new();
        handler.set(view);
        let old_branch = self.items.borrow_mut().get_mut(key).and_then(|item| {
            item.slot = Some(handler);
            item.branch.replace(branch)
        });
        drop(old_branch);
        Ok(AnyView::new(dynamic))
    }
}

/// One item's view, rendered when the collection realizes that position.
pub(super) struct ItemView {
    state: Rc<EachState>,
    key: ItemKey,
}

impl View for ItemView {
    fn body(self, _env: &Environment) -> impl View {
        self.state.realize(&self.key).unwrap_or_else(|error| {
            waterui_core::contract_violation!(
                "a <For> item could not be rendered, so it renders nothing: {error}"
            );
            AnyView::default()
        })
    }
}

/// The collection `<For>` evaluates to.
///
/// Standing on its own it is a vertical stack of its items, the layout
/// `vstack(ForEach…)` gives them. Written as a stack's only child it becomes
/// that stack's content instead, so `<HStack><For …/></HStack>` lays the same
/// items out in a row — which is the Rust model exactly: a stack is either
/// fixed or lazy, and a `<For>` beside other children is its own stack, as
/// `vstack((text, vstack(for_each)))` would be.
pub struct Collection {
    state: Rc<EachState>,
    keys: Binding<Vec<ItemKey>>,
    /// The watch that keeps `keys` in step with the list JavaScript holds.
    guard: Rc<dyn core::any::Any>,
}

impl Collection {
    /// Keeps the reconciliation watch alive for as long as the view is.
    fn retain(&self) -> Retain {
        Retain::new(Rc::clone(&self.guard))
    }

    /// The reactive key list a stack watches.
    fn keys(&self) -> SignalCollection<Binding<Vec<ItemKey>>> {
        SignalCollection::new(self.keys.clone())
    }

    /// The generator a stack's `for_each` takes, over the same state.
    fn items(&self) -> Box<dyn Fn(ItemKey) -> ItemView> {
        let state = Rc::clone(&self.state);
        Box::new(move |key| ItemView {
            state: Rc::clone(&state),
            key,
        })
    }
}

impl View for Collection {
    /// On its own, a collection is the vertical stack of its items.
    fn body(self, _env: &Environment) -> impl View {
        into_vstack(&self, HorizontalAlignment::Center, None)
    }
}

/// A vertical stack over a collection.
pub fn into_vstack(
    collection: &Collection,
    alignment: HorizontalAlignment,
    spacing: Option<Computed<f32>>,
) -> AnyView {
    let mut stack = VStack::for_each(collection.keys(), collection.items()).alignment(alignment);
    if let Some(spacing) = spacing {
        stack = stack.spacing(spacing);
    }
    AnyView::new(Metadata::new(stack, collection.retain()))
}

type SectionRows = Vec<
    ForEach<SignalCollection<Binding<Vec<ItemKey>>>, Box<dyn Fn(ItemKey) -> ItemView>, ItemView>,
>;

/// The concrete sectioned [`List`] type produced by [`into_sectioned_list`].
#[cfg(test)]
pub(super) type SectionedList =
    List<waterui_controls::list::ContentRows<Vec<Section<SectionRows>>, ItemView>>;

/// A `<Section>` carried from JSX into `<List>`, paired with the `<For>`
/// guards that keep its reactive item lists subscribed.
pub struct ScriptSection {
    section: Section<SectionRows>,
    retains: Vec<Retain>,
}

/// Builds a [`ScriptSection`] from `<Section>` attributes and `<For>` children.
///
/// # Errors
///
/// Returns [`JsError`] when any child is not a `<For>` collection.
pub fn into_section(
    attributes: SectionAttributes,
    children: Vec<AnyView>,
) -> Result<ScriptSection, JsError> {
    let (title, footer, expanded) = attributes.into_parts();
    let mut for_eaches = Vec::with_capacity(children.len());
    let mut retains = Vec::with_capacity(children.len());
    for child in children {
        match child.downcast::<Collection>() {
            Ok(collection) => {
                for_eaches.push(ForEach::new(collection.keys(), collection.items()));
                retains.push(collection.retain());
            }
            Err(_) => {
                return Err(JsError::conversion(
                    "<Section> takes <For each={…}> children. A list realizes rows again \
                     whenever it needs them — after a scroll recycles them, after an edit — and \
                     a view written straight into a section can be realized only once, so the \
                     rows come from <For each={…}>, which renders each one on demand",
                ));
            }
        }
    }
    let section = title.map_or_else(Section::unlabeled, |title| {
        Section::new(Text::new(TextContent::flatten_computed(&title)))
    });
    let section = match footer {
        Some(footer) => section.footer(Text::new(TextContent::flatten_computed(&footer))),
        None => section,
    };
    let section = match expanded {
        Some(expanded) => section.expanded(&expanded),
        None => section,
    };
    Ok(ScriptSection {
        section: section.content(for_eaches),
        retains,
    })
}

/// Builds a sectioned native [`List`] from carried [`ScriptSection`] values.
///
/// # Errors
///
/// Returns [`JsError`] when list-wide `onDelete` or `onMove` handlers are
/// attached to a sectioned list.
pub fn into_sectioned_list(
    sections: Vec<ScriptSection>,
    attributes: ListAttributes,
) -> Result<AnyView, JsError> {
    let (editing, on_delete, on_move) = attributes.into_parts();
    if on_delete.is_some() || on_move.is_some() {
        return Err(JsError::conversion(
            "<List> with <Section> children does not support list-level `onDelete` or `onMove`",
        ));
    }
    let mut retains = Vec::new();
    let list_sections: Vec<_> = sections
        .into_iter()
        .map(|entry| {
            retains.extend(entry.retains);
            entry.section
        })
        .collect();
    let list = List::content(list_sections);
    let retain = Retain::new(retains);
    match editing {
        Some(editing) => Ok(AnyView::new(Metadata::new(list.editing(editing), retain))),
        None => Ok(AnyView::new(Metadata::new(list, retain))),
    }
}

/// A native list over a collection.
///
/// Every item is a row, so membership changes reach the backend as row
/// insertions and removals rather than as a rebuilt list — which is what
/// `List::new(ForEach…)` gives a Rust author.
pub fn into_list(collection: &Collection, attributes: ListAttributes) -> AnyView {
    let list = List::new(ForEach::new(collection.keys(), collection.items()));
    let (editing, on_delete, on_move) = attributes.into_parts();
    if editing.is_none() && on_delete.is_none() && on_move.is_none() {
        return AnyView::new(Metadata::new(list, collection.retain()));
    }
    // A list that names a handler but not `editing` takes the `false` a plain
    // Rust list carries: the handler is wired and the controls it enables stay
    // out of the way until edit mode is on.
    let mut list = list.editing(editing.unwrap_or_else(|| Computed::new(false)));
    if let Some(action) = on_delete {
        let keys = collection.keys();
        list = list.on_delete(move |ListDelete(key): ListDelete<ItemKey>| {
            let Some(index) = keys.with_range(.., |items| {
                items.iter().position(|candidate| candidate == &key)
            }) else {
                return;
            };
            action.call((row_index(index),));
        });
    }
    if let Some(action) = on_move {
        list = list.on_move(move |ListMove(movement): ListMove<ItemKey>| {
            action.call((row_index(movement.from()), row_index(movement.to())));
        });
    }
    AnyView::new(Metadata::new(list, collection.retain()))
}

/// A row's index as JavaScript receives it.
///
/// A `<For>` refuses a list longer than a 32-bit index can address when it
/// reconciles it, so every index a list can report is one — and `u32` is what
/// crosses as a `number`, where `usize` would cross as a `bigint` and make
/// `onDelete` take one for no reason.
fn row_index(index: usize) -> u32 {
    u32::try_from(index).expect("a <For> refuses a list longer than a 32-bit index can address")
}

/// Builds the collection `<For each={…}>` evaluates to.
///
/// # Errors
///
/// Returns [`JsError`] when the list cannot be materialized, when an item has
/// no key, or when an index accessor cannot be exported.
pub fn each(
    bridge: &Bridge,
    items: &JsValue,
    render: &JsFunction,
    by: Option<&JsFunction>,
) -> Result<AnyView, JsError> {
    let source: Computed<Vec<JsValue>> = bridge.materialize_computed(items)?;
    let state = Rc::new(EachState {
        bridge: bridge.downgrade(),
        render: render.clone(),
        by: by.cloned(),
        items: RefCell::new(BTreeMap::new()),
    });

    let keys = Binding::container(state.reconcile(bridge, &source.snapshot())?);
    let guard = source.watch({
        let state = Rc::clone(&state);
        let bridge = bridge.downgrade();
        let keys = keys.clone();
        move |context| {
            let Some(bridge) = bridge.upgrade() else {
                return;
            };
            match state.reconcile(&bridge, &context.into_value()) {
                Ok(next) => keys.set(next),
                Err(error) => waterui_core::contract_violation!(
                    "a <For> list could not be reconciled, so it keeps its last rows: {error}"
                ),
            }
        }
    });

    // The list signal is retained beside its guard: a watch registration does
    // not keep what it watches alive, and this signal owns the JavaScript
    // subscription that announces membership changes.
    Ok(AnyView::new(Collection {
        state,
        keys,
        guard: Rc::new((guard, source)),
    }))
}

/// The stack axis a spliced collection belongs to, for the stacks that take
/// one as their only child.
pub enum Spliced {
    /// The stack's content is this collection.
    Lazy(Collection),
    /// The stack's content is a fixed list of views.
    Fixed(Vec<AnyView>),
}

/// Whether a stack's children are one collection, which becomes the stack's
/// own lazy content, or a fixed list.
pub fn splice(children: Vec<AnyView>) -> Spliced {
    let mut children = children;
    if children.len() == 1 {
        match children.remove(0).downcast::<Collection>() {
            Ok(collection) => return Spliced::Lazy(*collection),
            Err(view) => children.push(view),
        }
    }
    Spliced::Fixed(children)
}

/// A horizontal stack over a collection.
pub fn into_hstack(
    collection: &Collection,
    alignment: VerticalAlignment,
    spacing: Option<Computed<f32>>,
) -> AnyView {
    let mut stack = HStack::for_each(collection.keys(), collection.items()).alignment(alignment);
    if let Some(spacing) = spacing {
        stack = stack.spacing(spacing);
    }
    AnyView::new(Metadata::new(stack, collection.retain()))
}

/// A depth stack over a collection.
pub fn into_zstack(collection: &Collection, alignment: Alignment) -> AnyView {
    let stack = ZStack::for_each(collection.keys(), collection.items()).alignment(alignment);
    AnyView::new(Metadata::new(stack, collection.retain()))
}
