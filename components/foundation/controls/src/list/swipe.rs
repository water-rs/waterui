//! Row-level swipe actions for [`List`](super::List) items.
//!
//! Swipe actions are semantic label + handler pairs attached to a row's
//! [`SwipeEdge::Leading`] or [`SwipeEdge::Trailing`] edge via
//! [`ViewExt::swipe_actions`](crate::list::SwipeActionsModifier) or
//! [`Row::swipe_actions`](super::Row::swipe_actions). Each action carries a
//! semantic label (text and optional icon), an optional background tint colour,
//! an optional [`ButtonRole`], and reactive enablement.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use nami::signal::IntoSignal;
use nami::{Binding, Computed, SignalExt as _};
use waterui_color::Color;
use waterui_core::backend::{Backend, ChildSlot};
use waterui_core::env::with;
use waterui_core::handler::{Handler, SharedAction};
use waterui_core::plugin::Plugin;
use waterui_core::{Environment, View};

use crate::button::ButtonRole;
use crate::label::{IntoLabel, Label, SemanticLabel};
use crate::slot::IconSlot;

/// The logical horizontal edge of a list row that reveals swipe actions.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SwipeEdge {
    /// Revealed by swiping toward the trailing edge (left-to-right in LTR).
    Leading,
    /// Revealed by swiping toward the leading edge (right-to-left in LTR).
    #[default]
    Trailing,
}

/// A single row-level swipe action: a semantic label (text + optional icon),
/// an action handler, optional tint colour, optional semantic role, and
/// reactive enablement.
#[derive(Clone)]
pub struct SwipeAction {
    label: Label<SemanticLabel>,
    action: SharedAction<()>,
    tint: Option<Color>,
    role: Option<ButtonRole>,
    enabled: Computed<bool>,
}

impl fmt::Debug for SwipeAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwipeAction")
            .field("label", &self.label)
            .field("has_tint", &self.tint.is_some())
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl SwipeAction {
    /// Creates a swipe action with `label` and `action`.
    ///
    /// Actions are enabled by default; chain [`Self::enabled`] or
    /// [`Self::disabled`] to bind reactive enablement.
    #[must_use]
    pub fn new<M, I, H, Args>(label: I, action: H) -> Self
    where
        I: IntoLabel<M>,
        H: Handler<Args, ()>,
    {
        Self {
            label: label.into_label().into_semantic(),
            action: SharedAction::new(action),
            tint: None,
            role: None,
            enabled: Computed::constant(true),
        }
    }

    /// Attaches an icon view to this action's label.
    #[must_use]
    pub fn icon<V: View + Clone>(mut self, icon: V) -> Self {
        self.label = self.label.icon(icon).into_semantic();
        self
    }

    /// Sets the background tint colour of this swipe action.
    #[must_use]
    pub fn tint(mut self, color: impl IntoSignal<Color>) -> Self {
        self.tint = Some(Color::from_signal(color));
        self
    }

    /// Sets the semantic role of this swipe action (for example
    /// [`ButtonRole::Destructive`]).
    #[must_use]
    pub const fn role(mut self, role: ButtonRole) -> Self {
        self.role = Some(role);
        self
    }

    /// Marks this swipe action as destructive (shorthand for
    /// `.role(ButtonRole::Destructive)`).
    #[must_use]
    pub const fn destructive(self) -> Self {
        self.role(ButtonRole::Destructive)
    }

    /// Controls whether this action is enabled and offered when the row is
    /// swiped. Accepts a `bool` or any reactive boolean signal.
    #[must_use]
    pub fn enabled(mut self, enabled: impl IntoSignal<bool>) -> Self {
        self.enabled = enabled.into_computed();
        self
    }

    /// Controls whether this action is disabled (the logical inverse of
    /// [`Self::enabled`]). Accepts a `bool` or any reactive boolean signal.
    #[must_use]
    pub fn disabled(mut self, disabled: impl IntoSignal<bool>) -> Self {
        self.enabled = disabled
            .into_computed()
            .map(|disabled| !disabled)
            .computed();
        self
    }

    /// The action's semantic label (title text and optional icon).
    #[must_use]
    pub const fn label(&self) -> &Label<SemanticLabel> {
        &self.label
    }

    /// The handler executed when the user taps or full-swipes this action.
    #[must_use]
    pub const fn action(&self) -> &SharedAction<()> {
        &self.action
    }

    /// Optional background tint colour for this action.
    #[must_use]
    pub const fn tint_color(&self) -> Option<&Color> {
        self.tint.as_ref()
    }

    /// Optional semantic role for this action.
    #[must_use]
    pub const fn button_role(&self) -> Option<ButtonRole> {
        self.role
    }

    /// Whether this action has [`ButtonRole::Destructive`].
    #[must_use]
    pub const fn is_destructive(&self) -> bool {
        matches!(self.role, Some(ButtonRole::Destructive))
    }

    /// Reactive enablement signal for this action.
    #[must_use]
    pub const fn is_enabled(&self) -> &Computed<bool> {
        &self.enabled
    }

    /// Lifts this action's optional icon into backend child slot `S`.
    #[must_use]
    pub fn icon_slot<S: ChildSlot>(&self) -> Option<IconSlot<S>> {
        self.label.icon_slot::<S>()
    }
}

