//! The session's semantics on `UIKit`: the window's `UIAccessibility`
//! hierarchy as an accesskit tree, walked the way `VoiceOver` reads it — an
//! element is a leaf, a container's `accessibilityElements` (or, by
//! default, its subviews) are its children — and accesskit actions
//! performed on its elements.
//!
//! # Safety
//!
//! Every message here is a `UIAccessibility` informal-protocol method sent
//! on the main thread to an element the hierarchy itself returned; the
//! elements are retained for as long as the snapshot that names them.

use accesskit::{
    Action, ActionData, ActionRequest, Node, NodeId, Rect, Role, Toggled, TreeId, TreeInfo,
    TreeUpdate,
};
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::objc2::runtime::{AnyObject, Bool};
use cocoa_ui::objc2::{ClassType, msg_send};
use cocoa_ui::objc2_core_foundation::{CGPoint, CGRect};
use cocoa_ui::objc2_foundation::{NSArray, NSString};
use cocoa_ui::objc2_ui_kit::{
    UIAccessibilityTraitAdjustable, UIAccessibilityTraitButton, UIAccessibilityTraitHeader,
    UIAccessibilityTraitImage, UIAccessibilityTraitKeyboardKey, UIAccessibilityTraitLink,
    UIAccessibilityTraitNotEnabled, UIAccessibilityTraitSearchField, UIAccessibilityTraitSelected,
    UIAccessibilityTraitStaticText, UIAccessibilityTraitTabBar, UIAccessibilityTraitToggleButton,
    UIAccessibilityTraits, UISwitch, UITextField, UITextView, UIView, UIWindow,
};
use waterui_core::contract_violation;

use super::input::{first_responder, tap};
use super::semantics::{Element, Elements, Snapshot, actions, node_id};

fn string(value: Option<Retained<NSString>>) -> Option<String> {
    value
        .map(|value| value.to_string())
        .filter(|value| !value.is_empty())
}

fn is_kind<T: ClassType>(object: &AnyObject) -> bool {
    // SAFETY: `isKindOfClass:` is defined on every `NSObject`.
    unsafe { msg_send![object, isKindOfClass: T::class()] }
}

/// Whether `traits` holds `wanted`.
const fn has(traits: UIAccessibilityTraits, wanted: UIAccessibilityTraits) -> bool {
    traits & wanted != 0
}

/// The accesskit role of an element: its control class first, then its
/// traits.
fn role(object: &AnyObject, traits: UIAccessibilityTraits) -> Role {
    // SAFETY: the trait constants are immutable framework statics.
    let (header, adjustable, search, link, toggle, button, key, image, tab_bar, static_text) = unsafe {
        (
            UIAccessibilityTraitHeader,
            UIAccessibilityTraitAdjustable,
            UIAccessibilityTraitSearchField,
            UIAccessibilityTraitLink,
            UIAccessibilityTraitToggleButton,
            UIAccessibilityTraitButton,
            UIAccessibilityTraitKeyboardKey,
            UIAccessibilityTraitImage,
            UIAccessibilityTraitTabBar,
            UIAccessibilityTraitStaticText,
        )
    };
    if is_kind::<UISwitch>(object) || has(traits, toggle) {
        return Role::Switch;
    }
    if is_kind::<UITextField>(object) {
        // SAFETY: `isSecureTextEntry` is `UITextInputTraits` on `UITextField`.
        let secure: bool = unsafe { msg_send![object, isSecureTextEntry] };
        return if secure {
            Role::PasswordInput
        } else {
            Role::TextInput
        };
    }
    if is_kind::<UITextView>(object) {
        return Role::MultilineTextInput;
    }
    if has(traits, header) {
        Role::Heading
    } else if has(traits, adjustable) {
        Role::Slider
    } else if has(traits, search) {
        Role::SearchInput
    } else if has(traits, link) {
        Role::Link
    } else if has(traits, button) || has(traits, key) {
        Role::Button
    } else if has(traits, image) {
        Role::Image
    } else if has(traits, tab_bar) {
        Role::TabList
    } else if has(traits, static_text) {
        Role::Label
    } else {
        Role::Unknown
    }
}

/// The element's frame in window coordinates.
fn bounds(window: &UIWindow, frame: CGRect) -> Rect {
    let frame = window.convertRect_fromWindow(frame, None);
    Rect::new(
        frame.origin.x,
        frame.origin.y,
        frame.origin.x + frame.size.width,
        frame.origin.y + frame.size.height,
    )
}

