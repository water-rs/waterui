//! A `ValidatableView` exposes validation errors through `AccessibilityState`
//! and omits its error row while valid.

use std::time::Duration;

use waterui::{Binding, Signal, Str, View};
use waterui_controls::text_field::TextField;
use waterui_form::secure::{Secure, secure};
use waterui_form::valid::{Plain, Required, RequiredError, ValidatableView};
use waterui_testing::{Role, SemanticApp, UiBuilder};

fn email_view() -> impl View {
    let value = Binding::container(waterui::Str::from("a@b.c"));
    ValidatableView::new(TextField::new("Email", &value), Plain(Required))
}

#[waterui::test(email_view)]
fn invalid_write_shows_error(app: &mut SemanticApp) {
    // While valid, the field is not invalid and no empty error label exists
    // (only the field's own "Email" label).
    let initial = app.query().role(Role::TEXT_INPUT).label("Email").single();
    assert!(!initial.node().invalid());
    assert_eq!(initial.node().error_message(), None);
    assert_eq!(
        app.query().role(Role::LABEL).single().node().label(),
        Some("Email")
    );

    // Clearing the value fails `Required`: the field reports invalid + error text.
    app.query()
        .role(Role::TEXT_INPUT)
        .label("Email")
        .set_text("");
    app.query()
        .role(Role::LABEL)
        .label("Value is required.")
        .assert_exists_within(Duration::from_millis(200));

    let invalid_field = app.query().role(Role::TEXT_INPUT).label("Email").single();
    assert!(invalid_field.node().invalid());
    assert_eq!(
        invalid_field.node().error_message(),
        Some("Value is required.")
    );
    // Visual error row is hidden from accessibility so only the linked error
    // message node exists.
    let _ = app
        .query()
        .role(Role::LABEL)
        .label("Value is required.")
        .single();

    // Restoring a valid value clears invalid state and omits the error node.
    app.query()
        .role(Role::TEXT_INPUT)
        .label("Email")
        .set_text("user@example.com");
    app.query()
        .role(Role::LABEL)
        .label("Value is required.")
        .assert_not_exists_within(Duration::from_millis(200));
    assert_eq!(
        app.query().role(Role::LABEL).single().node().label(),
        Some("Email")
    );
    let valid_field = app.query().role(Role::TEXT_INPUT).label("Email").single();
    assert!(!valid_field.node().invalid());
    assert_eq!(valid_field.node().error_message(), None);
}

#[waterui::form]
struct SignUpForm {
    #[form(label = "Account Email", prompt = "you@example.com")]
    email: Str,
    #[form(skip)]
    revision: u64,
}

#[waterui::test]
fn validatable_derived_form_exposes_and_clears_errors(ui: UiBuilder) {
    let form_state = Binding::container(SignUpForm {
        email: Str::from("ada@example.com"),
        revision: 1,
    });
    let form_for_view = form_state.clone();
    let mut app = ui.mount(move || {
        ValidatableView::new(waterui::form::form(&form_for_view), |data: SignUpForm| {
            (!data.email.trim().is_empty())
                .then_some(())
                .ok_or(RequiredError)
        })
    });

    let initial = app
        .query()
        .role(Role::TEXT_INPUT)
        .label("Account Email")
        .single();
    assert!(!initial.node().invalid());
    assert_eq!(initial.node().error_message(), None);

    app.query()
        .role(Role::TEXT_INPUT)
        .label("Account Email")
        .set_text("");
    app.query()
        .role(Role::LABEL)
        .label("Value is required.")
        .assert_exists_within(Duration::from_millis(200));

    let invalid = app
        .query()
        .role(Role::TEXT_INPUT)
        .label("Account Email")
        .single();
    assert!(invalid.node().invalid());
    assert_eq!(invalid.node().error_message(), Some("Value is required."));

    app.query()
        .role(Role::TEXT_INPUT)
        .label("Account Email")
        .set_text("grace@example.com");
    app.query()
        .role(Role::LABEL)
        .label("Value is required.")
        .assert_not_exists_within(Duration::from_millis(200));

    let valid = app
        .query()
        .role(Role::TEXT_INPUT)
        .label("Account Email")
        .single();
    assert!(!valid.node().invalid());
    assert_eq!(valid.node().error_message(), None);
    assert_eq!(form_state.snapshot().email.as_str(), "grace@example.com");
    assert_eq!(form_state.snapshot().revision, 1);
}

#[waterui::test]
fn validatable_secure_field_exposes_and_clears_errors(ui: UiBuilder) {
    let secret = Binding::container(Secure::new("hunter2".to_owned()));
    let secret_for_view = secret.clone();
    let mut app =
        ui.mount(move || ValidatableView::new(secure("Password", &secret_for_view), Required));

    let initial = app
        .query()
        .role(Role::PASSWORD_INPUT)
        .label("Password")
        .single();
    assert!(!initial.node().invalid());

    app.query()
        .role(Role::PASSWORD_INPUT)
        .label("Password")
        .set_text("");
    app.query()
        .role(Role::LABEL)
        .label("Value is required.")
        .assert_exists_within(Duration::from_millis(200));

    let invalid = app
        .query()
        .role(Role::PASSWORD_INPUT)
        .label("Password")
        .single();
    assert!(invalid.node().invalid());
    assert_eq!(invalid.node().error_message(), Some("Value is required."));

    app.query()
        .role(Role::PASSWORD_INPUT)
        .label("Password")
        .set_text("new-secret");
    app.query()
        .role(Role::LABEL)
        .label("Value is required.")
        .assert_not_exists_within(Duration::from_millis(200));
    assert_eq!(secret.snapshot().expose(), "new-secret");
}