/// Creates a [`SwipeAction`] from a semantic label and handler.
#[must_use]
pub fn swipe_action<M, I, H, Args>(label: I, action: H) -> SwipeAction
where
    I: IntoLabel<M>,
    H: Handler<Args, ()>,
{
    SwipeAction::new(label, action)
}

/// Swipe actions configured for one logical edge of a list row.
///
/// Actions are ordered starting closest to the swiped edge: `actions[0]` is
/// the full-swipe default action when [`Self::full_swipe_enabled`] is `true`.
#[derive(Clone, Debug)]
pub struct SwipeActions {
    actions: Computed<Vec<SwipeAction>>,
    allows_full_swipe: Computed<bool>,
}

impl SwipeActions {
    /// Creates an edge configuration whose actions come from `actions` (a
    /// constant list or a reactive signal) with full-swipe enabled by default.
    #[must_use]
    pub fn new(actions: impl IntoSignal<Vec<SwipeAction>>) -> Self {
        Self {
            actions: actions.into_computed(),
            allows_full_swipe: Computed::constant(true),
        }
    }

    /// Controls whether swiping past the full-swipe threshold automatically
    /// invokes the first enabled action on this edge.
    #[must_use]
    pub fn allows_full_swipe(mut self, allows: impl IntoSignal<bool>) -> Self {
        self.allows_full_swipe = allows.into_computed();
        self
    }

    /// Reactive list of swipe actions for this edge.
    #[must_use]
    pub const fn actions(&self) -> &Computed<Vec<SwipeAction>> {
        &self.actions
    }

    /// Reactive signal controlling whether full-swipe triggers the first
    /// enabled action.
    #[must_use]
    pub const fn full_swipe_enabled(&self) -> &Computed<bool> {
        &self.allows_full_swipe
    }
}

/// Values convertible into a [`SwipeActions`] configuration for one row edge.
pub trait IntoSwipeActions {
    /// Converts `self` into a [`SwipeActions`] edge configuration.
    #[must_use]
    fn into_swipe_actions(self) -> SwipeActions;
}

impl IntoSwipeActions for SwipeActions {
    fn into_swipe_actions(self) -> SwipeActions {
        self
    }
}

impl IntoSwipeActions for SwipeAction {
    fn into_swipe_actions(self) -> SwipeActions {
        SwipeActions::new(vec![self])
    }
}

impl IntoSwipeActions for Vec<SwipeAction> {
    fn into_swipe_actions(self) -> SwipeActions {
        SwipeActions::new(self)
    }
}

impl<const N: usize> IntoSwipeActions for [SwipeAction; N] {
    fn into_swipe_actions(self) -> SwipeActions {
        SwipeActions::new(Vec::from(self))
    }
}

impl IntoSwipeActions for Computed<Vec<SwipeAction>> {
    fn into_swipe_actions(self) -> SwipeActions {
        SwipeActions::new(self)
    }
}

impl IntoSwipeActions for Binding<Vec<SwipeAction>> {
    fn into_swipe_actions(self) -> SwipeActions {
        SwipeActions::new(self)
    }
}

