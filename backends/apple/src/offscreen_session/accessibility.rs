//! The session's semantics: the window's `NSAccessibility` hierarchy as an
//! accesskit tree, and accesskit actions performed on its elements.
//!
//! # Safety
//!
//! Every message here is sent on the main thread to an element the
//! hierarchy itself returned, retained for as long as the snapshot that
//! names it. The walk sends `NSAccessibility` property methods only to an
//! object that implements them ([`has_properties`]).
//!
//! An object that does not — `NSAccessibilityRemoteUIElement`, the root of
//! a web view's content — stands for a tree that lives in another process:
//! in this one it answers no role and no children, so the walk leaves it
//! out.

use accesskit::{
    Action, ActionData, ActionRequest, Node, NodeId, Rect, Role, Toggled, TreeId, TreeInfo,
    TreeUpdate,
};
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::objc2::runtime::{AnyObject, Bool};
use cocoa_ui::objc2::{ClassType, msg_send};
use cocoa_ui::objc2_app_kit::{NSView, NSWindow};
use cocoa_ui::objc2_foundation::{NSArray, NSNumber, NSRect, NSString};
use waterui_core::contract_violation;

use super::semantics::{Element, Elements, Snapshot, actions, node_id};

/// Reads a string attribute through `accessibilityAttributeValue:`, the
/// entry point assistive technologies use: a cell-backed control answers
/// its role there from its cell, where the property accessor answers
/// `AXUnknown`.
///
/// # Safety
/// `object` is a live accessibility element on the main thread.
unsafe fn attribute(object: &AnyObject, name: &str) -> Option<Retained<NSString>> {
    let name = NSString::from_str(name);
    // SAFETY: the caller upholds the element contract; every accessibility
    // element answers `accessibilityAttributeValue:`.
    let value: Option<Retained<AnyObject>> =
        unsafe { msg_send![object, accessibilityAttributeValue: &*name] };
    value.and_then(|value| value.downcast::<NSString>().ok())
}

/// The object that answers `object`'s role and value: a cell-based control
/// (an `NSButton` checkbox) reports `AXUnknown` and no value itself, and its
/// cell carries them.
///
/// # Safety
/// `object` is a live accessibility element on the main thread.
unsafe fn role_source(object: &AnyObject) -> Retained<AnyObject> {
    let own = cocoa_ui::objc2::Message::retain(object);
    // SAFETY: the caller upholds the element contract.
    let reported = unsafe { attribute(object, "AXRole") };
    if reported
        .as_deref()
        .is_some_and(|role| role.to_string() != "AXUnknown")
    {
        return own;
    }
    // SAFETY: `respondsToSelector:` is defined on every `NSObject`; `cell`
    // is sent only to an object that answers it, and returns its live cell.
    unsafe {
        let has_cell: bool = msg_send![object, respondsToSelector: cocoa_ui::objc2::sel!(cell)];
        if !has_cell {
            return own;
        }
        let cell: Option<Retained<AnyObject>> = msg_send![object, cell];
        cell.unwrap_or(own)
    }
}

fn string(value: Option<Retained<NSString>>) -> Option<String> {
    value
        .map(|value| value.to_string())
        .filter(|value| !value.is_empty())
}

