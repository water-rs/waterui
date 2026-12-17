use core::ops::Index;
use std::collections::BTreeMap;

use accesskit::{
    Action as AccessibilityAction, Node as AccessibilityNode, NodeId as AccessibilityNodeId,
    Rect as AccessibilityRect, Role as AccessibilityRole, Toggled as AccessibilityToggled,
    TreeUpdate as AccessibilityTreeUpdate,
};
use waterui_controls::input::ContentType;
use waterui_controls::toggle::ToggleStyle;

use crate::driver::AccessibilityContentTypes;

use crate::selector::{ScopeRelation, Selector};

/// The accessibility actions probed on every node when a snapshot is taken.
///
/// This is the set of actions external drivers (for example the MCP session in
/// `waterui-mcp`) can dispatch.
const PROBED_ACTIONS: [AccessibilityAction; 13] = [
    AccessibilityAction::Click,
    AccessibilityAction::Focus,
    AccessibilityAction::SetValue,
    AccessibilityAction::Increment,
    AccessibilityAction::Decrement,
    AccessibilityAction::ReplaceSelectedText,
    AccessibilityAction::Expand,
    AccessibilityAction::Collapse,
    AccessibilityAction::ScrollDown,
    AccessibilityAction::ScrollUp,
    AccessibilityAction::ScrollLeft,
    AccessibilityAction::ScrollRight,
    AccessibilityAction::ScrollIntoView,
];

/// Stable role wrapper exposed by the testing API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Role(AccessibilityRole);

impl Role {
    /// Button role.
    pub const BUTTON: Self = Self(AccessibilityRole::Button);
    /// Static label role.
    pub const LABEL: Self = Self(AccessibilityRole::Label);
    /// Editable text input role.
    pub const TEXT_INPUT: Self = Self(AccessibilityRole::TextInput);
    /// Secure text input role.
    pub const PASSWORD_INPUT: Self = Self(AccessibilityRole::PasswordInput);
    /// Checkbox role.
    pub const CHECKBOX: Self = Self(AccessibilityRole::CheckBox);
    /// Switch role.
    pub const SWITCH: Self = Self(AccessibilityRole::Switch);
    /// Slider role.
    pub const SLIDER: Self = Self(AccessibilityRole::Slider);
    /// Draggable split divider role.
    pub const SPLITTER: Self = Self(AccessibilityRole::Splitter);
    /// Image role.
    pub const IMAGE: Self = Self(AccessibilityRole::Image);
    /// Scroll view role.
    pub const SCROLL_VIEW: Self = Self(AccessibilityRole::ScrollView);
    /// List role.
    pub const LIST: Self = Self(AccessibilityRole::List);
    /// List item role.
    pub const LIST_ITEM: Self = Self(AccessibilityRole::ListItem);
    /// Tab role.
    pub const TAB: Self = Self(AccessibilityRole::Tab);
    /// Tab list role.
    pub const TAB_LIST: Self = Self(AccessibilityRole::TabList);
    /// Combo box role.
    pub const COMBOBOX: Self = Self(AccessibilityRole::ComboBox);
    /// Selectable option role.
    pub const OPTION: Self = Self(AccessibilityRole::ListBoxOption);
    /// Multiline text input role.
    pub const MULTILINE_TEXT_INPUT: Self = Self(AccessibilityRole::MultilineTextInput);
    /// Link role.
    pub const LINK: Self = Self(AccessibilityRole::Link);
    /// Section heading role.
    pub const HEADER: Self = Self(AccessibilityRole::Header);
    /// Section footer role.
    pub const FOOTER: Self = Self(AccessibilityRole::Footer);
    /// Progress indicator role.
    pub const PROGRESS_INDICATOR: Self = Self(AccessibilityRole::ProgressIndicator);
    /// Stepper / spin button role.
    pub const SPIN_BUTTON: Self = Self(AccessibilityRole::SpinButton);
    /// Radio button role.
    pub const RADIO_BUTTON: Self = Self(AccessibilityRole::RadioButton);
    /// Menu role.
    pub const MENU: Self = Self(AccessibilityRole::Menu);
    /// Menu bar role.
    pub const MENU_BAR: Self = Self(AccessibilityRole::MenuBar);
    /// Menu item role.
    pub const MENU_ITEM: Self = Self(AccessibilityRole::MenuItem);
    /// Checkbox-style menu item role.
    pub const MENU_ITEM_CHECKBOX: Self = Self(AccessibilityRole::MenuItemCheckBox);
    /// Radio-style menu item role.
    pub const MENU_ITEM_RADIO: Self = Self(AccessibilityRole::MenuItemRadio);
    /// Tab panel role.
    pub const TAB_PANEL: Self = Self(AccessibilityRole::TabPanel);
    /// Table role.
    pub const TABLE: Self = Self(AccessibilityRole::Table);
    /// Table cell role.
    pub const CELL: Self = Self(AccessibilityRole::Cell);
    /// Column header role.
    pub const COLUMN_HEADER: Self = Self(AccessibilityRole::ColumnHeader);
    /// Logical grouping role.
    pub const GROUP: Self = Self(AccessibilityRole::Group);
    /// Modal dialog role.
    pub const DIALOG: Self = Self(AccessibilityRole::Dialog);
    /// Window root role.
    pub const WINDOW: Self = Self(AccessibilityRole::Window);
    /// Main landmark role.
    pub const MAIN: Self = Self(AccessibilityRole::Main);
    /// Navigation landmark role.
    pub const NAVIGATION: Self = Self(AccessibilityRole::Navigation);
    /// Search landmark role.
    pub const SEARCH: Self = Self(AccessibilityRole::Search);
    /// Article role.
    pub const ARTICLE: Self = Self(AccessibilityRole::Article);
    /// Section role.
    pub const SECTION: Self = Self(AccessibilityRole::Section);