/// The accessibility children of a non-element: its
/// `accessibilityElements`, or a view's subviews by default.
fn children(object: &AnyObject) -> Vec<Retained<AnyObject>> {
    // SAFETY: see the module documentation.
    let elements: Option<Retained<NSArray<AnyObject>>> =
        unsafe { msg_send![object, accessibilityElements] };
    if let Some(elements) = elements {
        return elements.to_vec();
    }
    object
        .downcast_ref::<UIView>()
        .map_or_else(Vec::new, |view| {
            view.subviews()
                .iter()
                .map(|child| {
                    Retained::into_super(Retained::into_super(Retained::into_super(child)))
                })
                .collect()
        })
}

struct Walk<'a> {
    window: &'a UIWindow,
    nodes: Vec<(NodeId, Node)>,
    elements: Elements,
}

impl Walk<'_> {
    fn visit(&mut self, object: Retained<AnyObject>, out: &mut Vec<NodeId>) {
        if object
            .downcast_ref::<UIView>()
            .is_some_and(UIView::isHidden)
        {
            return;
        }
        // SAFETY: see the module documentation.
        let (hidden, is_element): (bool, bool) = unsafe {
            (
                msg_send![&*object, accessibilityElementsHidden],
                msg_send![&*object, isAccessibilityElement],
            )
        };
        if hidden {
            return;
        }
        if !is_element {
            for child in children(&object) {
                self.visit(child, out);
            }
            return;
        }
        let id = node_id(&object);
        let mut node = self.node(&object);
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
        let (traits, label, value, hint, frame) = unsafe {
            let traits: UIAccessibilityTraits = msg_send![object, accessibilityTraits];
            let label: Option<Retained<NSString>> = msg_send![object, accessibilityLabel];
            let value: Option<Retained<NSString>> = msg_send![object, accessibilityValue];
            let hint: Option<Retained<NSString>> = msg_send![object, accessibilityHint];
            let frame: CGRect = msg_send![object, accessibilityFrame];
            (traits, label, value, hint, frame)
        };
        let role = role(object, traits);
        let mut node = Node::new(role);
        node.set_class_name(format!(
            "{} traits={traits:#x}",
            object.class().name().to_string_lossy()
        ));
        if let Some(label) = string(label) {
            node.set_label(label);
        }
        if let Some(hint) = string(hint) {
            node.set_description(hint);
        }
        // SAFETY: the trait constants are immutable framework statics.
        let (selected, not_enabled) =
            unsafe { (UIAccessibilityTraitSelected, UIAccessibilityTraitNotEnabled) };
        if has(traits, selected) {
            node.set_selected(true);
        }
        if has(traits, not_enabled) {
            node.set_disabled();
        }
        node.set_bounds(bounds(self.window, frame));
        if let Some(value) = string(value) {
            match (role, value.as_str()) {
                (Role::Switch, "1") => node.set_toggled(Toggled::True),
                (Role::Switch, "0") => node.set_toggled(Toggled::False),
                _ => node.set_value(value),
            }
        }
        node
    }
}

/// Walks `window`'s accessibility hierarchy under `root`.
pub(super) fn snapshot(window: &UIWindow, root: &UIView) -> Snapshot {
    let mut walk = Walk {
        window,
        nodes: Vec::new(),
        elements: Elements::new(),
    };
    let window_object: &AnyObject = window.as_ref();
    let window_id = node_id(window_object);
    let mut top = Vec::new();
    let root: Retained<UIView> = Retained::from(root);
    walk.visit(
        Retained::into_super(Retained::into_super(Retained::into_super(root))),
        &mut top,
    );
    let mut window_node = Node::new(Role::Window);
    window_node.set_children(top);
    walk.nodes.push((window_id, window_node));
    let focus = first_responder(window)
        .map(|responder| node_id(responder.as_ref()))
        .filter(|id| walk.elements.contains_key(id));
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
/// element advertises the action. A press the element does not handle in
/// `accessibilityActivate` becomes a tap at its activation point, what
/// `VoiceOver` does.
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
                let handled: Bool = msg_send![object, accessibilityActivate];
                if !handled.as_bool() {
                    let point: CGPoint = msg_send![object, accessibilityActivationPoint];
                    tap(point);
                }
            }
            (Action::Increment, _) => {
                let () = msg_send![object, accessibilityIncrement];
            }
            (Action::Decrement, _) => {
                let () = msg_send![object, accessibilityDecrement];
            }
            (Action::Focus, _) => {
                let _: Bool = msg_send![object, becomeFirstResponder];
            }
            (Action::SetValue, Some(ActionData::Value(value))) => {
                let _: Bool = msg_send![object, becomeFirstResponder];
                let () = msg_send![object, selectAll: Option::<&AnyObject>::None];
                let value = NSString::from_str(value);
                let () = msg_send![object, insertText: &*value];
            }
            (action, data) => contract_violation!(
                "an advertised accessibility action {action:?} arrived without the data it needs: {data:?}"
            ),
        }
    }
    true
}