/// The accesskit role an `NSAccessibility` role and subrole map to.
fn role(role: &str, subrole: Option<&str>) -> Role {
    match (role, subrole) {
        ("AXCheckBox", Some("AXSwitch")) => Role::Switch,
        ("AXTextField", Some("AXSecureTextField")) => Role::PasswordInput,
        ("AXGroup", Some("AXTabPanel")) => Role::TabPanel,
        ("AXPopUpButton" | "AXComboBox", _) => Role::ComboBox,
        ("AXButton" | "AXMenuButton", _) => Role::Button,
        ("AXCheckBox", _) => Role::CheckBox,
        ("AXRadioButton", _) => Role::RadioButton,
        ("AXRadioGroup", _) => Role::RadioGroup,
        ("AXStaticText", _) => Role::Label,
        ("AXHeading", _) => Role::Heading,
        ("AXTextField", _) => Role::TextInput,
        ("AXTextArea", _) => Role::MultilineTextInput,
        ("AXSlider", _) => Role::Slider,
        ("AXIncrementor", _) => Role::SpinButton,
        ("AXImage", _) => Role::Image,
        ("AXLink", _) => Role::Link,
        ("AXList", _) => Role::List,
        ("AXTable", _) => Role::Table,
        ("AXOutline", _) => Role::Tree,
        ("AXRow", _) => Role::Row,
        ("AXCell", _) => Role::Cell,
        ("AXTabGroup", _) => Role::TabList,
        ("AXScrollArea", _) => Role::ScrollView,
        ("AXScrollBar", _) => Role::ScrollBar,
        ("AXProgressIndicator" | "AXLevelIndicator" | "AXBusyIndicator", _) => {
            Role::ProgressIndicator
        }
        ("AXDisclosureTriangle", _) => Role::DisclosureTriangle,
        ("AXColorWell", _) => Role::ColorWell,
        ("AXDateTimeArea", _) => Role::DateTimeInput,
        ("AXToolbar", _) => Role::Toolbar,
        ("AXSplitGroup", _) => Role::Splitter,
        ("AXSheet", _) => Role::Dialog,
        ("AXMenu", _) => Role::Menu,
        ("AXMenuItem", _) => Role::MenuItem,
        ("AXGroup" | "AXLayoutArea" | "AXSplitter", _) => Role::Group,
        ("AXWindow", _) => Role::Window,
        ("AXWebArea", _) => Role::WebView,
        _ => Role::Unknown,
    }
}

/// The element's frame in window coordinates with a top-left origin.
fn bounds(window: &NSWindow, frame: NSRect) -> Rect {
    let in_window = window.convertRectFromScreen(frame);
    let height = window.contentLayoutRect().size.height;
    let top = height - (in_window.origin.y + in_window.size.height);
    Rect::new(
        in_window.origin.x,
        top,
        in_window.origin.x + in_window.size.width,
        top + in_window.size.height,
    )
}

/// Whether `object` implements the `NSAccessibility` property methods.
fn has_properties(object: &AnyObject) -> bool {
    // SAFETY: `respondsToSelector:` is defined on every `NSObject`.
    unsafe {
        msg_send![
            object,
            respondsToSelector: cocoa_ui::objc2::sel!(isAccessibilityElement)
        ]
    }
}

/// The accessibility children of `object`, which implements the property
/// methods.
fn children(object: &AnyObject) -> Vec<Retained<AnyObject>> {
    // SAFETY: see the module documentation.
    let children: Option<Retained<NSArray<AnyObject>>> =
        unsafe { msg_send![object, accessibilityChildren] };
    children.map_or_else(Vec::new, |children| children.to_vec())
}

struct Walk<'a> {
    window: &'a NSWindow,
    nodes: Vec<(NodeId, Node)>,
    elements: Elements,
}