    /// Wraps any AccessKit role, covering roles without a named constant.
    #[must_use]
    pub const fn new(role: AccessibilityRole) -> Self {
        Self(role)
    }

    /// The role a toggle of `style` reports: [`Self::SWITCH`] for a switch,
    /// [`Self::CHECKBOX`] for a checkbox.
    ///
    /// `waterui-testing` drives the Hydrolysis backend, whose default toggle
    /// style is [`ToggleStyle::Switch`], so
    /// `Role::toggle(ToggleStyle::Automatic)` maps to [`Self::SWITCH`].
    ///
    /// # Panics
    ///
    /// When `style` is a variant this testing crate does not know.
    #[must_use]
    pub const fn toggle(style: ToggleStyle) -> Self {
        match style {
            ToggleStyle::Automatic | ToggleStyle::Switch => Self::SWITCH,
            ToggleStyle::Checkbox => Self::CHECKBOX,
            _ => panic!("waterui-testing has no role for this ToggleStyle"),
        }
    }

    /// The underlying AccessKit role.
    #[must_use]
    pub const fn as_accesskit(self) -> AccessibilityRole {
        self.0
    }
}

/// Semantic checked state exposed by a checkable accessibility node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed tri-state (unchecked, checked, mixed) mirroring the accessibility checked state"
)]
pub enum CheckedState {
    /// The node is not checked.
    False,
    /// The node is checked.
    True,
    /// The node is indeterminate or represents a mixed selection.
    Mixed,
}

impl From<AccessibilityRole> for Role {
    fn from(role: AccessibilityRole) -> Self {
        Self(role)
    }
}

/// Stable node identifier wrapper exposed by the testing API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(AccessibilityNodeId);

impl NodeId {
    /// Returns the numeric AccessKit node id.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0.0
    }

    pub(crate) const fn as_accesskit(self) -> AccessibilityNodeId {
        self.0
    }
}

impl From<AccessibilityNodeId> for NodeId {
    fn from(value: AccessibilityNodeId) -> Self {
        Self(value)
    }
}