/// Row-level swipe actions resolved from a list row's view environment.
///
/// Installed by [`SwipeActionsModifier`] (via `ViewExt::swipe_actions` or
/// [`Row::swipe_actions`](super::Row::swipe_actions)).
#[derive(Debug, Clone, Default)]
pub struct ListRowSwipeActions {
    leading: Option<SwipeActions>,
    trailing: Option<SwipeActions>,
}

impl Plugin for ListRowSwipeActions {}

impl ListRowSwipeActions {
    /// Returns the swipe actions configured for [`SwipeEdge::Leading`], if any.
    #[must_use]
    pub const fn leading(&self) -> Option<&SwipeActions> {
        self.leading.as_ref()
    }

    /// Returns the swipe actions configured for [`SwipeEdge::Trailing`], if any.
    #[must_use]
    pub const fn trailing(&self) -> Option<&SwipeActions> {
        self.trailing.as_ref()
    }

    /// Returns the swipe actions configured for `edge`, if any.
    #[must_use]
    pub const fn for_edge(&self, edge: SwipeEdge) -> Option<&SwipeActions> {
        match edge {
            SwipeEdge::Leading => self.leading.as_ref(),
            SwipeEdge::Trailing => self.trailing.as_ref(),
        }
    }

    /// Whether neither edge has swipe actions configured.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.leading.is_none() && self.trailing.is_none()
    }

    pub(crate) fn set_edge(&mut self, edge: SwipeEdge, actions: SwipeActions) {
        match edge {
            SwipeEdge::Leading => self.leading = Some(actions),
            SwipeEdge::Trailing => self.trailing = Some(actions),
        }
    }

    /// Merges `(edge, actions)` into any outer `ListRowSwipeActions` already in
    /// `env`, keeping outer calls authoritative when both specify the same edge
    /// while preserving opposite edges when chained.
    fn merge_from_env(env: &Environment, edge: SwipeEdge, actions: SwipeActions) -> Self {
        let mut merged = env.get::<Self>().cloned().unwrap_or_default();
        if merged.for_edge(edge).is_none() {
            merged.set_edge(edge, actions);
        }
        merged
    }
}

/// View wrapper that attaches row-level swipe actions to a list row's
/// environment while preserving swipe actions attached to the opposite edge.
#[derive(Debug, Clone)]
pub struct SwipeActionsModifier<V> {
    content: V,
    edge: SwipeEdge,
    actions: SwipeActions,
}

impl<V> SwipeActionsModifier<V> {
    /// Wraps `content` with swipe `actions` on `edge`.
    #[must_use]
    pub fn new(content: V, edge: SwipeEdge, actions: impl IntoSwipeActions) -> Self {
        Self {
            content,
            edge,
            actions: actions.into_swipe_actions(),
        }
    }
}

impl<V: View> View for SwipeActionsModifier<V> {
    fn body(self, env: &Environment) -> impl View {
        let merged = ListRowSwipeActions::merge_from_env(env, self.edge, self.actions);
        with(self.content, merged)
    }

    fn dispatch<B: Backend>(self, backend: &mut B, env: &Environment, cx: B::Ctx) -> B::Output {
        let merged = ListRowSwipeActions::merge_from_env(env, self.edge, self.actions);
        with(self.content, merged).dispatch(backend, env, cx)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use core::cell::Cell;

    use nami::{Binding, Signal as _};
    use waterui_core::backend::{Backend, ChildSlot};
    use waterui_core::metadata::MetadataKey;
    use waterui_core::view::hook::{HookList, HookableView};
    use waterui_core::{AnyView, Environment, Metadata, NativeView, View};

    use super::{
        ListRowSwipeActions, SwipeAction, SwipeActions, SwipeActionsModifier, SwipeEdge,
        swipe_action,
    };
    use crate::button::ButtonRole;

    type DeferredDispatch = alloc::boxed::Box<dyn FnOnce(&mut EnvCaptureBackend, &Environment)>;

    struct DeferredView(DeferredDispatch);

    impl ChildSlot for DeferredView {
        fn from_view<V: View>(view: V) -> Self {
            Self(alloc::boxed::Box::new(move |backend, env| {
                view.dispatch(backend, env, ());
            }))
        }
    }

    #[derive(Default)]
    struct EnvCaptureBackend {
        captured: Option<Environment>,
    }

    impl Backend for EnvCaptureBackend {
        type Output = ();
        type Ctx = ();
        type Slot = DeferredView;

        fn native<T: NativeView + 'static>(&mut self, _native: T, env: &Environment, (): ()) {
            self.captured = Some(env.clone());
        }

        fn metadata<K: MetadataKey>(
            &mut self,
            metadata: Metadata<K, Self::Slot>,
            env: &Environment,
            (): (),
        ) {
            let next_env = (&metadata.value as &dyn core::any::Any)
                .downcast_ref::<Environment>()
                .cloned()
                .unwrap_or_else(|| env.clone());
            (metadata.content.0)(self, &next_env);
        }

        fn erased(&mut self, _view: AnyView, env: &Environment, (): ()) {
            self.captured = Some(env.clone());
        }

        fn scoped<H: HookList, V: View>(&mut self, _hooks: H, view: V, env: &Environment, (): ()) {
            view.dispatch(self, env, ());
        }

        fn hookable<T: HookableView>(&mut self, _view: T, env: &Environment, (): ()) {
            self.captured = Some(env.clone());
        }
    }

