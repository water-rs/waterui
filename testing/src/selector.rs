use core::borrow::Borrow;
use core::marker::PhantomData;
use core::ops::Index;
#[cfg(feature = "harness")]
use core::time::Duration;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use accesskit::{Action as AccessibilityAction, ActionData as AccessibilityActionData};
#[cfg(feature = "harness")]
use hydrolysis::{AccessibilityActivationPointError, HeadlessRuntime};
use waterui_controls::input::ContentType;

use crate::app::SemanticApp;
#[cfg(feature = "harness")]
use crate::semantics::NodeBounds;
use crate::semantics::{CheckedState, NodeId, NodeSnapshot, Role};
use waterui_backend_core::offscreen::OffscreenSession;

/// Chainable semantic selector.
#[derive(Debug, Clone)]
pub struct Selector {
    role: Option<Role>,
    identifier: Option<String>,
    label_exact: Option<String>,
    label_contains: Option<String>,
    enabled: Option<bool>,
    selected: Option<bool>,
    checked: Option<CheckedState>,
    expanded: Option<bool>,
    busy: Option<bool>,
    value_exact: Option<String>,
    value_contains: Option<String>,
    placeholder_exact: Option<String>,
    placeholder_contains: Option<String>,
    hidden: Option<bool>,
    content_type: Option<ContentType>,
    scope: Option<QueryScope>,
}

impl Default for Selector {
    fn default() -> Self {
        Self::new()
    }
}