/// Stable node bounds wrapper exposed by the testing API.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeBounds {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl NodeBounds {
    /// Creates node bounds from x/y origin and width/height.
    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Returns the x origin.
    #[must_use]
    pub const fn x(self) -> f32 {
        self.x
    }

    /// Returns the y origin.
    #[must_use]
    pub const fn y(self) -> f32 {
        self.y
    }

    /// Returns the width.
    #[must_use]
    pub const fn width(self) -> f32 {
        self.width
    }

    /// Returns the height.
    #[must_use]
    pub const fn height(self) -> f32 {
        self.height
    }

    /// Returns the center point.
    #[must_use]
    pub const fn center(self) -> (f32, f32) {
        (
            self.width.mul_add(0.5, self.x),
            self.height.mul_add(0.5, self.y),
        )
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "waterui-testing exposes f32 logical coordinates for pointer synthesis"
)]
fn accesskit_rect_to_node_bounds(rect: AccessibilityRect) -> NodeBounds {
    NodeBounds::new(
        rect.x0 as f32,
        rect.y0 as f32,
        (rect.x1 - rect.x0) as f32,
        (rect.y1 - rect.y0) as f32,
    )
}

/// Immutable accessibility node snapshot used by assertions and queries.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors independent accessibility attributes reported by the platform tree"
)]
pub struct NodeSnapshot {
    pub(crate) id: NodeId,
    pub(crate) role: Role,
    pub(crate) label: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) identifier: Option<String>,
    pub(crate) value: Option<String>,
    pub(crate) placeholder: Option<String>,
    pub(crate) bounds: Option<NodeBounds>,
    pub(crate) enabled: bool,
    pub(crate) selected: bool,
    pub(crate) checked: Option<CheckedState>,
    pub(crate) expanded: Option<bool>,
    pub(crate) busy: bool,
    pub(crate) invalid: bool,
    pub(crate) error_message: Option<String>,
    pub(crate) hidden: bool,
    pub(crate) children: Vec<NodeId>,
    pub(crate) actions: Vec<AccessibilityAction>,
    pub(crate) scroll_x: Option<f64>,
    pub(crate) scroll_y: Option<f64>,
    pub(crate) content_type: Option<ContentType>,
}

