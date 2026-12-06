//! The session's accesskit view of a platform accessibility hierarchy,
//! shared by the `AppKit` and `UIKit` walks.

use std::collections::HashMap;

use accesskit::{Action, NodeId, Role, TreeUpdate};
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::objc2::runtime::AnyObject;

/// An element of the last snapshot and the actions its node advertises.
pub(super) struct Element {
    pub(super) object: Retained<AnyObject>,
    pub(super) actions: &'static [Action],
}

/// The elements of the last snapshot, by the node id it gave them.
pub(super) type Elements = HashMap<NodeId, Element>;

/// The accesskit actions a node of `role` advertises.
pub(super) const fn actions(role: Role) -> &'static [Action] {
    match role {
        Role::Button
        | Role::Link
        | Role::ComboBox
        | Role::CheckBox
        | Role::Switch
        | Role::RadioButton
        | Role::MenuItem
        | Role::DisclosureTriangle
        | Role::Cell
        | Role::Row => &[Action::Click],
        Role::Slider | Role::SpinButton => &[Action::Increment, Action::Decrement],
        Role::TextInput | Role::MultilineTextInput | Role::PasswordInput => {
            &[Action::SetValue, Action::Focus]
        }
        _ => &[],
    }
}

/// One walk of the window's accessibility hierarchy.
pub(super) struct Snapshot {
    pub(super) update: TreeUpdate,
    pub(super) elements: Elements,
    pub(super) focus: Option<NodeId>,
}

/// The node id of `object`: its address, stable while the object lives.
pub(super) fn node_id(object: &AnyObject) -> NodeId {
    NodeId((&raw const *object) as u64)
}