/// Defines the shared semantic filter methods once so [`Selector`] and
/// [`crate::Query`] stay identical in signatures, doc comments, and defaults.
macro_rules! define_selector_filters {
    (@selector $self:ident) => {
        define_selector_filters!(@dispatch selector, $self);
    };
    (@query $self:ident) => {
        define_selector_filters!(@dispatch query, $self);
    };
    (@dispatch $mode:ident, $self:ident) => {
        define_selector_filters!(
            @entries $mode, $self,
            {
                /// Restricts matches to an accessibility role.
                #[must_use]
                const fn role(role: Role) {
                    $self.role = Some(role);
                }
            },
            {
                /// Restricts matches to a stable automation identifier (`a11y_id`).
                #[must_use]
                fn identifier(identifier: impl Into<String>) {
                    $self.identifier = Some(identifier.into());
                }
            },
            {
                /// Restricts matches to an exact label.
                #[must_use]
                fn label(label: impl Into<String>) {
                    $self.label_exact = Some(label.into());
                }
            },
            {
                /// Restricts matches to labels containing text.
                #[must_use]
                fn label_contains(label: impl Into<String>) {
                    $self.label_contains = Some(label.into());
                }
            },
            {
                /// Restricts matches to descendants of `handle`.
                #[must_use]
                fn within<U>(handle: impl Borrow<ElementRef<U>>) {
                    $self.scope = Some(QueryScope::descendants(handle.borrow().clone().into_anchor()));
                }
            },
            {
                /// Restricts matches to direct children of `handle`.
                #[must_use]
                fn children_of<U>(handle: impl Borrow<ElementRef<U>>) {
                    $self.scope = Some(QueryScope::children(handle.borrow().clone().into_anchor()));
                }
            },
            {
                /// Restricts matches to an enabled state.
                #[must_use]
                const fn enabled(enabled: bool) {
                    $self.enabled = Some(enabled);
                }
            },
            {
                /// Restricts matches to a selected state.
                #[must_use]
                const fn selected(selected: bool) {
                    $self.selected = Some(selected);
                }
            },
            {
                /// Restricts matches to a checked state.
                #[must_use]
                const fn checked(checked: bool) {
                    $self.checked = Some(if checked {
                        CheckedState::True
                    } else {
                        CheckedState::False
                    });
                }
            },
            {
                /// Restricts matches to nodes with an indeterminate checked state.
                #[must_use]
                const fn mixed() {
                    $self.checked = Some(CheckedState::Mixed);
                }
            },
            {
                /// Restricts matches to an expanded state.
                #[must_use]
                const fn expanded(expanded: bool) {
                    $self.expanded = Some(expanded);
                }
            },
            {
                /// Restricts matches to nodes with the requested busy state.
                #[must_use]
                const fn busy(busy: bool) {
                    $self.busy = Some(busy);
                }
            },
            {
                /// Restricts matches to an exact value.
                #[must_use]
                fn value(value: impl Into<String>) {
                    $self.value_exact = Some(value.into());
                }
            },
            {
                /// Restricts matches to values containing text.
                #[must_use]
                fn value_contains(value: impl Into<String>) {
                    $self.value_contains = Some(value.into());
                }
            },
            {
                /// Restricts matches to an exact placeholder.
                #[must_use]
                fn placeholder(placeholder: impl Into<String>) {
                    $self.placeholder_exact = Some(placeholder.into());
                }
            },
            {
                /// Restricts matches to placeholders containing text.
                #[must_use]
                fn placeholder_contains(placeholder: impl Into<String>) {
                    $self.placeholder_contains = Some(placeholder.into());
                }
            },
            {
                /// Includes or excludes hidden nodes.
                #[must_use]
                const fn hidden(hidden: bool) {
                    $self.hidden = Some(hidden);
                }
            },
            {
                /// Restricts matches to a declared text-field content type.
                #[must_use]
                const fn content_type(content_type: ContentType) {
                    $self.content_type = Some(content_type);
                }
            }
        );
    };
    (@entries $mode:ident, $self:ident, $($item:tt),* $(,)?) => {
        $(define_selector_filters!(@one $mode, $self, $item);)*
    };
    (
        @one selector, $self:ident,
        {
            $(#[$meta:meta])*
            const fn $name:ident($($arg:ident : $ty:ty),* $(,)?) $body:block
        }
    ) => {
        $(#[$meta])*
        pub const fn $name(mut $self, $($arg : $ty),*) -> Self {
            $body
            $self
        }
    };
    (
        @one query, $self:ident,
        {
            $(#[$meta:meta])*
            const fn $name:ident($($arg:ident : $ty:ty),* $(,)?) $body:block
        }
    ) => {
        $(#[$meta])*
        pub fn $name(mut $self, $($arg : $ty),*) -> Self {
            $self.selector = $self.selector.$name($($arg),*);
            $self
        }
    };
    (
        @one selector, $self:ident,
        {
            $(#[$meta:meta])*
            fn $name:ident $(<$gen:ident>)? ($($arg:ident : $ty:ty),* $(,)?) $body:block
        }
    ) => {
        $(#[$meta])*
        pub fn $name $(<$gen>)? (mut $self, $($arg : $ty),*) -> Self {
            $body
            $self
        }
    };
    (
        @one query, $self:ident,
        {
            $(#[$meta:meta])*
            fn $name:ident $(<$gen:ident>)? ($($arg:ident : $ty:ty),* $(,)?) $body:block
        }
    ) => {
        $(#[$meta])*
        pub fn $name $(<$gen>)? (mut $self, $($arg : $ty),*) -> Self {
            $self.selector = $self.selector.$name($($arg),*);
            $self
        }
    };
}

pub(crate) use define_selector_filters;

impl Selector {
    /// Creates an empty semantic selector matching visible nodes.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            role: None,
            identifier: None,
            label_exact: None,
            label_contains: None,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            busy: None,
            value_exact: None,
            value_contains: None,
            placeholder_exact: None,
            placeholder_contains: None,
            hidden: Some(false),
            content_type: None,
            scope: None,
        }
    }

    define_selector_filters!(@selector self);

    #[must_use]
    pub(crate) const fn scope(&self) -> Option<&QueryScope> {
        self.scope.as_ref()
    }

    #[must_use]
    pub(crate) fn with_expected_value(mut self, value: String) -> Self {
        self.value_exact = Some(value);
        self
    }

    #[must_use]
    pub(crate) const fn excludes_hidden(&self) -> bool {
        matches!(self.hidden, Some(false))
    }

    #[must_use]
    pub(crate) fn candidate_score(&self, node: &NodeSnapshot) -> u32 {
        let mut score = 0u32;
        if let Some(role) = self.role
            && node.role().as_accesskit() == role.as_accesskit()
        {
            score += 4;
        }
        score += text_exact_score(self.identifier.as_deref(), node.identifier(), 8, 3, false);
        score += text_exact_score(self.label_exact.as_deref(), node.label(), 6, 3, true);
        score += text_contains_score(self.label_contains.as_deref(), node.label(), 5, 3);
        score += text_exact_score(self.value_exact.as_deref(), node.value(), 3, 1, false);
        score += text_contains_score(self.value_contains.as_deref(), node.value(), 2, 0);
        score += text_exact_score(
            self.placeholder_exact.as_deref(),
            node.placeholder(),
            3,
            1,
            false,
        );
        score += text_contains_score(
            self.placeholder_contains.as_deref(),
            node.placeholder(),
            2,
            0,
        );
        if self.content_type.is_some() && self.content_type == node.content_type() {
            score += 2;
        }
        score += u32::from(self.enabled == Some(node.enabled()));
        score += u32::from(self.selected == Some(node.selected()));
        score += u32::from(self.checked.is_some() && self.checked == node.checked_state());
        score += u32::from(self.expanded.is_some() && self.expanded == node.expanded());
        score += u32::from(self.busy == Some(node.busy()));
        score += u32::from(self.hidden == Some(true) && node.hidden());
        score
    }

    #[must_use]
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(role) = self.role {
            parts.push(format!("role={role:?}"));
        }
        if let Some(identifier) = self.identifier.as_deref() {
            parts.push(format!("identifier={identifier:?}"));
        }
        if let Some(label) = self.label_exact.as_deref() {
            parts.push(format!("label={label:?}"));
        }
        if let Some(label) = self.label_contains.as_deref() {
            parts.push(format!("label_contains={label:?}"));
        }
        if let Some(enabled) = self.enabled {
            parts.push(format!("enabled={enabled}"));
        }
        if let Some(selected) = self.selected {
            parts.push(format!("selected={selected}"));
        }
        if let Some(checked) = self.checked {
            parts.push(format!("checked={checked:?}"));
        }
        if let Some(expanded) = self.expanded {
            parts.push(format!("expanded={expanded}"));
        }
        if let Some(busy) = self.busy {
            parts.push(format!("busy={busy}"));
        }
        if let Some(value) = self.value_exact.as_deref() {
            parts.push(format!("value={value:?}"));
        }
        if let Some(value) = self.value_contains.as_deref() {
            parts.push(format!("value_contains={value:?}"));
        }
        if let Some(placeholder) = self.placeholder_exact.as_deref() {
            parts.push(format!("placeholder={placeholder:?}"));
        }
        if let Some(placeholder) = self.placeholder_contains.as_deref() {
            parts.push(format!("placeholder_contains={placeholder:?}"));
        }
        if let Some(hidden) = self.hidden {
            parts.push(format!("hidden={hidden}"));
        }
        if let Some(content_type) = self.content_type {
            parts.push(format!("content_type={content_type:?}"));
        }
        if let Some(scope) = self.scope() {
            parts.push(scope.describe());
        }
        format!("[{}]", parts.join(", "))
    }

    pub(crate) fn matches(&self, node: &NodeSnapshot) -> bool {
        if let Some(role) = self.role
            && node.role().as_accesskit() != role.as_accesskit()
        {
            return false;
        }

        if let Some(expected) = self.identifier.as_deref()
            && node.identifier() != Some(expected)
        {
            return false;
        }

        if let Some(expected) = self.label_exact.as_deref()
            && node.label() != Some(expected)
        {
            return false;
        }

        if let Some(expected) = self.label_contains.as_deref() {
            let Some(label) = node.label() else {
                return false;
            };
            if !label.contains(expected) {
                return false;
            }
        }

        if let Some(expected) = self.enabled
            && node.enabled() != expected
        {
            return false;
        }

        if let Some(expected) = self.selected
            && node.selected() != expected
        {
            return false;
        }

        if let Some(expected) = self.checked
            && node.checked_state() != Some(expected)
        {
            return false;
        }

        if let Some(expected) = self.expanded
            && node.expanded() != Some(expected)
        {
            return false;
        }

        if let Some(expected) = self.busy
            && node.busy() != expected
        {
            return false;
        }

        if let Some(expected) = self.value_exact.as_deref()
            && node.value() != Some(expected)
        {
            return false;
        }

        if let Some(expected) = self.value_contains.as_deref() {
            let Some(value) = node.value() else {
                return false;
            };
            if !value.contains(expected) {
                return false;
            }
        }

        if let Some(expected) = self.placeholder_exact.as_deref()
            && node.placeholder() != Some(expected)
        {
            return false;
        }

        if let Some(expected) = self.placeholder_contains.as_deref() {
            let Some(placeholder) = node.placeholder() else {
                return false;
            };
            if !placeholder.contains(expected) {
                return false;
            }
        }

        if let Some(expected) = self.hidden
            && node.hidden() != expected
        {
            return false;
        }

        if let Some(expected) = self.content_type
            && node.content_type() != Some(expected)
        {
            return false;
        }

        true
    }
}

/// The runtime-free identity and snapshot of a resolved element.
///
/// A `Selector` scopes to one of these through [`Selector::within`] /
/// [`Selector::children_of`], so the scope survives independent of which
/// runtime resolved the handle — the anchor only ever names a node, never
/// drives the runtime.
#[derive(Debug, Clone)]
pub struct ElementAnchor {
    pub(crate) node_id: NodeId,
    pub(crate) node: NodeSnapshot,
    pub(crate) revision: u64,
}

impl ElementAnchor {
    pub(crate) const fn new(node_id: NodeId, node: NodeSnapshot, revision: u64) -> Self {
        Self {
            node_id,
            node,
            revision,
        }
    }

    /// Returns the stable node id.
    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.node_id
    }

    #[must_use]
    pub(crate) fn debug_summary(&self) -> String {
        let mut summary = format!(
            "id={}, revision={}, role={:?}",
            self.node_id.as_u64(),
            self.revision,
            self.node.role()
        );
        if let Some(label) = self.node.label() {
            let _ = write!(summary, ", label={label:?}");
        }
        if let Some(value) = self.node.value() {
            let _ = write!(summary, ", value={value:?}");
        }
        let _ = write!(
            summary,
            ", enabled={}, hidden={}",
            self.node.enabled(),
            self.node.hidden()
        );
        summary
    }
}

/// Resolved element handle.
///
/// `R` is the runtime the handle was resolved from — `SemanticRuntime` for a
/// style-free [`SemanticApp`], `HeadlessRuntime` for a rendered one. The
/// parameter is what splits the surface: accessibility actions exist on every
/// `ElementRef`, while the geometry and pointer methods exist only on
/// `ElementRef<HeadlessRuntime>` — a semantic element has no `bounds()`.
pub struct SessionElementRef<R> {
    pub(crate) node_id: NodeId,
    pub(crate) node: NodeSnapshot,
    pub(crate) revision: u64,
    marker: PhantomData<fn() -> R>,
}

/// Resolved element handle.
#[cfg(feature = "harness")]
pub type ElementRef<R = hydrolysis::SemanticRuntime> = SessionElementRef<R>;
/// Resolved element handle.
#[cfg(not(feature = "harness"))]
pub type ElementRef<R> = SessionElementRef<R>;

impl<R> Clone for SessionElementRef<R> {
    fn clone(&self) -> Self {
        Self::new(self.node_id, self.node.clone(), self.revision)
    }
}

impl<R> core::fmt::Debug for ElementRef<R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ElementRef")
            .field("node_id", &self.node_id)
            .field("node", &self.node)
            .field("revision", &self.revision)
            .finish()
    }
}

impl<R> ElementRef<R> {
    pub(crate) const fn new(node_id: NodeId, node: NodeSnapshot, revision: u64) -> Self {
        Self {
            node_id,
            node,
            revision,
            marker: PhantomData,
        }
    }

    /// Returns the stable node id.
    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.node_id
    }

    /// Returns the node snapshot captured when this handle was resolved.
    #[must_use]
    pub const fn node(&self) -> &NodeSnapshot {
        &self.node
    }

    #[must_use]
    pub(crate) fn anchor(&self) -> ElementAnchor {
        ElementAnchor::new(self.node_id, self.node.clone(), self.revision)
    }

    #[must_use]
    pub(crate) fn into_anchor(self) -> ElementAnchor {
        ElementAnchor::new(self.node_id, self.node, self.revision)
    }

    #[must_use]
    pub(crate) fn debug_summary(&self) -> String {
        self.anchor().debug_summary()
    }
}

fn text_exact_score(
    expected: Option<&str>,
    actual: Option<&str>,
    exact_points: u32,
    partial_points: u32,
    case_insensitive: bool,
) -> u32 {
    let (Some(expected), Some(actual)) = (expected, actual) else {
        return 0;
    };
    if actual == expected {
        exact_points
    } else if expected.is_empty() || actual.is_empty() {
        0
    } else if case_insensitive && actual.eq_ignore_ascii_case(expected) {
        exact_points.saturating_sub(1)
    } else if actual.contains(expected) || expected.contains(actual) {
        partial_points
    } else {
        0
    }
}

fn text_contains_score(
    expected: Option<&str>,
    actual: Option<&str>,
    exact_points: u32,
    insensitive_points: u32,
) -> u32 {
    let (Some(expected), Some(actual)) = (expected, actual) else {
        return 0;
    };
    if expected.is_empty() || actual.is_empty() {
        return 0;
    }
    if actual.contains(expected) {
        exact_points
    } else if insensitive_points > 0
        && actual
            .to_ascii_lowercase()
            .contains(&expected.to_ascii_lowercase())
    {
        insensitive_points
    } else {
        0
    }
}

#[must_use]
pub fn format_candidate(node: &NodeSnapshot) -> String {
    let mut out = format!("{:?}", node.role().as_accesskit());
    if let Some(label) = node.label() {
        let _ = write!(out, " {label:?}");
    }
    if let Some(identifier) = node.identifier() {
        let _ = write!(out, " id={identifier:?}");
    }
    if let Some(value) = node.value() {
        let _ = write!(out, " value={value:?}");
    }
    if let Some(placeholder) = node.placeholder() {
        let _ = write!(out, " placeholder={placeholder:?}");
    }
    if !node.enabled() {
        out.push_str(" enabled=false");
    }
    if node.selected() {
        out.push_str(" selected=true");
    }
    if let Some(checked) = node.checked_state() {
        let _ = write!(out, " checked={checked:?}");
    }
    if let Some(expanded) = node.expanded() {
        let _ = write!(out, " expanded={expanded}");
    }
    if node.busy() {
        out.push_str(" busy=true");
    }
    if node.hidden() {
        out.push_str(" hidden=true");
    }
    out
}

/// The semantic surface every element handle exposes: accessibility actions.
impl<R: OffscreenSession> ElementRef<R> {
    #[track_caller]
    fn perform_simple_action(
        &self,
        app: &mut SemanticApp<R>,
        context: &str,
        action: AccessibilityAction,
    ) {
        app.assert_current_element(self, context);
        app.perform_action_expect(self.node_id, action, None);
    }

    /// Performs a click/tap action.
    #[track_caller]
    pub fn tap(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "tap", AccessibilityAction::Click);
    }

    /// Requests accessibility focus on the element.
    #[track_caller]
    pub fn focus(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "focus", AccessibilityAction::Focus);
    }

    /// Sets textual value on editable controls.
    #[track_caller]
    pub fn set_text(&self, app: &mut SemanticApp<R>, value: impl Into<String>) {
        app.assert_current_element(self, "set_text");
        app.perform_action_expect(
            self.node_id,
            AccessibilityAction::SetValue,
            Some(AccessibilityActionData::Value(
                value.into().into_boxed_str(),
            )),
        );
    }

    /// Increments current value for slider/stepper-like controls.
    #[track_caller]
    pub fn increment(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "increment", AccessibilityAction::Increment);
    }

    /// Decrements current value for slider/stepper-like controls.
    #[track_caller]
    pub fn decrement(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "decrement", AccessibilityAction::Decrement);
    }

    /// Scrolls down when supported by the node.
    #[track_caller]
    pub fn scroll_down(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "scroll_down", AccessibilityAction::ScrollDown);
    }

    /// Scrolls up when supported by the node.
    #[track_caller]
    pub fn scroll_up(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "scroll_up", AccessibilityAction::ScrollUp);
    }

    /// Scrolls left when supported by the node.
    #[track_caller]
    pub fn scroll_left(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "scroll_left", AccessibilityAction::ScrollLeft);
    }

    /// Scrolls right when supported by the node.
    #[track_caller]
    pub fn scroll_right(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "scroll_right", AccessibilityAction::ScrollRight);
    }

    /// Scrolls enclosing containers to bring this element into view.
    #[track_caller]
    pub fn scroll_into_view(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "scroll_into_view", AccessibilityAction::ScrollIntoView);
    }

    /// Expands a collapsible node.
    #[track_caller]
    pub fn expand(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "expand", AccessibilityAction::Expand);
    }

    /// Collapses an expanded node.
    #[track_caller]
    pub fn collapse(&self, app: &mut SemanticApp<R>) {
        self.perform_simple_action(app, "collapse", AccessibilityAction::Collapse);
    }
}

