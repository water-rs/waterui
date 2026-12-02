//! Accessibility settings on a view: role, label, value, state.
//!
//! The platform trees (`UIAccessibility` and `NSAccessibility`) agree on the
//! concepts and disagree on the plumbing, so this module keeps one typed
//! [`Role`] and a small set of apply functions; what `UIKit` expresses as
//! trait bits and `AppKit` as role/value attributes is the same request
//! here.
//!
//! # Safety
//!
//! No unsafe code; every setter is a safe property call on the view.

/// What a view is, for assistive technologies.
///
/// The case set is the one the consuming renderer's accessibility
/// vocabulary uses; `traits` (iOS) and `role` (macOS) translate it into
/// each platform's terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Interactive control that triggers an action.
    Button,
    /// Interactive text or element that opens a destination.
    Link,
    /// Non-text visual content.
    Image,
    /// Plain readable text content.
    Text,
    /// Section heading.
    Header,
    /// Document or section heading with its 1-based outline level (`1..=6`).
    Heading(u8),
    /// Section footer.
    Footer,
    /// Landmark for primary site or app navigation.
    Navigation,
    /// Landmark for the main content region.
    Main,
    /// Landmark for search controls or results.
    Search,
    /// Self-contained article or post content.
    Article,
    /// Thematic content section.
    Section,
    /// Container for list items.
    List,
    /// Item within a list.
    ListItem,
    /// Toggleable checkbox control.
    Checkbox,
    /// Mutually exclusive radio button control.
    RadioButton,
    /// On/off switch control.
    Switch,
    /// Adjustable range control.
    Slider,
    /// Read-only progress indicator.
    ProgressBar,
    /// Individual tab selector.
    Tab,
    /// Container that owns a set of tabs.
    TabList,
    /// Content region paired with a tab.
    TabPanel,
    /// Popup or contextual menu.
    Menu,
    /// Action entry inside a menu.
    MenuItem,
    /// Horizontal menu bar container.
    MenuBar,
    /// Checkbox-style menu item.
    MenuItemCheckbox,
    /// Radio-style menu item.
    MenuItemRadio,
    /// Editable or pick-list combo box.
    Combobox,
    /// Selectable option within a list or combo box.
    Option,
    /// Logical grouping container.
    Group,
    /// Modal dialog or alert surface.
    Dialog,
    /// Non-modal status update region.
    Status,
    /// Urgent alert message region.
    Alert,
}

/// A checkbox's check state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checked {
    /// Not checked.
    Unchecked,
    /// Checked.
    Checked,
    /// Neither checked nor unchecked.
    Mixed,
}

/// Formats the combined accessibility help/hint string from optional invalid
/// error text, busy state, and any original platform help/hint. Returns `None`
/// when neither `invalid` nor `busy` is active so callers restore the original
/// string verbatim.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) fn state_announcement(
    invalid: Option<&str>,
    busy: bool,
    original: Option<&str>,
) -> Option<String> {
    if invalid.is_none() && !busy {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(message) = invalid {
        if message.is_empty() {
            parts.push(String::from("Invalid"));
        } else {
            parts.push(format!("Invalid: {message}"));
        }
    }
    if busy {
        parts.push(String::from("Busy"));
    }
    if let Some(original) = original
        && !original.is_empty()
    {
        parts.push(original.to_owned());
    }
    Some(parts.join(", "))
}

/// Callback invoked when an assistive client performs a custom action.
pub type CustomActionHandler = std::rc::Rc<dyn Fn() -> bool>;

/// Descriptor for one child accessibility element hosted inside a view
/// (such as a mark inside a canvas).
#[derive(Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors independent platform accessibility boolean state flags"
)]
pub struct ChildElement {
    /// Stable child identifier used to preserve native accessibility element
    /// identity across updates.
    pub id: u64,
    /// Bounds in the host view's local logical coordinate space.
    pub frame: crate::Rect,
    /// Semantic accessibility role.
    pub role: Role,
    /// Optional spoken label.
    pub label: Option<String>,
    /// Optional spoken value announced beside the label.
    pub value: Option<String>,
    /// Whether the child is disabled.
    pub disabled: bool,
    /// Whether the child is selected.
    pub selected: bool,
    /// Optional check state for toggleable children.
    pub checked: Option<Checked>,
    /// Optional expanded state for collapsible children.
    pub expanded: Option<bool>,
    /// Whether the child is busy.
    pub busy: bool,
    /// Whether the child is hidden from assistive technologies.
    pub hidden: bool,
    /// Optional validation error message (present when invalid).
    pub invalid: Option<String>,
    /// Optional activation callback invoked on assistive press/activate.
    pub activate: Option<std::rc::Rc<dyn Fn()>>,
}

