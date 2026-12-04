//! Integration coverage for the redesigned `FormBuilder` trait and `#[form(...)]`
//! field attributes.

use waterui::form::picker::date::{Date, DatePickerType, DateTime, Time};
use waterui::form::secure::Secure;
use waterui::form::{FormBuilder, form};
use waterui::prelude::*;
use waterui_testing::{Role, UiBuilder};

#[waterui::form]
struct DocumentedAccount {
    /// Internal doc comment: must never appear as UI placeholder text.
    username: Str,
    /// Explicit prompt and label override.
    #[form(label = "Email Address", prompt = "you@example.com")]
    email: String,
    /// Sensitive password stored as `Str` rendered via `SecureField`.
    #[form(secure, prompt = "At least 12 characters")]
    password: Str,
    /// Native `Secure` field renders `SecureField` automatically.
    #[form(prompt = "Backup PIN")]
    backup_pin: Secure,
    #[form(range = 0..=100, step = 5)]
    quantity: i32,
    #[form(range = 0.0..=10.0, step = 0.5)]
    volume: f64,
    #[form(range = 0.5_f32..=2.0_f32, step = 0.25_f32)]
    scale: f32,
    #[form(skip)]
    internal_id: u64,
}

#[waterui::form]
struct ScheduleForm {
    #[form(label = "Event Date", range = Date::constant(2025, 1, 1)..=Date::constant(2025, 12, 31))]
    event_date: Date,
    #[form(label = "Start Time")]
    start_time: Time,
    #[form(label = "Created At")]
    created_at: DateTime,
}

#[waterui::form]
struct AllSkippedForm {
    #[form(skip)]
    token: u64,
}

#[test]
fn doc_comments_do_not_become_prompts_and_jiff_types_build_date_pickers() {
    use waterui::AnyView;
    use waterui::prelude::text_field::TextFieldConfig;
    use waterui_core::Native;

    let env = Environment::new();
    let text_binding = Binding::container(Str::from(""));
    let field_view = <Str as FormBuilder>::view(&text_binding, "Username");
    let text_cfg = AnyView::new(field_view.body(&env))
        .downcast::<Native<TextFieldConfig<AnyView>>>()
        .expect("FormBuilder for Str must produce a Native<TextFieldConfig>")
        .into_inner();
    assert_eq!(text_cfg.prompt().content().snapshot().to_plain(), "");

    let date = Binding::container(Date::constant(2025, 6, 15));
    let date_cfg = <Date as FormBuilder>::view(&date, "Event Date").config();
    assert_eq!(date_cfg.ty(), DatePickerType::Date);

    let time = Binding::container(Time::constant(9, 30, 0, 0));
    let time_cfg = <Time as FormBuilder>::view(&time, "Start Time").config();
    assert_eq!(time_cfg.ty(), DatePickerType::HourAndMinute);

    let dt = Binding::container(Date::constant(2025, 6, 15).at(9, 30, 0, 0));
    let dt_cfg = <DateTime as FormBuilder>::view(&dt, "Created At").config();
    assert_eq!(dt_cfg.ty(), DatePickerType::DateHourAndMinute);

    // Ensure `ScheduleForm` and `AllSkippedForm` instantiate and project cleanly.
    let schedule = ScheduleForm::binding();
    let _schedule_view = form(&schedule);

    let hidden = AllSkippedForm::binding();
    hidden.project().token.set(42);
    assert_eq!(hidden.snapshot().token, 42);
    let _hidden_view = form(&hidden);
}

#[waterui::test]
fn form_attributes_wire_labels_prompts_secure_ranges_and_skip(ui: UiBuilder) {
    let account = Binding::container(DocumentedAccount {
        internal_id: 99,
        ..DocumentedAccount::default()
    });
    let account_for_view = account.clone();
    let mut app = ui.mount(move || form(&account_for_view));

    // Doc comment must never leak into the UI.
    app.query()
        .label("Internal doc comment: must never appear as UI placeholder text.")
        .assert_not_exists();

    // Default label derived from snake_case field name.
    app.query()
        .role(Role::TEXT_INPUT)
        .label("Username")
        .set_text("ada");

    // Custom #[form(label = ...)] overrides the default field label.
    app.query()
        .role(Role::TEXT_INPUT)
        .label("Email Address")
        .set_text("ada@example.com");

    // #[form(secure)] renders a `Str` field as a password input and round-trips to `Str`.
    app.query()
        .role(Role::PASSWORD_INPUT)
        .label("Password")
        .set_text("correct-horse-battery-staple");

    // Native `Secure` field renders as a password input too.
    app.query()
        .role(Role::PASSWORD_INPUT)
        .label("Backup Pin")
        .set_text("1234");

    // #[form(skip)] omits `internal_id` from the UI while keeping it in `Project`.
    app.query().label("Internal Id").assert_not_exists();
    account.project().internal_id.set(100);

    let snapshot = account.snapshot();
    assert_eq!(snapshot.username.as_str(), "ada");
    assert_eq!(snapshot.email, "ada@example.com");
    assert_eq!(snapshot.password.as_str(), "correct-horse-battery-staple");
    assert_eq!(snapshot.backup_pin.expose(), "1234");
    assert_eq!(snapshot.internal_id, 100);
}