/// Converts a single-axis scroll distance (positive = forward along the axis)
/// into the wheel delta `(dx, dy)` consumed by `SemanticApp::scroll_at`.
#[cfg(feature = "harness")]
#[track_caller]
pub fn scroll_delta_for_axis(axis: waterui::layout::scroll::Axis, delta: f32) -> (f32, f32) {
    assert!(
        delta.is_finite(),
        "waterui-testing scroll_by delta must be finite, got {delta}"
    );
    match axis {
        waterui::layout::scroll::Axis::Horizontal => (-delta, 0.0),
        waterui::layout::scroll::Axis::Vertical => (0.0, -delta),
        waterui::layout::scroll::Axis::All => panic!(
            "waterui-testing scroll_by requires Axis::Horizontal or Axis::Vertical, got Axis::All"
        ),
        other => panic!("waterui-testing scroll_by does not support scroll axis {other:?}"),
    }
}

/// Asserts normalized element coordinates are finite and inside `[0, 1]`.
#[cfg(feature = "harness")]
#[track_caller]
fn assert_normalized(normalized_x: f32, normalized_y: f32) {
    assert!(
        normalized_x.is_finite() && normalized_y.is_finite(),
        "waterui-testing normalized coordinates must be finite"
    );
    assert!(
        (0.0..=1.0).contains(&normalized_x) && (0.0..=1.0).contains(&normalized_y),
        "waterui-testing normalized coordinates must be within [0, 1]"
    );
}

