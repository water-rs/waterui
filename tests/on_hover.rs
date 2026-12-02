//! End-to-end pointer hover tests for [`ViewExt::on_hover`] through `waterui-testing`.

use std::cell::RefCell;
use std::rc::Rc;

use waterui::Binding;
use waterui::Signal as _;
use waterui::State;
use waterui::ViewExt as _;
use waterui::accessibility::AccessibilityRole;
use waterui::component::{spacer, text, vstack};
use waterui_testing::{Role, TestStyle, ui};

#[test]
fn on_hover_mirrors_enter_and_exit_into_binding() {
    let is_hovered = Binding::bool(false);
    let transitions: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
    let state_handle = is_hovered.clone();
    let log = Rc::clone(&transitions);

    let mut app = ui()
        .theme(TestStyle::default())
        .viewport(400, 300)
        .mount_offscreen(move || {
            let log = Rc::clone(&log);
            vstack((
                text("Hover target")
                    .width(160.0)
                    .height(60.0)
                    .a11y_role(AccessibilityRole::Button)
                    .a11y_label("Hover target")
                    .on_hover(move |hovered: bool, State(flag): State<Binding<bool>>| {
                        log.borrow_mut().push(hovered);
                        flag.set(hovered);
                    })
                    .state(&state_handle),
                spacer().height(20.0),
                text("Outside target")
                    .width(160.0)
                    .height(60.0)
                    .a11y_role(AccessibilityRole::Button)
                    .a11y_label("Outside target"),
            ))
        });

    assert!(!is_hovered.snapshot());
    assert!(transitions.borrow().is_empty());

    app.query().role(Role::BUTTON).label("Hover target").hover();
    assert!(is_hovered.snapshot());
    assert_eq!(&*transitions.borrow(), &[true]);

    app.query()
        .role(Role::BUTTON)
        .label("Outside target")
        .hover();
    assert!(!is_hovered.snapshot());
    assert_eq!(&*transitions.borrow(), &[true, false]);

    app.query().role(Role::BUTTON).label("Hover target").hover();
    assert!(is_hovered.snapshot());
    assert_eq!(&*transitions.borrow(), &[true, false, true]);
}