impl Walk<'_> {
    /// Visits `object`, appending the ids of the elements it exposes — itself
    /// when it is an element, otherwise its exposed descendants — to `out`.
    fn visit(&mut self, object: Retained<AnyObject>, out: &mut Vec<NodeId>) {
        if !has_properties(&object) {
            tracing::debug!(
                class = %object.class().name().to_string_lossy(),
                "the accessibility walk leaves out an element whose tree lives in another process"
            );
            return;
        }
        // SAFETY: see the module documentation.
        let is_element: bool = unsafe { msg_send![&*object, isAccessibilityElement] };
        if !is_element {
            for child in children(&object) {
                self.visit(child, out);
            }
            return;
        }
        let id = node_id(&object);
        let mut node = self.node(&object);
        let mut own = Vec::new();
        for child in children(&object) {
            self.visit(child, &mut own);
        }
        node.set_children(own);
        let actions = actions(node.role());
        for action in actions {
            node.add_action(*action);
        }
        out.push(id);
        self.nodes.push((id, node));
        self.elements.insert(id, Element { object, actions });
    }

    fn node(&self, object: &AnyObject) -> Node {
        // SAFETY: see the module documentation.
        let role_source = unsafe { role_source(object) };
        // SAFETY: see the module documentation.
        let (ax_role, subrole, label, title, help, enabled, selected, frame) = unsafe {
            let ax_role = attribute(&role_source, "AXRole");
            let subrole = attribute(&role_source, "AXSubrole");
            let label: Option<Retained<NSString>> = msg_send![object, accessibilityLabel];
            let title: Option<Retained<NSString>> = msg_send![object, accessibilityTitle];
            let help: Option<Retained<NSString>> = msg_send![object, accessibilityHelp];
            let enabled: bool = msg_send![object, isAccessibilityEnabled];
            let selected: bool = msg_send![object, isAccessibilitySelected];
            let frame: NSRect = msg_send![object, accessibilityFrame];
            (
                ax_role, subrole, label, title, help, enabled, selected, frame,
            )
        };
        let ax_role = string(ax_role).unwrap_or_default();
        let subrole = string(subrole);
        let role = role(&ax_role, subrole.as_deref());
        let mut node = Node::new(role);
        let class = object.class().name().to_string_lossy();
        node.set_class_name(subrole.map_or_else(
            || format!("{class} {ax_role}"),
            |subrole| format!("{class} {ax_role}/{subrole}"),
        ));
        if let Some(label) = string(label).or_else(|| string(title)) {
            node.set_label(label);
        }
        if let Some(help) = string(help) {
            node.set_description(help);
        }
        // Read the owning element, not the cell that supplies its role.
        if let Some(identifier) = object
            .downcast_ref::<NSView>()
            .and_then(cocoa_ui::view::accessibility_identifier)
            .filter(|id| !id.is_empty())
        {
            node.set_author_id(identifier);
        }
        if !enabled {
            node.set_disabled();
        }
        if selected {
            node.set_selected(true);
        }
        node.set_bounds(bounds(self.window, frame));
        Self::value(&role_source, role, &mut node);
        node
    }

    /// Reads the element's value: text, a number with its range, or a
    /// toggle state.
    fn value(object: &AnyObject, role: Role, node: &mut Node) {
        // SAFETY: see the module documentation.
        let value: Option<Retained<AnyObject>> = unsafe { msg_send![object, accessibilityValue] };
        let Some(value) = value else { return };
        if let Some(text) = value.downcast_ref::<NSString>() {
            let text = text.to_string();
            // AppKit exposes `AXStaticText` content through `accessibilityValue`
            // rather than `accessibilityLabel`; mirror it onto AccessKit's
            // `label` so `Role::Label` queries match UIKit and Hydrolysis.
            if role == Role::Label && node.label().is_none() && !text.is_empty() {
                node.set_label(text.clone());
            }
            node.set_value(text);
        } else if let Some(number) = value.downcast_ref::<NSNumber>() {
            let number = number.doubleValue();
            match role {
                Role::CheckBox | Role::Switch | Role::RadioButton => {
                    node.set_toggled(match number {
                        0.0 => Toggled::False,
                        1.0 => Toggled::True,
                        _ => Toggled::Mixed,
                    });
                }
                _ => {
                    node.set_numeric_value(number);
                    node.set_value(format_number(number));
                    // SAFETY: see the module documentation.
                    let (min, max): (Option<Retained<AnyObject>>, Option<Retained<AnyObject>>) = unsafe {
                        (
                            msg_send![object, accessibilityMinValue],
                            msg_send![object, accessibilityMaxValue],
                        )
                    };
                    if let Some(min) = min
                        .as_deref()
                        .and_then(|min| min.downcast_ref::<NSNumber>())
                    {
                        node.set_min_numeric_value(min.doubleValue());
                    }
                    if let Some(max) = max
                        .as_deref()
                        .and_then(|max| max.downcast_ref::<NSNumber>())
                    {
                        node.set_max_numeric_value(max.doubleValue());
                    }
                }
            }
        }
    }
}