/// The geometry and pointer surface only a rendered session's elements
/// expose.
///
/// Every pointer method resolves its point through the element's clip
/// chain and the window bounds — the spot a real pointer could reach —
/// never against the raw logical bounds, which may lie under a clip.
#[cfg(feature = "harness")]
impl ElementRef<HeadlessRuntime> {
    /// Resolves normalized coordinates to the point a pointer can reach on
    /// the element: the fraction inside its interaction owner's region,
    /// projected through the owner's clip chain and the window bounds.
    ///
    /// # Panics
    ///
    /// Panics if either coordinate is non-finite or outside `[0, 1]`, or
    /// when no reachable point exists — a fully clipped element reports
    /// itself as not visible instead of touching whatever lies under the
    /// clip.
    #[track_caller]
    pub(crate) fn pointer_point(
        &self,
        app: &SemanticApp<HeadlessRuntime>,
        op: &str,
        normalized_x: f32,
        normalized_y: f32,
    ) -> (f32, f32) {
        assert_normalized(normalized_x, normalized_y);
        app.activation_point(self.node_id, normalized_x, normalized_y)
            .unwrap_or_else(|error| {
                panic!(
                    "waterui-testing {op} cannot reach element {}: {}",
                    self.debug_summary(),
                    match error {
                        AccessibilityActivationPointError::EmptyFragment => {
                            "the target is not visible: its clip chain and the window bounds leave no pointer-reachable fragment"
                                .to_owned()
                        }
                        other => other.to_string(),
                    },
                )
            })
    }
    /// Returns node bounds.
    ///
    /// # Panics
    ///
    /// Panics if the accessibility node does not expose bounds.
    #[must_use]
    #[track_caller]
    pub fn bounds(&self) -> NodeBounds {
        self.node.bounds().unwrap_or_else(|| {
            panic!(
                "waterui-testing element {} is missing accessibility bounds",
                self.node_id.as_u64()
            )
        })
    }