impl NodeSnapshot {
    /// Returns the node id.
    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.id
    }

    /// Returns the accessibility role.
    #[must_use]
    pub const fn role(&self) -> Role {
        self.role
    }

    /// Returns the accessibility label, if any.
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// Returns the accessibility description, if any.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Returns the stable automation identifier (`a11y_id`), if any.
    #[must_use]
    pub fn identifier(&self) -> Option<&str> {
        self.identifier.as_deref()
    }

    /// Returns the accessibility value, if any.
    #[must_use]
    pub fn value(&self) -> Option<&str> {
        self.value.as_deref()
    }

    /// Returns the placeholder text the node publishes, if any.
    ///
    /// A `TextField` prompt reaches the tree as the node's placeholder — the
    /// `aria-placeholder` semantic — so an empty field still announces what it
    /// expects. It is separate from the value: the field's own text stays in
    /// [`Self::value`].
    #[must_use]
    pub fn placeholder(&self) -> Option<&str> {
        self.placeholder.as_deref()
    }

    /// Returns whether the node is enabled.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Returns whether the node is selected.
    #[must_use]
    pub const fn selected(&self) -> bool {
        self.selected
    }

    /// Returns the checked state, if applicable.
    #[must_use]
    pub const fn checked(&self) -> Option<bool> {
        match self.checked_state() {
            Some(CheckedState::False) => Some(false),
            Some(CheckedState::True) => Some(true),
            Some(CheckedState::Mixed) | None => None,
        }
    }

    /// Returns the complete checked state, preserving an indeterminate value.
    #[must_use]
    pub const fn checked_state(&self) -> Option<CheckedState> {
        self.checked
    }

    /// Returns the expanded state, if applicable.
    #[must_use]
    pub const fn expanded(&self) -> Option<bool> {
        self.expanded
    }

    /// Returns whether the node reports that it is busy.
    #[must_use]
    pub const fn busy(&self) -> bool {
        self.busy
    }

    /// Returns whether the node reports an invalid value.
    #[must_use]
    pub const fn invalid(&self) -> bool {
        self.invalid
    }

    /// Returns the validation error message associated with this node, if any.
    #[must_use]
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// Returns node bounds, if present.
    #[must_use]
    pub const fn bounds(&self) -> Option<NodeBounds> {
        self.bounds
    }

    /// Returns whether the node is hidden.
    #[must_use]
    pub const fn hidden(&self) -> bool {
        self.hidden
    }

    /// Returns child node ids.
    #[must_use]
    pub fn children(&self) -> &[NodeId] {
        &self.children
    }

    /// Accessibility actions the node reported support for at capture time.
    ///
    /// Probed against a fixed list — the actions the `act` tool in
    /// `waterui-mcp` can dispatch, plus `ScrollIntoView`.
    #[must_use]
    pub fn actions(&self) -> &[AccessibilityAction] {
        &self.actions
    }

    /// Returns whether the node advertises support for scrolling down.
    #[must_use]
    pub fn supports_scroll_down(&self) -> bool {
        self.actions.contains(&AccessibilityAction::ScrollDown)
    }

    /// Returns whether the node advertises support for scrolling up.
    #[must_use]
    pub fn supports_scroll_up(&self) -> bool {
        self.actions.contains(&AccessibilityAction::ScrollUp)
    }

    /// Returns whether the node advertises support for scrolling left.
    #[must_use]
    pub fn supports_scroll_left(&self) -> bool {
        self.actions.contains(&AccessibilityAction::ScrollLeft)
    }

    /// Returns whether the node advertises support for scrolling right.
    #[must_use]
    pub fn supports_scroll_right(&self) -> bool {
        self.actions.contains(&AccessibilityAction::ScrollRight)
    }

    /// Returns whether the node advertises support for scrolling into view.
    #[must_use]
    pub fn supports_scroll_into_view(&self) -> bool {
        self.actions.contains(&AccessibilityAction::ScrollIntoView)
    }

    /// Returns the horizontal scroll offset the node reported, in the
    /// coordinate space the backend exposes — a semantic list reports row
    /// units — or `None` when the node reports no scroll position.
    #[must_use]
    pub const fn scroll_x(&self) -> Option<f64> {
        self.scroll_x
    }

    /// Returns the vertical scroll offset the node reported, in the same
    /// units as [`Self::scroll_x`].
    #[must_use]
    pub const fn scroll_y(&self) -> Option<f64> {
        self.scroll_y
    }

    /// The content type the text field declared for autofill, if any.
    ///
    /// The value travels beside the accessibility tree — `accesskit` has no
    /// node property for it — so it is read from the publish's typed map,
    /// not from the node.
    #[must_use]
    pub const fn content_type(&self) -> Option<ContentType> {
        self.content_type
    }

    fn from_accesskit(
        id: AccessibilityNodeId,
        node: &AccessibilityNode,
        content_type: Option<ContentType>,
        error_message: Option<String>,
    ) -> Self {
        let checked = match node.toggled() {
            Some(AccessibilityToggled::True) => Some(CheckedState::True),
            Some(AccessibilityToggled::False) => Some(CheckedState::False),
            Some(AccessibilityToggled::Mixed) => Some(CheckedState::Mixed),
            None => None,
        };
        let expanded = node.is_expanded();

        let value = node
            .value()
            .map(ToOwned::to_owned)
            .or_else(|| node.numeric_value().map(|v| v.to_string()));

        Self {
            id: NodeId::from(id),
            role: Role(node.role()),
            label: node.label().map(ToOwned::to_owned),
            description: node.description().map(ToOwned::to_owned),
            identifier: node.author_id().map(ToOwned::to_owned),
            value,
            placeholder: node.placeholder().map(ToOwned::to_owned),
            bounds: node.bounds().map(accesskit_rect_to_node_bounds),
            enabled: !node.is_disabled(),
            selected: node.is_selected().unwrap_or(false),
            checked,
            expanded,
            busy: node.is_busy(),
            invalid: node.invalid().is_some(),
            error_message,
            hidden: node.is_hidden(),
            children: node.children().iter().copied().map(NodeId::from).collect(),
            actions: PROBED_ACTIONS
                .into_iter()
                .filter(|action| node.supports_action(*action))
                .collect(),
            scroll_x: node.scroll_x(),
            scroll_y: node.scroll_y(),
            content_type,
        }
    }
}

