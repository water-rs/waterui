use std::collections::{HashMap, HashSet};

use accesskit::{Node, NodeId, Point, Role, TreeId, TreeUpdate};
use waterui_core::contract_violation;

#[cfg(all(target_arch = "wasm32", feature = "web"))]
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

#[cfg(all(target_arch = "wasm32", feature = "web"))]
use accesskit::{Action, ActionRequest, Invalid, Live, Toggled};
#[cfg(all(target_arch = "wasm32", feature = "web"))]
use wasm_bindgen::{JsCast, closure::Closure};
#[cfg(all(target_arch = "wasm32", feature = "web"))]
use web_sys::{Event, HtmlElement};

/// Per-node DOM update emitted by [`WebAccessibilityTree::apply_update`].
#[derive(Debug, Clone, Copy, PartialEq)]
struct NodePatch {
    id: NodeId,
    ancestor_origin: Point,
    clear_text_content: bool,
}

/// Minimal DOM mirror operations required to bring the browser mirror in sync
/// with the retained [`WebAccessibilityTree`] after one [`TreeUpdate`].
#[derive(Debug, PartialEq)]
struct MirrorPatch {
    root: NodeId,
    focus: NodeId,
    removed: Vec<NodeId>,
    reparented: Vec<NodeId>,
    updated_nodes: Vec<NodePatch>,
    repositioned_descendants: Vec<(NodeId, Point)>,
    children_changed: Vec<(NodeId, Vec<NodeId>)>,
}

/// Retained AccessKit tree state backing the web DOM accessibility mirror.
///
/// AccessKit updates may be full (`update.tree: Some(...)`) or incremental
/// (`update.tree: None`, carrying only modified nodes or a focus move). This
/// state merges both kinds into a live rooted tree, prunes nodes that become
/// unreachable, tracks parent links, and propagates `positioned_ancestor_origin`
/// changes to unchanged descendants whose containing positioned ancestor moved.
#[derive(Debug, Default)]
struct WebAccessibilityTree {
    root: Option<NodeId>,
    nodes: HashMap<NodeId, Node>,
    parents: HashMap<NodeId, NodeId>,
    ancestor_origins: HashMap<NodeId, Point>,
    focus: Option<NodeId>,
}

fn is_leaf_text(node: &Node) -> bool {
    matches!(node.role(), Role::TextRun | Role::Label | Role::Paragraph)
        && node.children().is_empty()
}

fn node_origin(node: &Node) -> Option<Point> {
    node.bounds().map(|bounds| bounds.origin())
}

struct MergedDelta {
    touched_order: Vec<NodeId>,
    touched_set: HashSet<NodeId>,
    newly_created: HashSet<NodeId>,
    children_list_changed: HashSet<NodeId>,
    clear_text_content: HashSet<NodeId>,
    bounds_origin_changed: Vec<NodeId>,
}

struct ReachableWalk {
    reachable: HashSet<NodeId>,
    traversal_order: Vec<NodeId>,
    parents: HashMap<NodeId, NodeId>,
    ancestor_origins: HashMap<NodeId, Point>,
    validated_children: HashMap<NodeId, Vec<NodeId>>,
}