    /// Returns the element center point.
    #[must_use]
    #[track_caller]
    pub fn center(&self) -> (f32, f32) {
        self.bounds().center()
    }

    /// Returns a point inside the element from normalized coordinates.
    ///
    /// # Panics
    ///
    /// Panics if either coordinate is non-finite or outside `[0, 1]`.
    #[must_use]
    #[track_caller]
    pub fn normalized_point(&self, normalized_x: f32, normalized_y: f32) -> (f32, f32) {
        assert_normalized(normalized_x, normalized_y);
        let bounds = self.bounds();
        (
            bounds.width().mul_add(normalized_x, bounds.x()),
            bounds.height().mul_add(normalized_y, bounds.y()),
        )
    }

    /// Performs a pointer tap at the provided normalized coordinates.
    ///
    /// The point resolves against the element's interaction owner projected
    /// through its clip chain and the window, so a tap on a partly visible
    /// element lands inside its visible fragment.
    ///
    /// # Panics
    ///
    /// Panics if either coordinate is non-finite or outside `[0, 1]`, or
    /// when no reachable point exists — a fully clipped element reports
    /// itself as not visible instead of dead-tapping inside the clip.
    #[track_caller]
    pub fn tap_at(
        &self,
        app: &mut SemanticApp<HeadlessRuntime>,
        normalized_x: f32,
        normalized_y: f32,
    ) {
        app.assert_current_element(self, "tap_at");
        let (x, y) = self.pointer_point(app, "tap_at", normalized_x, normalized_y);
        app.tap_at(x, y);
    }