/// Immutable accessibility tree snapshot.
#[derive(Debug, Clone)]
pub struct TreeSnapshot {
    pub(crate) revision: u64,
    pub(crate) root: NodeId,
    pub(crate) focus: NodeId,
    pub(crate) nodes: BTreeMap<NodeId, NodeSnapshot>,
}

impl TreeSnapshot {
    pub(crate) fn empty() -> Self {
        let root = NodeId::from(AccessibilityNodeId(0));
        Self {
            revision: 0,
            root,
            focus: root,
            nodes: BTreeMap::new(),
        }
    }

    /// This snapshot with `update` applied. An update carrying `tree`
    /// describes the whole tree and replaces it; one without is incremental
    /// — a focus move, say (water-rs/waterui#2940) — and moves the focus and
    /// replaces only the nodes it carries.
    pub(crate) fn apply(
        &self,
        revision: u64,
        update: AccessibilityTreeUpdate,
        content_types: &AccessibilityContentTypes,
    ) -> Self {
        if update.tree.is_some() {
            return Self::from_update(revision, update, content_types);
        }
        let mut nodes = self.nodes.clone();
        let update_labels: BTreeMap<AccessibilityNodeId, String> = update
            .nodes
            .iter()
            .filter_map(|(id, node)| node.label().map(|label| (*id, label.to_owned())))
            .collect();
        for (id, node) in update.nodes {
            let error_message = node.error_message().and_then(|err_id| {
                update_labels.get(&err_id).cloned().or_else(|| {
                    nodes
                        .get(&NodeId::from(err_id))
                        .and_then(|n| n.label.clone())
                })
            });
            nodes.insert(
                NodeId::from(id),
                NodeSnapshot::from_accesskit(
                    id,
                    &node,
                    content_types.get(&id).copied(),
                    error_message,
                ),
            );
        }
        Self {
            revision,
            root: self.root,
            focus: NodeId::from(update.focus),
            nodes,
        }
    }

    pub(crate) fn from_update(
        revision: u64,
        update: AccessibilityTreeUpdate,
        content_types: &AccessibilityContentTypes,
    ) -> Self {
        let root = update.tree.as_ref().map_or_else(
            || NodeId::from(AccessibilityNodeId(0)),
            |tree| NodeId::from(tree.root),
        );
        let focus = NodeId::from(update.focus);
        let update_labels: BTreeMap<AccessibilityNodeId, String> = update
            .nodes
            .iter()
            .filter_map(|(id, node)| node.label().map(|label| (*id, label.to_owned())))
            .collect();
        let mut nodes = BTreeMap::new();
        for (id, node) in update.nodes {
            let stable_id = NodeId::from(id);
            let error_message = node
                .error_message()
                .and_then(|err_id| update_labels.get(&err_id).cloned());
            nodes.insert(
                stable_id,
                NodeSnapshot::from_accesskit(
                    id,
                    &node,
                    content_types.get(&id).copied(),
                    error_message,
                ),
            );
        }

        Self {
            revision,
            root,
            focus,
            nodes,
        }
    }

    /// Returns the monotonically increasing snapshot revision.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns the root node id.
    #[must_use]
    pub const fn root(&self) -> NodeId {
        self.root
    }

    /// Returns the accessibility focus node id.
    #[must_use]
    pub const fn focus(&self) -> NodeId {
        self.focus
    }

    /// Returns all nodes keyed by stable id.
    #[must_use]
    pub const fn nodes(&self) -> &BTreeMap<NodeId, NodeSnapshot> {
        &self.nodes
    }