impl std::fmt::Debug for ChildElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildElement")
            .field("id", &self.id)
            .field("frame", &self.frame)
            .field("role", &self.role)
            .field("label", &self.label)
            .field("value", &self.value)
            .field("disabled", &self.disabled)
            .field("selected", &self.selected)
            .field("checked", &self.checked)
            .field("expanded", &self.expanded)
            .field("busy", &self.busy)
            .field("hidden", &self.hidden)
            .field("invalid", &self.invalid)
            .field("has_activate", &self.activate.is_some())
            .finish()
    }
}

#[cfg(target_os = "ios")]
mod imp {
    use std::ptr;
    use std::rc::Rc;

    use block2::RcBlock;
    use objc2::MainThreadOnly as _;
    use objc2::runtime::{AnyObject, Bool};
    use objc2_foundation::{NSArray, NSString};
    use objc2_ui_kit::{
        NSObjectUIAccessibility, NSObjectUIAccessibilityAction,
        UIAccessibilityAnnouncementNotification, UIAccessibilityCustomAction,
        UIAccessibilityIsVoiceOverRunning, UIAccessibilityPostNotification,
        UIAccessibilityTraitAdjustable, UIAccessibilityTraitButton, UIAccessibilityTraitHeader,
        UIAccessibilityTraitImage, UIAccessibilityTraitLink, UIAccessibilityTraitNotEnabled,
        UIAccessibilityTraitSearchField, UIAccessibilityTraitSelected,
        UIAccessibilityTraitStaticText, UIAccessibilityTraitUpdatesFrequently,
        UIAccessibilityTraits, UIView,
    };

    use super::{Checked, CustomActionHandler, Role};

    /// The traits `set_role` manages: the union of everything any role can
    /// add, removed before the role's own are set.
    fn managed_traits() -> UIAccessibilityTraits {
        // SAFETY: the trait constants are immutable `u64`s published by
        // UIKit.
        unsafe {
            UIAccessibilityTraitButton
                | UIAccessibilityTraitLink
                | UIAccessibilityTraitImage
                | UIAccessibilityTraitStaticText
                | UIAccessibilityTraitHeader
                | UIAccessibilityTraitSearchField
                | UIAccessibilityTraitAdjustable
                | UIAccessibilityTraitUpdatesFrequently
        }
    }

    /// The traits `UIKit` gives this role, or `None` when the role has no
    /// `UIKit` equivalent.
    #[must_use]
    pub fn traits(role: Role) -> Option<UIAccessibilityTraits> {
        // SAFETY: the trait constants are immutable `u64`s published by
        // UIKit; reading them is safe.
        Some(unsafe {
            match role {
                Role::Button
                | Role::Checkbox
                | Role::RadioButton
                | Role::Switch
                | Role::Tab
                | Role::MenuItem
                | Role::MenuItemCheckbox
                | Role::MenuItemRadio
                | Role::Combobox => UIAccessibilityTraitButton,
                Role::Link => UIAccessibilityTraitLink,
                Role::Image => UIAccessibilityTraitImage,
                Role::Text | Role::Footer | Role::Article | Role::ListItem => {
                    UIAccessibilityTraitStaticText
                }
                Role::Header | Role::Heading(_) => UIAccessibilityTraitHeader,
                Role::Search => UIAccessibilityTraitSearchField,
                Role::Slider => UIAccessibilityTraitAdjustable,
                Role::ProgressBar => UIAccessibilityTraitUpdatesFrequently,
                Role::Navigation
                | Role::Main
                | Role::Section
                | Role::List
                | Role::TabList
                | Role::TabPanel
                | Role::Menu
                | Role::MenuBar
                | Role::Option
                | Role::Group => 0,
                Role::Dialog | Role::Status | Role::Alert => return None,
            }
        })
    }