    /// Performs a long press held for `duration` at the element's reachable
    /// center.
    ///
    /// # Panics
    ///
    /// Panics when no reachable point exists — a fully clipped element
    /// reports itself as not visible instead of pressing inside the clip.
    #[track_caller]
    pub fn long_press(&self, app: &mut SemanticApp<HeadlessRuntime>, duration: Duration) {
        app.assert_current_element(self, "long_press");
        let (x, y) = self.pointer_point(app, "long_press", 0.5, 0.5);
        app.long_press_at(x, y, duration);
    }

    /// Performs a long press held for `duration` at the provided normalized
    /// coordinates inside the element's visible fragment.
    ///
    /// # Panics
    ///
    /// Panics if either coordinate is non-finite or outside `[0, 1]`, or
    /// when no reachable point exists.
    #[track_caller]
    pub fn long_press_at(
        &self,
        app: &mut SemanticApp<HeadlessRuntime>,
        normalized_x: f32,
        normalized_y: f32,
        duration: Duration,
    ) {
        app.assert_current_element(self, "long_press_at");
        let (x, y) = self.pointer_point(app, "long_press_at", normalized_x, normalized_y);
        app.long_press_at(x, y, duration);
    }

    /// Performs a secondary (right-button) click at the element's reachable
    /// center.
    ///
    /// # Panics
    ///
    /// Panics when no reachable point exists — a fully clipped element
    /// reports itself as not visible instead of clicking inside the clip.
    #[track_caller]
    pub fn secondary_click(&self, app: &mut SemanticApp<HeadlessRuntime>) {
        app.assert_current_element(self, "secondary_click");
        let (x, y) = self.pointer_point(app, "secondary_click", 0.5, 0.5);
        app.secondary_click_at(x, y);
    }