/// A number as the platform's value text shows it: integral values without
/// a fraction.
fn format_number(number: f64) -> String {
    if number.fract() == 0.0 {
        format!("{number:.0}")
    } else {
        format!("{number}")
    }
}

/// The element holding keyboard focus: the window's first responder, or the
/// field a field editor edits.
fn focused(window: &NSWindow, elements: &Elements) -> Option<NodeId> {
    let responder = window.firstResponder()?;
    let responder: &AnyObject = responder.as_ref();
    let id = node_id(responder);
    if elements.contains_key(&id) {
        return Some(id);
    }
    // SAFETY: `isKindOfClass:` is defined on every `NSObject`; it is sent on
    // the main thread to the window's live first responder.
    let is_text: bool =
        unsafe { msg_send![responder, isKindOfClass: cocoa_ui::objc2_app_kit::NSText::class()] };
    if !is_text {
        return None;
    }
    // SAFETY: a field editor is an `NSText` whose `delegate` is the field it
    // edits; the responder was just checked to be an `NSText`, and the message
    // is sent on the main thread to the window's live first responder.
    let delegate: Option<Retained<AnyObject>> = unsafe { msg_send![responder, delegate] };
    delegate
        .map(|delegate| node_id(&delegate))
        .filter(|id| elements.contains_key(id))
}

/// Walks `window`'s accessibility hierarchy under `root`.
pub(super) fn snapshot(window: &NSWindow, root: &NSView) -> Snapshot {
    let mut walk = Walk {
        window,
        nodes: Vec::new(),
        elements: Elements::new(),
    };
    let window_object: &AnyObject = window.as_ref();
    let window_id = node_id(window_object);
    let mut top = Vec::new();
    let root: Retained<NSView> = Retained::from(root);
    let root: Retained<AnyObject> =
        Retained::into_super(Retained::into_super(Retained::into_super(root)));
    walk.visit(root, &mut top);
    let mut window_node = Node::new(Role::Window);
    window_node.set_children(top);
    walk.nodes.push((window_id, window_node));
    let focus = focused(window, &walk.elements);
    Snapshot {
        update: TreeUpdate {
            nodes: walk.nodes,
            tree: Some(TreeInfo::new(window_id)),
            tree_id: TreeId::ROOT,
            focus: focus.unwrap_or(window_id),
        },
        elements: walk.elements,
        focus,
    }
}

/// Performs `request` on the element it targets, returning whether the
/// element advertises the action.
///
/// The advertised action is the handled signal because `AppKit`'s perform
/// methods do not report one: a cell-based checkbox answers
/// `accessibilityPerformPress` with `NO` after its press has flipped its
/// state.
pub(super) fn perform(elements: &Elements, request: &ActionRequest) -> bool {
    let Some(element) = elements.get(&request.target_node) else {
        return false;
    };
    if !element.actions.contains(&request.action) {
        return false;
    }
    let object: &AnyObject = &element.object;
    // SAFETY: see the module documentation.
    unsafe {
        match (request.action, &request.data) {
            (Action::Click, _) => {
                let _: Bool = msg_send![object, accessibilityPerformPress];
            }
            (Action::Increment, _) => {
                let _: Bool = msg_send![object, accessibilityPerformIncrement];
            }
            (Action::Decrement, _) => {
                let _: Bool = msg_send![object, accessibilityPerformDecrement];
            }
            (Action::Focus, _) => {
                let () = msg_send![object, setAccessibilityFocused: true];
            }
            (Action::SetValue, Some(ActionData::Value(value))) => {
                let value = NSString::from_str(value);
                let () = msg_send![object, setAccessibilityValue: &*value];
            }
            (action, data) => contract_violation!(
                "an advertised accessibility action {action:?} arrived without the data it needs: {data:?}"
            ),
        }
    }
    true
}