    #[test]
    fn chaining_leading_and_trailing_edges_preserves_both() {
        let view = SwipeActionsModifier::new(
            SwipeActionsModifier::new((), SwipeEdge::Leading, swipe_action("Pin", || {})),
            SwipeEdge::Trailing,
            [
                swipe_action("Archive", || {}),
                swipe_action("Delete", || {}).destructive(),
            ],
        );

        let mut env = Environment::new();
        let mut backend = EnvCaptureBackend::default();
        view.dispatch(&mut backend, &env, ());
        let resolved = backend.captured.expect("captured env");
        let swipe = resolved
            .get::<ListRowSwipeActions>()
            .expect("ListRowSwipeActions installed");

        let leading = swipe.leading().expect("leading edge present");
        let trailing = swipe.trailing().expect("trailing edge present");
        assert_eq!(leading.actions().snapshot().len(), 1);
        assert_eq!(trailing.actions().snapshot().len(), 2);
        assert!(trailing.actions().snapshot()[1].is_destructive());
        assert_eq!(
            trailing.actions().snapshot()[1].button_role(),
            Some(ButtonRole::Destructive)
        );
        env.insert(swipe.clone());
    }

    #[test]
    fn outer_edge_wins_when_same_edge_is_chained() {
        let view = SwipeActionsModifier::new(
            SwipeActionsModifier::new((), SwipeEdge::Trailing, swipe_action("Old", || {})),
            SwipeEdge::Trailing,
            SwipeActions::new(vec![swipe_action("New", || {})]).allows_full_swipe(false),
        );

        let mut backend = EnvCaptureBackend::default();
        view.dispatch(&mut backend, &Environment::new(), ());
        let resolved = backend.captured.expect("captured env");
        let swipe = resolved
            .get::<ListRowSwipeActions>()
            .expect("ListRowSwipeActions installed");
        let trailing = swipe.trailing().expect("trailing edge");
        assert!(!trailing.full_swipe_enabled().snapshot());
        let actions = trailing.actions().snapshot();
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0]
                .label()
                .semantic_text()
                .resolve(&resolved)
                .into_content()
                .snapshot()
                .to_plain()
                .as_str(),
            "New"
        );
    }

    #[test]
    fn action_enablement_and_full_swipe_react_to_signals() {
        let enabled = Binding::bool(true);
        let full_swipe = Binding::bool(true);
        let fired = alloc::rc::Rc::new(Cell::new(0usize));

        let action = SwipeAction::new("Pin", {
            let fired = alloc::rc::Rc::clone(&fired);
            move || fired.set(fired.get() + 1)
        })
        .enabled(enabled.clone());
        let edge = SwipeActions::new(vec![action]).allows_full_swipe(full_swipe.clone());

        assert!(edge.full_swipe_enabled().snapshot());
        assert!(edge.actions().snapshot()[0].is_enabled().snapshot());

        enabled.set(false);
        full_swipe.set(false);
        assert!(!edge.full_swipe_enabled().snapshot());
        assert!(!edge.actions().snapshot()[0].is_enabled().snapshot());

        edge.actions().snapshot()[0]
            .action()
            .run(&Environment::new());
        assert_eq!(fired.get(), 1);
    }
}