    /// Performs a secondary (right-button) click at the provided normalized
    /// coordinates inside the element's visible fragment.
    ///
    /// # Panics
    ///
    /// Panics if either coordinate is non-finite or outside `[0, 1]`, or
    /// when no reachable point exists.
    #[track_caller]
    pub fn secondary_click_at(
        &self,
        app: &mut SemanticApp<HeadlessRuntime>,
        normalized_x: f32,
        normalized_y: f32,
    ) {
        app.assert_current_element(self, "secondary_click_at");
        let (x, y) = self.pointer_point(app, "secondary_click_at", normalized_x, normalized_y);
        app.secondary_click_at(x, y);
    }

    /// Moves hover to the point a pointer can reach at the element's
    /// center.
    ///
    /// # Panics
    ///
    /// Panics when no reachable point exists — a fully clipped element
    /// reports itself as not visible instead of hovering under the clip.
    #[track_caller]
    pub fn hover(&self, app: &mut SemanticApp<HeadlessRuntime>) {
        app.assert_current_element(self, "hover");
        let (x, y) = self.pointer_point(app, "hover", 0.5, 0.5);
        app.hover_at(x, y);
    }

    /// Moves hover to the provided normalized coordinates within the
    /// element, resolved against the fragment a pointer can reach.
    ///
    /// # Panics
    ///
    /// Panics if either coordinate is non-finite or outside `[0, 1]`, or
    /// when no reachable point exists — a fully clipped element reports
    /// itself as not visible instead of hovering under the clip.
    #[track_caller]
    pub fn hover_at(
        &self,
        app: &mut SemanticApp<HeadlessRuntime>,
        normalized_x: f32,
        normalized_y: f32,
    ) {
        app.assert_current_element(self, "hover_at");
        let (x, y) = self.pointer_point(app, "hover_at", normalized_x, normalized_y);
        app.hover_at(x, y);
    }

    /// Drags from the element center by the provided delta.
    #[track_caller]
    pub fn drag_by(&self, app: &mut SemanticApp<HeadlessRuntime>, dx: f32, dy: f32) {
        self.drag_by_with(app, dx, dy, crate::app::DragOptions::default());
    }

    /// Drags from the element center by a delta with step/timing control.
    ///
    /// The start point resolves against the fragment a pointer can reach,
    /// so a drag begun on a partly visible element presses inside it.
    ///
    /// # Panics
    ///
    /// Panics when no reachable start point exists — a fully clipped
    /// element reports itself as not visible instead of pressing under
    /// the clip.
    #[track_caller]
    pub fn drag_by_with(
        &self,
        app: &mut SemanticApp<HeadlessRuntime>,
        dx: f32,
        dy: f32,
        options: crate::app::DragOptions,
    ) {
        app.assert_current_element(self, "drag_by");
        let (x, y) = self.pointer_point(app, "drag_by", 0.5, 0.5);
        app.drag_from_to_with(x, y, x + dx, y + dy, options);
    }

    /// Drags between two normalized coordinates within the element, each
    /// resolved against the fragment a pointer can reach.
    ///
    /// # Panics
    ///
    /// Panics if a coordinate is non-finite or outside `[0, 1]`, or when
    /// no reachable point exists — a fully clipped element reports itself
    /// as not visible instead of pressing under the clip.
    #[track_caller]
    pub fn drag_between(
        &self,
        app: &mut SemanticApp<HeadlessRuntime>,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
    ) {
        app.assert_current_element(self, "drag_between");
        let (start_x, start_y) = self.pointer_point(app, "drag_between", from_x, from_y);
        let (end_x, end_y) = self.pointer_point(app, "drag_between", to_x, to_y);
        app.drag_from_to(start_x, start_y, end_x, end_y);
    }

    /// Applies a magnification gesture centered on the element, at the
    /// point a pointer can reach.
    ///
    /// # Panics
    ///
    /// Panics when no reachable point exists — a fully clipped element
    /// reports itself as not visible instead of magnifying under the
    /// clip.
    #[track_caller]
    pub fn magnify(&self, app: &mut SemanticApp<HeadlessRuntime>, factor: f32) {
        app.assert_current_element(self, "magnify");
        let (x, y) = self.pointer_point(app, "magnify", 0.5, 0.5);
        app.magnify_at(x, y, factor);
    }