    /// Applies `role`'s traits to `view`, replacing any previously managed
    /// ones, and marks it an accessibility element.
    pub fn set_role(view: &UIView, role: Role) {
        let mtm = objc2::MainThreadMarker::from(view);
        let Some(role_traits) = traits(role) else {
            return;
        };
        view.setIsAccessibilityElement(true, mtm);
        if let Some(host) = view.downcast_ref::<crate::uikit::HostView>()
            && matches!(role, Role::Heading(_))
        {
            host.set_combines_accessibility_children(true);
        }
        let mut current = view.accessibilityTraits(mtm);
        let keep_adjustable = view
            .downcast_ref::<crate::uikit::HostView>()
            .is_some_and(crate::uikit::HostView::is_accessibility_adjustable);
        current &= !managed_traits();
        current |= role_traits;
        if keep_adjustable {
            // SAFETY: the trait constant is an immutable `u64` published by UIKit.
            current |= unsafe { UIAccessibilityTraitAdjustable };
        }
        view.setAccessibilityTraits(current, mtm);
    }

    /// Marks `view` an accessibility element and gives it `label`.
    pub fn set_label(view: &UIView, label: &NSString) {
        let mtm = objc2::MainThreadMarker::from(view);
        view.setIsAccessibilityElement(true, mtm);
        view.setAccessibilityLabel(Some(label), mtm);
    }

    /// Marks `view` an accessibility element and gives it `value`.
    pub fn set_value(view: &UIView, value: &NSString) {
        let mtm = objc2::MainThreadMarker::from(view);
        view.setIsAccessibilityElement(true, mtm);
        view.setAccessibilityValue(Some(value), mtm);
    }

    /// Gives `view` a supplemental accessibility hint, or clears it when `None`.
    pub fn set_hint(view: &UIView, hint: Option<&NSString>) {
        let mtm = objc2::MainThreadMarker::from(view);
        if hint.is_some() {
            view.setIsAccessibilityElement(true, mtm);
        }
        view.setAccessibilityHint(hint, mtm);
    }

    /// Sets the `UIAccessibilityCustomAction` list on `view` in declaration order.
    pub fn set_custom_actions(view: &UIView, actions: &[(String, CustomActionHandler)]) {
        let mtm = objc2::MainThreadMarker::from(view);
        if actions.is_empty() {
            view.setAccessibilityCustomActions(None, mtm);
            return;
        }
        view.setIsAccessibilityElement(true, mtm);
        let built: Vec<_> = actions
            .iter()
            .map(|(name, handler)| {
                let handler = Rc::clone(handler);
                let block = RcBlock::new(
                    move |_action: ptr::NonNull<UIAccessibilityCustomAction>| -> Bool {
                        Bool::new(crate::callback::guarded(
                            "UIAccessibilityCustomAction",
                            || handler(),
                        ))
                    },
                );
                // SAFETY: `UIKit` copies the handler block for the action's life;
                // `name` and the block pointer are valid arguments.
                unsafe {
                    UIAccessibilityCustomAction::initWithName_actionHandler(
                        UIAccessibilityCustomAction::alloc(mtm),
                        &NSString::from_str(name),
                        RcBlock::as_ptr(&block),
                    )
                }
            })
            .collect();
        let array = NSArray::from_retained_slice(&built);
        view.setAccessibilityCustomActions(Some(&array), mtm);
    }

    /// Sets or clears `UIAccessibilityTraitAdjustable` on `view`.
    pub fn set_adjustable(view: &UIView, adjustable: bool) {
        let mtm = objc2::MainThreadMarker::from(view);
        if adjustable {
            view.setIsAccessibilityElement(true, mtm);
        }
        let mut current = view.accessibilityTraits(mtm);
        // SAFETY: the trait constant is an immutable `u64` published by UIKit.
        let trait_adjustable = unsafe { UIAccessibilityTraitAdjustable };
        if adjustable {
            current |= trait_adjustable;
        } else {
            current &= !trait_adjustable;
        }
        view.setAccessibilityTraits(current, mtm);
    }

    /// Gives `view` the stable automation identifier UI tests locate it
    /// by — `accessibilityIdentifier`.
    pub fn set_identifier(view: &UIView, identifier: &NSString) {
        // SAFETY: `setAccessibilityIdentifier:` is `NSObject`'s
        // `UIAccessibilityIdentification` method, available on every view.
        unsafe { () = objc2::msg_send![view, setAccessibilityIdentifier: identifier] }
    }