    /// Returns one node by id.
    #[must_use]
    pub fn node(&self, id: NodeId) -> Option<&NodeSnapshot> {
        self.nodes.get(&id)
    }

    #[track_caller]
    pub(crate) fn matching(&self, selector: &Selector) -> Vec<NodeId> {
        self.scoped_ids(selector)
            .into_iter()
            .filter(|id| selector.matches(&self[*id]))
            .collect()
    }

    #[must_use]
    pub(crate) fn closest_candidates(&self, selector: &Selector, limit: usize) -> String {
        let candidate_ids = self.scoped_ids_for_diagnostics(selector);
        let excludes_hidden = selector.excludes_hidden();
        let mut scored = candidate_ids
            .into_iter()
            .filter_map(|id| self.node(id))
            .filter(|node| !(excludes_hidden && node.hidden()))
            .map(|node| {
                let score = selector.candidate_score(node);
                let has_identity = node.label().is_some_and(|s| !s.is_empty())
                    || node.identifier().is_some_and(|s| !s.is_empty())
                    || node.value().is_some_and(|s| !s.is_empty());
                let non_root = node.id() != self.root;
                ((score, has_identity, non_root), node)
            })
            .collect::<Vec<_>>();

        scored.sort_by(|(a_key, a_node), (b_key, b_node)| {
            b_key.cmp(a_key).then_with(|| a_node.id().cmp(&b_node.id()))
        });

        let any_positive = scored.iter().any(|((score, _, _), _)| *score > 0);
        let chosen = scored
            .into_iter()
            .filter(|((score, has_identity, _), _)| {
                if any_positive {
                    *score > 0
                } else {
                    *has_identity
                }
            })
            .take(limit.max(1))
            .map(|(_, node)| crate::selector::format_candidate(node))
            .collect::<Vec<_>>();

        if chosen.is_empty() {
            String::from("none")
        } else {
            chosen.join("; ")
        }
    }

    fn scoped_ids_for_diagnostics(&self, selector: &Selector) -> Vec<NodeId> {
        let Some(scope) = selector.scope() else {
            return self.nodes.keys().copied().collect();
        };
        let parent = scope.handle().id();
        if self.node(parent).is_none() {
            return self.nodes.keys().copied().collect();
        }
        match scope.relation() {
            ScopeRelation::Descendants => {
                let mut descendants = Vec::new();
                let mut stack = self[parent]
                    .children()
                    .iter()
                    .rev()
                    .copied()
                    .collect::<Vec<_>>();
                while let Some(node_id) = stack.pop() {
                    if let Some(node) = self.node(node_id) {
                        descendants.push(node_id);
                        stack.extend(node.children().iter().rev().copied());
                    }
                }
                descendants
            }
            ScopeRelation::Children => self[parent].children().to_vec(),
        }
    }

    #[track_caller]
    fn scoped_ids(&self, selector: &Selector) -> Vec<NodeId> {
        let Some(scope) = selector.scope() else {
            return self.nodes.keys().copied().collect();
        };
        match scope.relation() {
            ScopeRelation::Descendants => self.descendants_of(scope.handle().id()),
            ScopeRelation::Children => self[scope.handle().id()].children().to_vec(),
        }
    }

    #[track_caller]
    fn descendants_of(&self, parent: NodeId) -> Vec<NodeId> {
        let mut descendants = Vec::new();
        let mut stack = self[parent]
            .children()
            .iter()
            .rev()
            .copied()
            .collect::<Vec<_>>();
        while let Some(node_id) = stack.pop() {
            descendants.push(node_id);
            stack.extend(self[node_id].children().iter().rev().copied());
        }
        descendants
    }
}

impl Index<NodeId> for TreeSnapshot {
    type Output = NodeSnapshot;

    #[track_caller]
    fn index(&self, index: NodeId) -> &Self::Output {
        self.nodes.get(&index).unwrap_or_else(|| {
            panic!(
                "waterui-testing tree index missing node id {} (revision {})",
                index.as_u64(),
                self.revision
            )
        })
    }
}