impl WebAccessibilityTree {
    fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(&id)
    }

    #[cfg(test)]
    const fn root(&self) -> Option<NodeId> {
        self.root
    }

    #[cfg(test)]
    const fn focus(&self) -> Option<NodeId> {
        self.focus
    }

    #[cfg(test)]
    fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.parents.get(&id).copied()
    }

    #[cfg(test)]
    fn ancestor_origin(&self, id: NodeId) -> Option<Point> {
        self.ancestor_origins.get(&id).copied()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.nodes.len()
    }

    fn apply_update(&mut self, update: TreeUpdate) -> Option<MirrorPatch> {
        if update.tree_id != TreeId::ROOT {
            contract_violation!(
                "web accessibility only supports TreeId::ROOT; ignoring update for subtree {:?}",
                update.tree_id
            );
            return None;
        }

        let prev_root = self.root;
        let next_root = if let Some(tree) = update.tree {
            tree.root
        } else if let Some(root) = prev_root {
            root
        } else {
            contract_violation!(
                "web accessibility received an incremental tree update before any initial full tree update; the mirror's tree is not attached"
            );
            return None;
        };

        let root_present = self.nodes.contains_key(&next_root)
            || update.nodes.iter().any(|(id, _)| *id == next_root);
        if !root_present {
            contract_violation!(
                "web accessibility root node {next_root:?} is missing; the mirror's tree is not attached"
            );
            return None;
        }

        let delta = self.merge_delta(update.nodes);
        let structure_changed = prev_root != Some(next_root)
            || !delta.children_list_changed.is_empty()
            || !delta.newly_created.is_empty();

        let patch = if structure_changed {
            self.reconcile_structural(next_root, update.focus, &delta)
        } else {
            self.reconcile_in_place(next_root, update.focus, &delta)
        };

        self.root = Some(next_root);
        self.focus = Some(update.focus);
        Some(patch)
    }

    fn merge_delta(&mut self, incoming: Vec<(NodeId, Node)>) -> MergedDelta {
        let mut touched_order = Vec::with_capacity(incoming.len());
        let mut touched_set = HashSet::with_capacity(incoming.len());
        let mut newly_created = HashSet::new();
        let mut children_list_changed = HashSet::new();
        let mut clear_text_content = HashSet::new();
        let mut bounds_origin_changed = Vec::new();
        let mut bounds_changed_set = HashSet::new();

        // Collapse duplicate entries in one update so last-write-wins against
        // the pre-update snapshot rather than against an earlier duplicate.
        let mut collapsed: HashMap<NodeId, Node> = HashMap::with_capacity(incoming.len());
        for (id, node) in incoming {
            if touched_set.insert(id) {
                touched_order.push(id);
            }
            collapsed.insert(id, node);
        }

        for &id in &touched_order {
            let Some(node) = collapsed.remove(&id) else {
                continue;
            };
            let new_leaf_text = is_leaf_text(&node);
            let new_origin = node_origin(&node);
            if let Some(previous) = self.nodes.get(&id) {
                if previous.children() != node.children() {
                    children_list_changed.insert(id);
                }
                if is_leaf_text(previous) && !new_leaf_text {
                    clear_text_content.insert(id);
                }
                if node_origin(previous) != new_origin && bounds_changed_set.insert(id) {
                    bounds_origin_changed.push(id);
                }
            } else {
                newly_created.insert(id);
                if !node.children().is_empty() {
                    children_list_changed.insert(id);
                }
                if bounds_changed_set.insert(id) {
                    bounds_origin_changed.push(id);
                }
            }
            self.nodes.insert(id, node);
        }

        MergedDelta {
            touched_order,
            touched_set,
            newly_created,
            children_list_changed,
            clear_text_content,
            bounds_origin_changed,
        }
    }

    fn reconcile_in_place(
        &mut self,
        root: NodeId,
        focus: NodeId,
        delta: &MergedDelta,
    ) -> MirrorPatch {
        let mut repositioned_ids = Vec::new();
        let mut repositioned_set = HashSet::new();

        if !delta.bounds_origin_changed.is_empty() {
            let mut stack: Vec<NodeId> = Vec::new();
            for &id in &delta.bounds_origin_changed {
                if let Some(node) = self.nodes.get(&id) {
                    stack.extend_from_slice(node.children());
                }
            }

            while let Some(desc_id) = stack.pop() {
                let Some(parent_id) = self.parents.get(&desc_id).copied() else {
                    continue;
                };
                let Some(parent) = self.nodes.get(&parent_id) else {
                    continue;
                };
                let new_origin = node_origin(parent).unwrap_or_else(|| {
                    self.ancestor_origins
                        .get(&parent_id)
                        .copied()
                        .unwrap_or(Point::ZERO)
                });
                if self.ancestor_origins.get(&desc_id).copied() == Some(new_origin) {
                    continue;
                }
                let Some(desc_node) = self.nodes.get(&desc_id) else {
                    continue;
                };
                self.ancestor_origins.insert(desc_id, new_origin);
                if desc_node.bounds().is_some() {
                    if !delta.touched_set.contains(&desc_id) && repositioned_set.insert(desc_id) {
                        repositioned_ids.push(desc_id);
                    }
                } else {
                    stack.extend_from_slice(desc_node.children());
                }
            }
        }

        let updated_nodes = delta
            .touched_order
            .iter()
            .copied()
            .map(|id| NodePatch {
                id,
                ancestor_origin: self
                    .ancestor_origins
                    .get(&id)
                    .copied()
                    .unwrap_or(Point::ZERO),
                clear_text_content: delta.clear_text_content.contains(&id),
            })
            .collect();

        let repositioned_descendants = repositioned_ids
            .into_iter()
            .map(|id| {
                let origin = self
                    .ancestor_origins
                    .get(&id)
                    .copied()
                    .unwrap_or(Point::ZERO);
                (id, origin)
            })
            .collect();

        MirrorPatch {
            root,
            focus,
            removed: Vec::new(),
            reparented: Vec::new(),
            updated_nodes,
            repositioned_descendants,
            children_changed: Vec::new(),
        }
    }

    fn walk_reachable(&self, root: NodeId) -> ReachableWalk {
        let mut reachable = HashSet::new();
        let mut traversal_order = Vec::new();
        let mut parents = HashMap::new();
        let mut ancestor_origins = HashMap::new();
        let mut validated_children = HashMap::new();

        let mut stack = vec![(root, Point::ZERO)];
        while let Some((id, origin)) = stack.pop() {
            if !reachable.insert(id) {
                continue;
            }
            traversal_order.push(id);
            ancestor_origins.insert(id, origin);
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            let child_origin = node_origin(node).unwrap_or(origin);
            let mut valid_children = Vec::with_capacity(node.children().len());
            for &child_id in node.children() {
                if !self.nodes.contains_key(&child_id) {
                    contract_violation!(
                        "accessibility child {child_id:?} missing from retained tree; the child stays out of the mirror"
                    );
                    continue;
                }
                if child_id == root
                    || reachable.contains(&child_id)
                    || parents.contains_key(&child_id)
                {
                    contract_violation!(
                        "accessibility child {child_id:?} is referenced more than once in the tree; ignoring duplicate link"
                    );
                    continue;
                }
                parents.insert(child_id, id);
                valid_children.push(child_id);
            }
            for &child_id in valid_children.iter().rev() {
                stack.push((child_id, child_origin));
            }
            validated_children.insert(id, valid_children);
        }

        ReachableWalk {
            reachable,
            traversal_order,
            parents,
            ancestor_origins,
            validated_children,
        }
    }

    fn reconcile_structural(
        &mut self,
        root: NodeId,
        focus: NodeId,
        delta: &MergedDelta,
    ) -> MirrorPatch {
        let mut walk = self.walk_reachable(root);

        let mut removed = Vec::new();
        self.nodes.retain(|id, _| {
            if walk.reachable.contains(id) {
                true
            } else {
                if !delta.newly_created.contains(id) {
                    removed.push(*id);
                }
                false
            }
        });

        let mut reparented = Vec::new();
        let mut repositioned_descendants = Vec::new();
        let mut children_changed = Vec::new();

        for &id in &walk.traversal_order {
            if !delta.newly_created.contains(&id)
                && self.parents.get(&id).copied() != walk.parents.get(&id).copied()
            {
                reparented.push(id);
            }

            if !delta.touched_set.contains(&id) {
                let new_origin = walk.ancestor_origins[&id];
                if self.ancestor_origins.get(&id).copied() != Some(new_origin)
                    && self.nodes.get(&id).is_some_and(|n| n.bounds().is_some())
                {
                    repositioned_descendants.push((id, new_origin));
                }
            }

            let Some(children) = walk.validated_children.remove(&id) else {
                continue;
            };
            let has_new_child = children
                .iter()
                .any(|child_id| delta.newly_created.contains(child_id));
            if delta.children_list_changed.contains(&id) || has_new_child {
                children_changed.push((id, children));
            }
        }

        let updated_nodes = delta
            .touched_order
            .iter()
            .copied()
            .filter(|id| walk.reachable.contains(id))
            .map(|id| NodePatch {
                id,
                ancestor_origin: walk.ancestor_origins[&id],
                clear_text_content: delta.clear_text_content.contains(&id),
            })
            .collect();

        self.parents = walk.parents;
        self.ancestor_origins = walk.ancestor_origins;

        MirrorPatch {
            root,
            focus,
            removed,
            reparented,
            updated_nodes,
            repositioned_descendants,
            children_changed,
        }
    }
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
struct DomNode {
    element: HtmlElement,
    _click: Closure<dyn FnMut(Event)>,
    _focus: Closure<dyn FnMut(Event)>,
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub(super) struct WebAccessibilityBridge {
    root: HtmlElement,
    tree: WebAccessibilityTree,
    nodes: HashMap<NodeId, DomNode>,
    actions: Rc<RefCell<VecDeque<ActionRequest>>>,
    schedule_frame: Rc<dyn Fn()>,
}

/// The `result` of a DOM call, or `None` after logging that `step` failed:
/// the mirror skips what the browser refused.
#[cfg(all(target_arch = "wasm32", feature = "web"))]
fn dom<T, E: std::fmt::Debug>(step: &str, result: Result<T, E>) -> Option<T> {
    result
        .inspect_err(|error| {
            tracing::error!(
                "hydrolysis web accessibility: failed to {step}: {error:?}; the mirror skips it"
            );
        })
        .ok()
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
impl WebAccessibilityBridge {
    /// The bridge mounted on the page's body, or `None` after logging when
    /// the page offers no window, document or body to mount on: the page then
    /// has no accessibility mirror.
    pub(super) fn new(
        actions: Rc<RefCell<VecDeque<ActionRequest>>>,
        schedule_frame: Rc<dyn Fn()>,
    ) -> Option<Self> {
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            tracing::error!(
                "hydrolysis web accessibility: the page has no browser window or document; the page has no accessibility mirror"
            );
            return None;
        };
        let root = dom(
            "create the accessibility root",
            document.create_element("div"),
        )?;
        let root = dom(
            "treat the accessibility root as an HtmlElement",
            root.dyn_into::<HtmlElement>(),
        )?;
        root.set_id("waterui-accessibility");
        let style = root.style();
        // Absolute, not fixed: Safari treats a viewport-sized fixed element
        // as the page's fixed bar and tints its status-bar and toolbar bands
        // from it, which paints them black over the GPU canvas.
        for (name, value) in [
            ("position", "absolute"),
            ("inset", "0"),
            ("pointer-events", "none"),
            ("overflow", "hidden"),
            ("color", "transparent"),
            ("background", "transparent"),
        ] {
            dom(
                "set a web accessibility root style",
                style.set_property(name, value),
            );
        }
        let Some(body) = document.body() else {
            tracing::error!(
                "hydrolysis web accessibility: the document has no body; the page has no accessibility mirror"
            );
            return None;
        };
        dom("append the accessibility root", body.append_child(&root))?;
        Some(Self {
            root,
            tree: WebAccessibilityTree::default(),
            nodes: HashMap::new(),
            actions,
            schedule_frame,
        })
    }

    pub(super) fn update(&mut self, update: TreeUpdate) {
        let document = self.root.owner_document();
        // Snapshot whether DOM focus lives inside the mirror before removing
        // or reparenting elements: removing the active element resets
        // `document.activeElement` to `body`, which would otherwise lose
        // screen-reader focus instead of forwarding it to `patch.focus`.
        let was_focus_in_tree = document
            .as_ref()
            .and_then(web_sys::Document::active_element)
            .is_some_and(|active| self.root.contains(Some(active.as_ref())));

        let Some(patch) = self.tree.apply_update(update) else {
            return;
        };

        for id in &patch.removed {
            if let Some(node) = self.nodes.remove(id) {
                node.element.remove();
            }
        }

        for node_patch in &patch.updated_nodes {
            self.ensure_node(node_patch.id);
            // A node the browser refused to create stays out of the mirror.
            let Some(element) = self.nodes.get(&node_patch.id).map(|n| n.element.clone()) else {
                continue;
            };
            let Some(node) = self.tree.node(node_patch.id) else {
                continue;
            };
            apply_node(
                &element,
                node,
                node_patch.ancestor_origin,
                node_patch.clear_text_content,
            );
        }

        for &(id, origin) in &patch.repositioned_descendants {
            let Some(element) = self.nodes.get(&id).map(|n| n.element.clone()) else {
                continue;
            };
            let Some(node) = self.tree.node(id) else {
                continue;
            };
            apply_bounds(&element, node, origin);
        }

        // Detach reparented nodes before re-attaching children so ancestor /
        // descendant inversions cannot hit `HierarchyRequestError` and old
        // parents keep their remaining siblings in place.
        for id in &patch.reparented {
            if let Some(node) = self.nodes.get(id) {
                node.element.remove();
            }
        }

        for (parent_id, children) in &patch.children_changed {
            let Some(parent) = self.nodes.get(parent_id).map(|n| n.element.clone()) else {
                continue;
            };
            let parent_node: &web_sys::Node = parent.as_ref();
            let mut next_sibling: Option<web_sys::Node> = None;
            for child_id in children.iter().rev() {
                let Some(child) = self.nodes.get(child_id) else {
                    continue;
                };
                let child_node: &web_sys::Node = child.element.as_ref();
                let already_in_place = child_node.parent_node().as_ref() == Some(parent_node)
                    && child_node.next_sibling() == next_sibling;
                if !already_in_place {
                    dom(
                        "attach a DOM accessibility child",
                        parent_node.insert_before(child_node, next_sibling.as_ref()),
                    );
                }
                next_sibling = Some(child_node.clone());
            }
        }

        if let Some(root) = self.nodes.get(&patch.root) {
            let root_node: &web_sys::Node = root.element.as_ref();
            let container_node: &web_sys::Node = self.root.as_ref();
            if root_node.parent_node().as_ref() != Some(container_node) {
                dom(
                    "attach the DOM accessibility tree",
                    self.root.append_child(root_node),
                );
            }
        }

        if let Some(focused) = self.nodes.get(&patch.focus)
            && let Some(document) = document
        {
            let active = document.active_element();
            let already_focused = active.as_ref() == Some(focused.element.as_ref());
            // DOM focus follows Hydrolysis focus only while it already lives
            // in this tree, as it does for a screen-reader user. Otherwise it
            // sits on the runtime's input surfaces — the canvas for keys, the
            // hidden input for text — and moving it here would take keyboard
            // and text input away from the app.
            let focus_in_tree = was_focus_in_tree
                || active
                    .as_ref()
                    .is_some_and(|active| self.root.contains(Some(active.as_ref())));
            if focus_in_tree && !already_focused && focused.element.tab_index() >= 0 {
                dom("focus a DOM accessibility node", focused.element.focus());
            }
        }
    }

    /// Creates the DOM node for `id` when it has none; a failing browser
    /// call logs and leaves the node out of the mirror.
    fn ensure_node(&mut self, id: NodeId) {
        if self.nodes.contains_key(&id) {
            return;
        }
        let Some(document) = self.root.owner_document() else {
            tracing::error!(
                "hydrolysis web accessibility: the accessibility root has no document; the node stays out of the mirror"
            );
            return;
        };
        let Some(element) = dom(
            "create a DOM accessibility node",
            document.create_element("div"),
        ) else {
            return;
        };
        let Some(element) = dom(
            "treat a DOM accessibility node as an HtmlElement",
            element.dyn_into::<HtmlElement>(),
        ) else {
            return;
        };
        element.set_id(&format!("waterui-a11y-{}", id.0));
        element.style().set_css_text(
            // Hydrolysis draws its own focus ring; the mirror draws none.
            "position:absolute;pointer-events:none;color:transparent;background:transparent;outline:none;",
        );

        let click_actions = Rc::clone(&self.actions);
        let click_schedule = Rc::clone(&self.schedule_frame);
        let click = Closure::wrap(Box::new(move |event: Event| {
            event.prevent_default();
            click_actions.borrow_mut().push_back(ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node: id,
                data: None,
            });
            click_schedule();
        }) as Box<dyn FnMut(Event)>);
        dom(
            "install the DOM accessibility click listener",
            element.add_event_listener_with_callback("click", click.as_ref().unchecked_ref()),
        );

        let focus_actions = Rc::clone(&self.actions);
        let focus_schedule = Rc::clone(&self.schedule_frame);
        let focus = Closure::wrap(Box::new(move |_event: Event| {
            focus_actions.borrow_mut().push_back(ActionRequest {
                action: Action::Focus,
                target_tree: TreeId::ROOT,
                target_node: id,
                data: None,
            });
            focus_schedule();
        }) as Box<dyn FnMut(Event)>);
        dom(
            "install the DOM accessibility focus listener",
            element.add_event_listener_with_callback("focus", focus.as_ref().unchecked_ref()),
        );
        self.nodes.insert(
            id,
            DomNode {
                element,
                _click: click,
                _focus: focus,
            },
        );
    }
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
fn set_optional_attribute(element: &HtmlElement, name: &str, value: Option<&str>) {
    if let Some(value) = value {
        dom(
            "set a DOM accessibility attribute",
            element.set_attribute(name, value),
        );
    } else {
        dom(
            "remove a DOM accessibility attribute",
            element.remove_attribute(name),
        );
    }
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
fn apply_validation_attributes(element: &HtmlElement, node: &Node) {
    set_optional_attribute(
        element,
        "aria-invalid",
        node.invalid().map(|invalid| match invalid {
            Invalid::True => "true",
            Invalid::Grammar => "grammar",
            Invalid::Spelling => "spelling",
        }),
    );
    let error_message_id = node
        .error_message()
        .map(|error_id| format!("waterui-a11y-{}", error_id.0));
    set_optional_attribute(element, "aria-errormessage", error_message_id.as_deref());
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
fn apply_live_region_attributes(element: &HtmlElement, node: &Node) {
    let live = match node.live() {
        Some(Live::Polite) => Some("polite"),
        Some(Live::Assertive) => Some("assertive"),
        Some(Live::Off) | None => None,
    };
    set_optional_attribute(element, "aria-live", live);
    set_optional_attribute(element, "aria-atomic", live.map(|_| "true"));
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
fn apply_bounds(element: &HtmlElement, node: &Node, origin: Point) {
    let style = element.style();
    if let Some(bounds) = node.bounds() {
        for (name, value) in [
            ("left", format!("{}px", bounds.x0 - origin.x)),
            ("top", format!("{}px", bounds.y0 - origin.y)),
            ("width", format!("{}px", bounds.width().max(0.0))),
            ("height", format!("{}px", bounds.height().max(0.0))),
        ] {
            dom(
                "set DOM accessibility bounds",
                style.set_property(name, &value),
            );
        }
    } else {
        for name in ["left", "top", "width", "height"] {
            dom(
                "clear DOM accessibility bounds",
                style.remove_property(name),
            );
        }
    }
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
fn apply_node(element: &HtmlElement, node: &Node, origin: Point, clear_text_content: bool) {
    let leaf_text = is_leaf_text(node);
    if leaf_text {
        let desired = node.label();
        if element.text_content().as_deref() != desired {
            element.set_text_content(desired);
        }
    } else if clear_text_content {
        element.set_text_content(None);
    }
    set_optional_attribute(element, "role", aria_role(node.role()));
    set_optional_attribute(
        element,
        "aria-label",
        (!leaf_text).then(|| node.label()).flatten(),
    );
    set_optional_attribute(element, "aria-description", node.description());
    apply_live_region_attributes(element, node);
    set_optional_attribute(
        element,
        "aria-disabled",
        node.is_disabled().then_some("true"),
    );
    set_optional_attribute(
        element,
        "aria-selected",
        node.is_selected()
            .map(|value| if value { "true" } else { "false" }),
    );
    set_optional_attribute(
        element,
        "aria-expanded",
        node.is_expanded()
            .map(|value| if value { "true" } else { "false" }),
    );
    set_optional_attribute(element, "aria-busy", node.is_busy().then_some("true"));
    apply_validation_attributes(element, node);
    set_optional_attribute(element, "aria-hidden", node.is_hidden().then_some("true"));
    set_optional_attribute(
        element,
        "aria-checked",
        node.toggled().map(|value| match value {
            Toggled::False => "false",
            Toggled::True => "true",
            Toggled::Mixed => "mixed",
        }),
    );
    set_optional_attribute(
        element,
        "aria-valuenow",
        node.numeric_value()
            .map(|value| value.to_string())
            .as_deref(),
    );
    set_optional_attribute(
        element,
        "aria-valuemin",
        node.min_numeric_value()
            .map(|value| value.to_string())
            .as_deref(),
    );
    set_optional_attribute(
        element,
        "aria-valuemax",
        node.max_numeric_value()
            .map(|value| value.to_string())
            .as_deref(),
    );
    set_optional_attribute(element, "aria-valuetext", node.value());
    set_optional_attribute(
        element,
        "aria-level",
        (node.role() == Role::Heading)
            .then(|| node.level())
            .flatten()
            .map(|level| level.to_string())
            .as_deref(),
    );
    set_optional_attribute(element, "data-waterui-id", node.author_id());
    element.set_tab_index(
        if node.supports_action(Action::Focus)
            || node.supports_action(Action::Click)
            || node.supports_action(Action::Increment)
            || node.supports_action(Action::Decrement)
            || node.supports_action(Action::CustomAction)
        {
            0
        } else {
            -1
        },
    );
    apply_bounds(element, node, origin);
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
const fn aria_role(role: Role) -> Option<&'static str> {
    Some(match role {
        Role::Unknown
        | Role::GenericContainer
        | Role::Window
        | Role::TextRun
        | Role::Label
        | Role::Paragraph => return None,
        Role::Cell | Role::LayoutTableCell | Role::GridCell => "cell",
        Role::Row | Role::LayoutTableRow => "row",
        Role::RowHeader => "rowheader",
        Role::ColumnHeader => "columnheader",
        Role::Image => "img",
        Role::Link => "link",
        Role::ListItem => "listitem",
        Role::ListBoxOption | Role::MenuListOption => "option",
        Role::CheckBox => "checkbox",
        Role::RadioButton => "radio",
        Role::Button | Role::DefaultButton => "button",
        Role::List => "list",
        Role::Table | Role::LayoutTable => "table",
        Role::Switch => "switch",
        Role::Menu => "menu",
        Role::SearchInput | Role::Search => "search",
        Role::Article => "article",
        Role::Footer => "contentinfo",
        Role::Header => "banner",
        Role::ComboBox | Role::EditableComboBox => "combobox",
        Role::Heading => "heading",
        Role::Main => "main",
        Role::MenuBar => "menubar",
        Role::MenuItem => "menuitem",
        Role::MenuItemCheckBox => "menuitemcheckbox",
        Role::MenuItemRadio => "menuitemradio",
        Role::Navigation => "navigation",
        Role::ProgressIndicator => "progressbar",
        Role::Slider => "slider",
        Role::Tab => "tab",
        Role::TabList => "tablist",
        Role::TabPanel => "tabpanel",
        Role::TextInput | Role::MultilineTextInput | Role::PasswordInput => "textbox",
        Role::SpinButton => "spinbutton",
        Role::Status => "status",
        Role::Alert => "alert",
        Role::ScrollView | Role::Section | Role::Region => "region",
        Role::RootWebArea | Role::Application => "application",
        _ => "group",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use accesskit::{Rect, TreeInfo};

    const fn id(raw: u64) -> NodeId {
        NodeId(raw)
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect::new(x, y, x + w, y + h)
    }

    fn container(role: Role, bounds: Option<Rect>, children: &[u64]) -> Node {
        let mut node = Node::new(role);
        if let Some(bounds) = bounds {
            node.set_bounds(bounds);
        }
        node.set_children(children.iter().copied().map(id).collect::<Vec<_>>());
        node
    }

    fn slider_node(bounds: Rect, value: f64) -> Node {
        let mut node = Node::new(Role::Slider);
        node.set_label("Blur radius");
        node.set_bounds(bounds);
        node.set_numeric_value(value);
        node
    }

    fn label_node(text: &str, bounds: Rect) -> Node {
        let mut node = Node::new(Role::Label);
        node.set_label(text);
        node.set_bounds(bounds);
        node
    }

    fn full_update(root: u64, focus: u64, nodes: Vec<(NodeId, Node)>) -> TreeUpdate {
        TreeUpdate {
            nodes,
            tree: Some(TreeInfo::new(id(root))),
            tree_id: TreeId::ROOT,
            focus: id(focus),
        }
    }

    fn incremental_update(focus: u64, nodes: Vec<(NodeId, Node)>) -> TreeUpdate {
        TreeUpdate {
            nodes,
            tree: None,
            tree_id: TreeId::ROOT,
            focus: id(focus),
        }
    }

    fn seed_filter_tree() -> WebAccessibilityTree {
        let mut tree = WebAccessibilityTree::default();
        let patch = tree
            .apply_update(full_update(
                0,
                0,
                vec![
                    (
                        id(0),
                        container(Role::Window, Some(rect(0.0, 0.0, 800.0, 600.0)), &[1]),
                    ),
                    (
                        id(1),
                        container(Role::Region, Some(rect(16.0, 24.0, 400.0, 300.0)), &[2]),
                    ),
                    (id(2), container(Role::GenericContainer, None, &[3, 4])),
                    (id(3), slider_node(rect(36.0, 84.0, 200.0, 32.0), 0.0)),
                    (id(4), label_node("10", rect(36.0, 130.0, 48.0, 32.0))),
                ],
            ))
            .expect("initial full update must succeed");
        assert_eq!(patch.root, id(0));
        assert_eq!(patch.removed, []);
        assert_eq!(tree.len(), 5);
        tree
    }

    #[test]
    fn incremental_value_update_preserves_untouched_nodes_and_ancestor_origin() {
        let mut tree = seed_filter_tree();

        // Mirrors clicking the Blur "10" button or dragging the Blur slider:
        // only the slider node is emitted with `tree: None`.
        let patch = tree
            .apply_update(incremental_update(
                3,
                vec![(id(3), slider_node(rect(36.0, 84.0, 200.0, 32.0), 10.0))],
            ))
            .expect("incremental value update must succeed");

        assert_eq!(patch.root, id(0));
        assert_eq!(patch.focus, id(3));
        assert_eq!(patch.removed, []);
        assert_eq!(patch.reparented, []);
        assert_eq!(patch.children_changed, []);
        assert_eq!(patch.repositioned_descendants, []);
        assert_eq!(
            patch.updated_nodes,
            vec![NodePatch {
                id: id(3),
                // Inherited through bound-less container 2 from positioned region 1.
                ancestor_origin: Point::new(16.0, 24.0),
                clear_text_content: false,
            }]
        );
        assert_eq!(tree.len(), 5);
        assert_eq!(tree.node(id(3)).and_then(Node::numeric_value), Some(10.0));
        assert_eq!(tree.node(id(4)).and_then(Node::label), Some("10"));
        assert_eq!(tree.focus(), Some(id(3)));
    }

    #[test]
    fn incremental_focus_only_update_keeps_dom_untouched() {
        let mut tree = seed_filter_tree();

        let patch = tree
            .apply_update(incremental_update(4, Vec::new()))
            .expect("focus-only incremental update must succeed");

        assert_eq!(patch.root, id(0));
        assert_eq!(patch.focus, id(4));
        assert_eq!(patch.removed, []);
        assert_eq!(patch.reparented, []);
        assert_eq!(patch.updated_nodes, []);
        assert_eq!(patch.repositioned_descendants, []);
        assert_eq!(patch.children_changed, []);
        assert_eq!(tree.focus(), Some(id(4)));
        assert_eq!(tree.len(), 5);
    }

    #[test]
    fn ancestor_bounds_change_propagates_through_boundless_containers_and_stops_at_positioned_child()
     {
        let mut tree = WebAccessibilityTree::default();
        tree.apply_update(full_update(
            0,
            0,
            vec![
                (
                    id(0),
                    container(Role::Window, Some(rect(0.0, 0.0, 800.0, 600.0)), &[1]),
                ),
                (
                    id(1),
                    container(Role::Region, Some(rect(10.0, 20.0, 300.0, 200.0)), &[2]),
                ),
                (id(2), container(Role::GenericContainer, None, &[3])),
                (
                    id(3),
                    container(Role::Group, Some(rect(40.0, 60.0, 120.0, 80.0)), &[4]),
                ),
                (id(4), label_node("Leaf", rect(50.0, 70.0, 60.0, 20.0))),
            ],
        ))
        .expect("initial tree");

        assert_eq!(tree.ancestor_origin(id(3)), Some(Point::new(10.0, 20.0)));
        assert_eq!(tree.ancestor_origin(id(4)), Some(Point::new(40.0, 60.0)));

        // Move ancestor 1 without re-emitting 2, 3, or 4.
        let patch = tree
            .apply_update(incremental_update(
                0,
                vec![(
                    id(1),
                    container(Role::Region, Some(rect(100.0, 200.0, 300.0, 200.0)), &[2]),
                )],
            ))
            .expect("ancestor move");

        assert_eq!(patch.removed, []);
        assert_eq!(patch.children_changed, []);
        assert_eq!(
            patch.repositioned_descendants,
            vec![(id(3), Point::new(100.0, 200.0))]
        );
        // Node 4 is positioned inside node 3, whose own origin stayed (40, 60).
        assert_eq!(tree.ancestor_origin(id(4)), Some(Point::new(40.0, 60.0)));

        // Clear bounds on node 3 and move node 1 in the same update (order-independent).
        let patch = tree
            .apply_update(incremental_update(
                0,
                vec![
                    (id(3), container(Role::Group, None, &[4])),
                    (
                        id(1),
                        container(Role::Region, Some(rect(25.0, 35.0, 300.0, 200.0)), &[2]),
                    ),
                ],
            ))
            .expect("combined bounds clear and ancestor move");

        assert_eq!(tree.ancestor_origin(id(3)), Some(Point::new(25.0, 35.0)));
        assert_eq!(tree.ancestor_origin(id(4)), Some(Point::new(25.0, 35.0)));
        assert_eq!(
            patch.repositioned_descendants,
            vec![(id(4), Point::new(25.0, 35.0))]
        );
    }

    #[test]
    fn incremental_child_add_reorder_reparent_and_prune() {
        let mut tree = WebAccessibilityTree::default();
        tree.apply_update(full_update(
            0,
            0,
            vec![
                (
                    id(0),
                    container(Role::Window, Some(rect(0.0, 0.0, 800.0, 600.0)), &[1, 2]),
                ),
                (
                    id(1),
                    container(Role::Region, Some(rect(10.0, 10.0, 200.0, 200.0)), &[3, 4]),
                ),
                (
                    id(2),
                    container(Role::Region, Some(rect(300.0, 40.0, 200.0, 200.0)), &[]),
                ),
                (id(3), container(Role::Group, None, &[5])),
                (
                    id(4),
                    container(Role::Group, Some(rect(20.0, 50.0, 100.0, 40.0)), &[6]),
                ),
                (
                    id(5),
                    label_node("Moved leaf", rect(320.0, 60.0, 80.0, 20.0)),
                ),
                (
                    id(6),
                    label_node("Pruned leaf", rect(25.0, 55.0, 80.0, 20.0)),
                ),
            ],
        ))
        .expect("initial tree");

        // Reparent bound-less node 3 (and its untouched positioned child 5) from
        // region 1 to region 2, drop subtree 4 (pruning both 4 and 6), and add
        // a brand-new sibling 7 ahead of 3 under region 2.
        let patch = tree
            .apply_update(incremental_update(
                7,
                vec![
                    (
                        id(1),
                        container(Role::Region, Some(rect(10.0, 10.0, 200.0, 200.0)), &[]),
                    ),
                    (
                        id(2),
                        container(Role::Region, Some(rect(300.0, 40.0, 200.0, 200.0)), &[7, 3]),
                    ),
                    (id(7), label_node("Added", rect(310.0, 50.0, 50.0, 20.0))),
                ],
            ))
            .expect("structural incremental update");

        let removed: HashSet<_> = patch.removed.iter().copied().collect();
        assert_eq!(removed, HashSet::from([id(4), id(6)]));
        assert_eq!(patch.reparented, vec![id(3)]);
        assert_eq!(tree.parent(id(3)), Some(id(2)));
        assert_eq!(tree.parent(id(7)), Some(id(2)));
        assert_eq!(tree.parent(id(5)), Some(id(3)));
        assert_eq!(tree.len(), 6);
        // Untouched child 5 inherited region 2's origin through reparented bound-less node 3.
        assert_eq!(
            patch.repositioned_descendants,
            vec![(id(5), Point::new(300.0, 40.0))]
        );
        assert_eq!(
            patch.children_changed,
            vec![(id(1), vec![]), (id(2), vec![id(7), id(3)])]
        );

        // Reorder children under region 2.
        let reorder = tree
            .apply_update(incremental_update(
                7,
                vec![(
                    id(2),
                    container(Role::Region, Some(rect(300.0, 40.0, 200.0, 200.0)), &[3, 7]),
                )],
            ))
            .expect("reorder update");
        assert_eq!(reorder.removed, []);
        assert_eq!(reorder.reparented, []);
        assert_eq!(reorder.children_changed, vec![(id(2), vec![id(3), id(7)])]);
    }

    #[test]
    fn full_tree_root_replacement_prunes_old_root_and_handles_root_inversion() {
        let mut tree = seed_filter_tree();

        // Replace root 0 with brand-new root 100 while adopting existing slider 3.
        let patch = tree
            .apply_update(full_update(
                100,
                3,
                vec![(
                    id(100),
                    container(Role::Window, Some(rect(5.0, 6.0, 400.0, 300.0)), &[3]),
                )],
            ))
            .expect("root replacement");

        assert_eq!(patch.root, id(100));
        assert_eq!(tree.root(), Some(id(100)));
        assert_eq!(tree.len(), 2);
        let removed: HashSet<_> = patch.removed.iter().copied().collect();
        assert_eq!(removed, HashSet::from([id(0), id(1), id(2), id(4)]));
        assert_eq!(patch.reparented, vec![id(3)]);
        assert_eq!(
            patch.repositioned_descendants,
            vec![(id(3), Point::new(5.0, 6.0))]
        );

        // Invert root/child: promote 3 to root and make 100 its child.
        let invert = tree
            .apply_update(full_update(
                3,
                3,
                vec![
                    (
                        id(3),
                        container(Role::Window, Some(rect(1.0, 2.0, 400.0, 300.0)), &[100]),
                    ),
                    (
                        id(100),
                        label_node("Demoted", rect(10.0, 20.0, 100.0, 30.0)),
                    ),
                ],
            ))
            .expect("root inversion");

        assert_eq!(invert.root, id(3));
        assert_eq!(invert.removed, []);
        let reparented: HashSet<_> = invert.reparented.iter().copied().collect();
        assert_eq!(reparented, HashSet::from([id(3), id(100)]));
        assert_eq!(tree.parent(id(3)), None);
        assert_eq!(tree.parent(id(100)), Some(id(3)));
        assert_eq!(tree.ancestor_origin(id(3)), Some(Point::ZERO));
        assert_eq!(tree.ancestor_origin(id(100)), Some(Point::new(1.0, 2.0)));
    }

    #[test]
    fn leaf_text_transition_only_clears_text_when_leaving_leaf_text_mode() {
        let mut tree = seed_filter_tree();

        // Updating a container that keeps children must never clear its text content.
        let container_patch = tree
            .apply_update(incremental_update(
                0,
                vec![(
                    id(1),
                    container(Role::Region, Some(rect(16.0, 24.0, 400.0, 300.0)), &[2]),
                )],
            ))
            .expect("container update");
        assert_eq!(container_patch.updated_nodes.len(), 1);
        assert!(!container_patch.updated_nodes[0].clear_text_content);

        // Changing leaf label 4 into a button with no children must clear old text content.
        let mut button = Node::new(Role::Button);
        button.set_label("10");
        button.set_bounds(rect(36.0, 130.0, 48.0, 32.0));
        let role_change = tree
            .apply_update(incremental_update(4, vec![(id(4), button)]))
            .expect("leaf text to button");
        assert!(role_change.updated_nodes[0].clear_text_content);
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "incremental tree update before any initial full tree update")
    )]
    fn incremental_update_before_initial_tree_is_a_contract_violation() {
        let mut tree = WebAccessibilityTree::default();
        let patch = tree.apply_update(incremental_update(
            1,
            vec![(id(1), slider_node(rect(0.0, 0.0, 100.0, 20.0), 5.0))],
        ));
        assert!(patch.is_none());
        assert_eq!(tree.len(), 0);
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "missing from retained tree")
    )]
    fn missing_child_reference_is_a_contract_violation() {
        let mut tree = WebAccessibilityTree::default();
        let patch = tree
            .apply_update(full_update(
                0,
                0,
                vec![(
                    id(0),
                    container(Role::Window, Some(rect(0.0, 0.0, 800.0, 600.0)), &[999]),
                )],
            ))
            .expect("release builds keep the valid root");
        assert_eq!(patch.children_changed, vec![(id(0), vec![])]);
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "only supports TreeId::ROOT")
    )]
    fn non_root_tree_id_is_a_contract_violation() {
        let mut tree = seed_filter_tree();
        let mut update = incremental_update(0, Vec::new());
        update.tree_id = TreeId(accesskit::Uuid::from_u128(1));
        assert!(tree.apply_update(update).is_none());
    }
}