    /// Hides or unhides `view` and its descendants.
    pub fn set_hidden(view: &UIView, hidden: bool) {
        view.setAccessibilityElementsHidden(hidden, objc2::MainThreadMarker::from(view));
    }

    /// Whether `view` and its descendants are hidden.
    #[must_use]
    pub fn hidden(view: &UIView) -> bool {
        view.accessibilityElementsHidden(objc2::MainThreadMarker::from(view))
    }

    /// Marks `view` an accessibility element with no accessible
    /// descendants.
    pub fn exclude_children(view: &UIView) {
        let mtm = objc2::MainThreadMarker::from(view);
        view.setIsAccessibilityElement(true, mtm);
        view.setAccessibilityElementsHidden(true, mtm);
    }

    /// Marks `view` an accessibility element that merges its descendants'
    /// labels in reading order and forwards their actions onto itself.
    pub fn combine_children(view: &UIView) {
        let mtm = objc2::MainThreadMarker::from(view);
        view.setIsAccessibilityElement(true, mtm);
        if let Some(host) = view.downcast_ref::<crate::uikit::HostView>() {
            host.set_combines_accessibility_children(true);
        }
    }

    /// The current accessibility value, if any.
    #[must_use]
    pub fn value(view: &UIView) -> Option<objc2::rc::Retained<NSString>> {
        view.accessibilityValue(objc2::MainThreadMarker::from(view))
    }

    /// The current accessibility hint, if any.
    #[must_use]
    pub fn hint(view: &UIView) -> Option<objc2::rc::Retained<NSString>> {
        view.accessibilityHint(objc2::MainThreadMarker::from(view))
    }

    /// Marks `view` as busy (`"Busy"` hint) or restores `original_hint`.
    pub fn set_busy(view: &UIView, busy: bool, original_hint: Option<&NSString>) {
        let mtm = objc2::MainThreadMarker::from(view);
        let busy_hint = NSString::from_str("Busy");
        view.setAccessibilityHint(
            if busy {
                Some(&*busy_hint)
            } else {
                original_hint
            },
            mtm,
        );
    }

    /// Posts a spoken announcement notification to `VoiceOver`.
    pub fn announce(message: &str, _assertive: bool) {
        if message.is_empty() {
            return;
        }
        let text = NSString::from_str(message);
        // SAFETY: `UIAccessibilityAnnouncementNotification` is an immutable UIKit
        // constant and `NSString` is its documented argument type.
        unsafe {
            UIAccessibilityPostNotification(
                UIAccessibilityAnnouncementNotification,
                Some(AsRef::<AnyObject>::as_ref(&*text)),
            );
        }
    }

    /// Returns whether `VoiceOver` is currently running.
    #[must_use]
    pub fn is_voiceover_running() -> bool {
        UIAccessibilityIsVoiceOverRunning()
    }