    /// Scrolls the element at its reachable center along `axis` by `delta`
    /// logical points (positive scrolls forward along the axis; negative
    /// scrolls backward) and settles.
    ///
    /// # Panics
    ///
    /// Panics if `delta` is non-finite, `axis` is [`Axis::All`](waterui::layout::scroll::Axis::All),
    /// or the element has no pointer-reachable visible fragment.
    #[track_caller]
    pub fn scroll_by(
        &self,
        app: &mut SemanticApp<HeadlessRuntime>,
        axis: waterui::layout::scroll::Axis,
        delta: f32,
    ) {
        app.assert_current_element(self, "scroll_by");
        let (dx, dy) = scroll_delta_for_axis(axis, delta);
        let (x, y) = self.pointer_point(app, "scroll_by", 0.5, 0.5);
        app.scroll_at(x, y, dx, dy, false);
    }
}

/// A collection of resolved elements.
pub struct SessionElementSet<R> {
    elements: Vec<ElementRef<R>>,
    by_id: BTreeMap<NodeId, usize>,
}

/// A collection of resolved elements.
#[cfg(feature = "harness")]
pub type ElementSet<R = hydrolysis::SemanticRuntime> = SessionElementSet<R>;
/// A collection of resolved elements.
#[cfg(not(feature = "harness"))]
pub type ElementSet<R> = SessionElementSet<R>;

impl<R> core::fmt::Debug for SessionElementSet<R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ElementSet")
            .field("len", &self.elements.len())
            .finish_non_exhaustive()
    }
}

impl<R> Clone for ElementSet<R> {
    fn clone(&self) -> Self {
        Self {
            elements: self.elements.clone(),
            by_id: self.by_id.clone(),
        }
    }
}

impl<R> Default for ElementSet<R> {
    fn default() -> Self {
        Self {
            elements: Vec::new(),
            by_id: BTreeMap::new(),
        }
    }
}

impl<R> ElementSet<R> {
    pub(crate) fn new(elements: Vec<ElementRef<R>>) -> Self {
        let by_id = elements
            .iter()
            .enumerate()
            .map(|(idx, element)| (element.node_id, idx))
            .collect();
        Self { elements, by_id }
    }

    /// Returns the number of resolved elements.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.elements.len()
    }

    /// Returns whether the set contains no elements.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// Iterates over resolved elements.
    pub fn iter(&self) -> impl Iterator<Item = &ElementRef<R>> {
        self.elements.iter()
    }

    #[must_use]
    pub(crate) fn debug_summary(&self, limit: usize) -> String {
        if self.elements.is_empty() {
            return String::from("none");
        }
        let mut entries = self
            .elements
            .iter()
            .take(limit.max(1))
            .map(ElementRef::debug_summary)
            .collect::<Vec<_>>();
        if self.elements.len() > entries.len() {
            entries.push(format!("... {} more", self.elements.len() - entries.len()));
        }
        entries.join(" | ")
    }
}

impl<R> Index<usize> for ElementSet<R> {
    type Output = ElementRef<R>;

    #[track_caller]
    fn index(&self, index: usize) -> &Self::Output {
        self.elements.get(index).unwrap_or_else(|| {
            panic!(
                "waterui-testing element index {index} out of bounds (len={})",
                self.elements.len()
            )
        })
    }
}

impl<R> Index<NodeId> for ElementSet<R> {
    type Output = ElementRef<R>;

    #[track_caller]
    fn index(&self, index: NodeId) -> &Self::Output {
        let Some(position) = self.by_id.get(&index) else {
            panic!(
                "waterui-testing element id {} is not part of this result set",
                index.as_u64()
            );
        };
        &self.elements[*position]
    }
}

#[derive(Debug, Clone)]
pub struct QueryScope {
    relation: ScopeRelation,
    handle: ElementAnchor,
}

impl QueryScope {
    const fn descendants(handle: ElementAnchor) -> Self {
        Self {
            relation: ScopeRelation::Descendants,
            handle,
        }
    }

    const fn children(handle: ElementAnchor) -> Self {
        Self {
            relation: ScopeRelation::Children,
            handle,
        }
    }

    pub(crate) const fn relation(&self) -> ScopeRelation {
        self.relation
    }

    pub(crate) const fn handle(&self) -> &ElementAnchor {
        &self.handle
    }

    fn describe(&self) -> String {
        let relation = match self.relation {
            ScopeRelation::Descendants => "within",
            ScopeRelation::Children => "children_of",
        };
        format!("{relation}=({})", self.handle.debug_summary())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeRelation {
    Descendants,
    Children,
}