    /// Applies the dynamic accessibility state.
    ///
    /// `disabled`, `selected`, `busy`, and `invalid` toggle traits and the
    /// hint; `checked` announces a value. When `checked` is `None` the value
    /// goes back to `original_value`, but only once a check was actually
    /// announced — a value an application set otherwise survives.
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    pub fn apply_state(
        view: &UIView,
        disabled: bool,
        selected: bool,
        checked: Option<Checked>,
        checked_value_written: bool,
        original_value: Option<&NSString>,
        busy: bool,
        invalid: Option<&str>,
        original_hint: Option<&NSString>,
        manage_hint: bool,
    ) {
        let mtm = objc2::MainThreadMarker::from(view);
        view.setIsAccessibilityElement(true, mtm);
        let mut traits = view.accessibilityTraits(mtm);
        // SAFETY: the trait constants are immutable `u64`s published by
        // UIKit; reading them is safe.
        let (not_enabled, selected_trait) =
            unsafe { (UIAccessibilityTraitNotEnabled, UIAccessibilityTraitSelected) };
        traits = if disabled {
            traits | not_enabled
        } else {
            traits & !not_enabled
        };
        traits = if selected {
            traits | selected_trait
        } else {
            traits & !selected_trait
        };
        view.setAccessibilityTraits(traits, mtm);
        if let Some(checked) = checked {
            let text = match checked {
                Checked::Unchecked => "Unchecked",
                Checked::Checked => "Checked",
                Checked::Mixed => "Mixed",
            };
            view.setAccessibilityValue(Some(&NSString::from_str(text)), mtm);
        } else if checked_value_written {
            view.setAccessibilityValue(original_value, mtm);
        }
        if manage_hint {
            let original_hint_text = original_hint.map(NSString::to_string);
            if let Some(composed) =
                super::state_announcement(invalid, busy, original_hint_text.as_deref())
            {
                let hint = NSString::from_str(&composed);
                view.setAccessibilityHint(Some(&hint), mtm);
            } else {
                view.setAccessibilityHint(original_hint, mtm);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::rc::Rc;

    use block2::RcBlock;
    use objc2::AnyThread as _;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, ProtocolObject};
    use objc2_app_kit::{
        NSAccessibility, NSAccessibilityAnnouncementKey,
        NSAccessibilityAnnouncementRequestedNotification, NSAccessibilityButtonRole,
        NSAccessibilityCheckBoxRole, NSAccessibilityComboBoxRole, NSAccessibilityCustomAction,
        NSAccessibilityGroupRole, NSAccessibilityHeadingRole, NSAccessibilityImageRole,
        NSAccessibilityLinkRole, NSAccessibilityListRole, NSAccessibilityMenuBarRole,
        NSAccessibilityMenuItemRole, NSAccessibilityMenuRole,
        NSAccessibilityPostNotificationWithUserInfo, NSAccessibilityPriorityKey,
        NSAccessibilityPriorityLevel, NSAccessibilityProgressIndicatorRole,
        NSAccessibilityRadioButtonRole, NSAccessibilityRole, NSAccessibilitySliderRole,
        NSAccessibilityStaticTextRole, NSAccessibilityTabGroupRole, NSApplication, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

    use super::{Checked, CustomActionHandler, Role};

    /// The `NSAccessibility` role this role is announced as, or `None` when
    /// `AppKit` has no equivalent.
    ///
    /// # Safety
    ///
    /// The `extern` role constants are immutable `NSString`s published by
    /// `AppKit`; reading them is safe.
    #[must_use]
    pub fn role(role: Role) -> Option<&'static NSAccessibilityRole> {
        // SAFETY: reading an immutable string constant exported by AppKit.
        Some(unsafe {
            match role {
                Role::Button | Role::Tab => NSAccessibilityButtonRole,
                Role::Link => NSAccessibilityLinkRole,
                Role::Image => NSAccessibilityImageRole,
                Role::Text => NSAccessibilityStaticTextRole,
                Role::Heading(_) => NSAccessibilityHeadingRole,
                Role::List => NSAccessibilityListRole,
                Role::Checkbox | Role::MenuItemCheckbox => NSAccessibilityCheckBoxRole,
                Role::RadioButton | Role::MenuItemRadio => NSAccessibilityRadioButtonRole,
                Role::Slider => NSAccessibilitySliderRole,
                Role::ProgressBar => NSAccessibilityProgressIndicatorRole,
                Role::TabList => NSAccessibilityTabGroupRole,
                Role::Menu => NSAccessibilityMenuRole,
                Role::MenuItem => NSAccessibilityMenuItemRole,
                Role::MenuBar => NSAccessibilityMenuBarRole,
                Role::Combobox => NSAccessibilityComboBoxRole,
                Role::Header
                | Role::Footer
                | Role::Navigation
                | Role::Main
                | Role::Search
                | Role::Article
                | Role::Section
                | Role::ListItem
                | Role::Switch
                | Role::TabPanel
                | Role::Option
                | Role::Group
                | Role::Status
                | Role::Alert => NSAccessibilityGroupRole,
                Role::Dialog => return None,
            }
        })
    }

    /// Applies `role` to `element` and marks it an accessibility element.
    pub fn set_role(element: &ProtocolObject<dyn NSAccessibility>, role: Role) {
        element.setAccessibilityElement(true);
        if let Some(ax_role) = self::role(role) {
            element.setAccessibilityRole(Some(ax_role));
        }
        match role {
            Role::Status => {
                element.setAccessibilitySubrole(Some(&NSString::from_str("AXApplicationStatus")));
            }
            Role::Alert => {
                element.setAccessibilitySubrole(Some(&NSString::from_str("AXApplicationAlert")));
            }
            _ => {}
        }
        let heading_level = match role {
            Role::Heading(level) if level > 0 => Some(level),
            _ => None,
        };
        let any: &AnyObject = element.as_ref();
        if let Some(label) = any.downcast_ref::<crate::appkit::Label>() {
            label.set_heading_level(heading_level);
        } else {
            if let Some(host) = any.downcast_ref::<crate::appkit::HostView>() {
                host.set_combines_accessibility_title(heading_level.is_some());
            }
            if let Some(level) = heading_level {
                let number = NSNumber::new_i32(i32::from(level));
                // SAFETY: `NSNumber` is a valid property-list object for `AXHeading`'s `AXValue`.
                unsafe {
                    element.setAccessibilityValue(Some(AsRef::<AnyObject>::as_ref(&*number)));
                }
            }
        }
    }

    /// Marks `element` an accessibility element and gives it `label`.
    pub fn set_label(element: &ProtocolObject<dyn NSAccessibility>, label: &NSString) {
        element.setAccessibilityElement(true);
        element.setAccessibilityLabel(Some(label));
    }

    /// Marks `element` an accessibility element and gives it `value`.
    pub fn set_value(element: &ProtocolObject<dyn NSAccessibility>, value: &NSString) {
        element.setAccessibilityElement(true);
        // SAFETY: `NSString` is a valid property-list object.
        unsafe { element.setAccessibilityValue(Some(AsRef::<AnyObject>::as_ref(value))) };
    }

    /// Gives `element` a supplemental accessibility help string, or clears it
    /// when `None`.
    pub fn set_hint(element: &ProtocolObject<dyn NSAccessibility>, hint: Option<&NSString>) {
        if hint.is_some() {
            element.setAccessibilityElement(true);
        }
        element.setAccessibilityHelp(hint);
    }

    /// The current accessibility help string, if any.
    #[must_use]
    pub fn hint(element: &ProtocolObject<dyn NSAccessibility>) -> Option<Retained<NSString>> {
        element.accessibilityHelp()
    }

    /// Sets the `NSAccessibilityCustomAction` list on `element` in declaration
    /// order.
    pub fn set_custom_actions(
        element: &ProtocolObject<dyn NSAccessibility>,
        actions: &[(String, CustomActionHandler)],
    ) {
        if actions.is_empty() {
            element.setAccessibilityCustomActions(None);
            return;
        }
        element.setAccessibilityElement(true);
        let built: Vec<_> = actions
            .iter()
            .map(|(name, handler)| {
                let handler = Rc::clone(handler);
                let block = RcBlock::new(move || -> Bool {
                    Bool::new(crate::callback::guarded(
                        "NSAccessibilityCustomAction",
                        || handler(),
                    ))
                });
                NSAccessibilityCustomAction::initWithName_handler(
                    NSAccessibilityCustomAction::alloc(),
                    &NSString::from_str(name),
                    Some(&*block),
                )
            })
            .collect();
        let array = NSArray::from_retained_slice(&built);
        element.setAccessibilityCustomActions(Some(&array));
    }

    /// Gives `element` the stable automation identifier UI tests locate
    /// it by — `accessibilityIdentifier`.
    pub fn set_identifier(element: &ProtocolObject<dyn NSAccessibility>, identifier: &NSString) {
        element.setAccessibilityIdentifier(Some(identifier));
    }

    /// Hides or unhides `element`: hiding removes it (and, for a
    /// [`HostView`](crate::appkit::HostView), its descendant views) from the
    /// accessibility tree.
    pub fn set_hidden(element: &ProtocolObject<dyn NSAccessibility>, hidden: bool) {
        let any: &AnyObject = element.as_ref();
        if let Some(host) = any.downcast_ref::<crate::appkit::HostView>() {
            host.set_accessibility_hidden(hidden);
        }
        element.setAccessibilityElement(!hidden);
    }

    /// Marks `element` an accessibility element with no accessible
    /// children.
    pub fn exclude_children(element: &ProtocolObject<dyn NSAccessibility>) {
        element.setAccessibilityElement(true);
        let any: &AnyObject = element.as_ref();
        if let Some(host) = any.downcast_ref::<crate::appkit::HostView>() {
            host.set_excludes_accessibility_children(true);
        }
        // SAFETY: an empty `NSArray` is a valid children list.
        unsafe { element.setAccessibilityChildren(Some(&NSArray::new())) };
    }

    /// Marks `element` an accessibility element that merges its descendants'
    /// labels in reading order and forwards their actions onto itself, hiding
    /// the merged descendants as standalone children.
    pub fn combine_children(element: &ProtocolObject<dyn NSAccessibility>) {
        element.setAccessibilityElement(true);
        if element.accessibilityRole().is_none() {
            // SAFETY: reading an immutable string constant exported by AppKit.
            element.setAccessibilityRole(Some(unsafe { NSAccessibilityGroupRole }));
        }
        let any: &AnyObject = element.as_ref();
        if let Some(host) = any.downcast_ref::<crate::appkit::HostView>() {
            host.set_combines_accessibility_children(true);
        } else {
            // SAFETY: an empty `NSArray` is a valid children list.
            unsafe { element.setAccessibilityChildren(Some(&NSArray::new())) };
        }
    }

    /// Whether `element` is in the accessibility tree.
    #[must_use]
    pub fn is_element(element: &ProtocolObject<dyn NSAccessibility>) -> bool {
        element.isAccessibilityElement()
    }

    /// Marks `element` as busy (`"Busy"` help text) or clears it.
    pub fn set_busy(element: &ProtocolObject<dyn NSAccessibility>, busy: bool) {
        let busy_label = NSString::from_str("Busy");
        element.setAccessibilityHelp(if busy { Some(&*busy_label) } else { None });
    }

    /// Posts an `NSAccessibilityAnnouncementRequestedNotification` to `VoiceOver`.
    pub fn announce(message: &str, assertive: bool) {
        if message.is_empty() {
            return;
        }
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let text = NSString::from_str(message);
        let priority = if assertive {
            NSAccessibilityPriorityLevel::High
        } else {
            NSAccessibilityPriorityLevel::Medium
        };
        let priority_num = NSNumber::new_isize(priority.0);
        // SAFETY: the `NSAccessibility*Key` and notification constants are
        // immutable `NSString`s published by AppKit; `NSString` and `NSNumber`
        // are their documented userInfo value types.
        unsafe {
            let user_info = NSDictionary::from_slices(
                &[NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey],
                &[
                    AsRef::<AnyObject>::as_ref(&*text),
                    AsRef::<AnyObject>::as_ref(&*priority_num),
                ],
            );
            NSAccessibilityPostNotificationWithUserInfo(
                AsRef::<AnyObject>::as_ref(&*app),
                NSAccessibilityAnnouncementRequestedNotification,
                Some(&user_info),
            );
        }
    }

    /// Returns whether `VoiceOver` is currently enabled.
    #[must_use]
    pub fn is_voiceover_running() -> bool {
        NSWorkspace::sharedWorkspace().isVoiceOverEnabled()
    }

    /// Applies the dynamic accessibility state: enabled, selected, checked,
    /// expanded, busy, invalid.
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    pub fn apply_state(
        element: &ProtocolObject<dyn NSAccessibility>,
        disabled: bool,
        selected: bool,
        checked: Option<Checked>,
        expanded: Option<bool>,
        busy: bool,
        invalid: Option<&str>,
        original_help: Option<&NSString>,
        manage_help: bool,
    ) {
        element.setAccessibilityElement(true);
        element.setAccessibilityEnabled(!disabled);
        element.setAccessibilitySelected(selected);
        if let Some(checked) = checked {
            let (value, description) = match checked {
                Checked::Unchecked => (0, "Unchecked"),
                Checked::Checked => (1, "Checked"),
                Checked::Mixed => (-1, "Mixed"),
            };
            let number = NSNumber::new_i32(value);
            // SAFETY: `NSNumber` is a valid property-list object.
            unsafe { element.setAccessibilityValue(Some(AsRef::<AnyObject>::as_ref(&*number))) };
            element.setAccessibilityValueDescription(Some(&NSString::from_str(description)));
        }
        if let Some(expanded) = expanded {
            element.setAccessibilityExpanded(expanded);
        }
        if manage_help {
            let original_help_text = original_help.map(NSString::to_string).filter(|help| {
                element
                    .accessibilityLabel()
                    .is_none_or(|label| label.to_string() != *help)
            });
            if let Some(composed) =
                super::state_announcement(invalid, busy, original_help_text.as_deref())
            {
                let help = NSString::from_str(&composed);
                element.setAccessibilityHelp(Some(&help));
            } else {
                element.setAccessibilityHelp(original_help);
            }
        }
    }
}

pub use imp::*;
