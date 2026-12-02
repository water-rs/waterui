//! Form Example - Demonstrates `WaterUI`'s form building capabilities
//!
//! This example showcases:
//! - The `#[form]` derive macro for automatic form generation
//! - Various form field types (text, bool, numeric, slider)
//! - Reactive data binding with live preview
//! - Manual form control composition
use core::num::NonZeroUsize;
use waterui::app::{App, Windows};
use waterui::prelude::*;
use waterui::prelude::{slider::slider, stepper::stepper};
use waterui::preview;
use waterui::reactive::binding;
use waterui::text::font::FontWeight;
use waterui::text::font::ResolvedFont;

// User registration form using the derive macro
// The #[form] attribute automatically generates form fields for each struct field
#[form]
struct RegistrationForm {
    /// Full name of the user
    #[form(prompt = "Full name of the user")]
    full_name: String,
    /// Email address for account
    #[form(prompt = "Email address for account")]
    email: String,
    /// Age in years
    age: i32,
    /// Whether to receive marketing emails
    newsletter: bool,
    /// Preferred volume level (0.0 - 1.0)
    volume: f64,
}

// Settings form demonstrating different field types
#[form]
struct AppSettings {
    /// Application theme brightness
    brightness: f64,
    /// Enable dark mode
    dark_mode: bool,
    /// Font size multiplier
    font_scale: f32,
    /// Auto-save interval (minutes)
    auto_save_minutes: i32,
    /// Enable notifications
    notifications_enabled: bool,
}

fn scene(
    settings: &Binding<AppSettings>,
    registration: &Binding<RegistrationForm>,
    custom_name: &Binding<Str>,
    custom_bio: &Binding<Str>,
    custom_enabled: &Binding<bool>,
    custom_count: &Binding<i32>,
    custom_slider: &Binding<f64>,
) -> impl View + use<> {
    scroll(
        vstack((
            // Header
            text("WaterUI Form Examples").title(),
            "Demonstrating form building with reactive data binding",
            Divider,
            spacer(),
            // Section 1: Auto-generated Registration Form
            vstack((
                text("Registration Form").subheadline(),
                "Using #[form] derive macro",
                form(registration),
                Divider,
                // Live preview of form data
                text("Live Preview:").bold(true),
                text!(
                    "Name: {registration}",
                    registration = registration.project().full_name
                ),
                text!("Email: {email}", email = registration.project().email),
                text!("Age: {age}", age = registration.project().age),
                text!(
                    "Newsletter: {newsletter}",
                    newsletter = registration.project().newsletter
                ),
                text!("Volume: {volume}", volume = registration.project().volume),
            )),
            spacer(),
            // Section 2: Settings Form
            vstack((
                text("App Settings").subheadline(),
                "Another form with different field types",
                form(settings),
                Divider,
                text("Current Settings:").bold(true),
                hstack((
                    "Dark Mode: ",
                    text!("{dark_mode}", dark_mode = settings.project().dark_mode),
                )),
                hstack((
                    "Brightness: ",
                    text!(
                        "{brightness:.4}",
                        brightness = settings.project().brightness
                    ),
                )),
            )),
            spacer(),
            // Section 3: Manual Form Controls
            vstack((
                text("Manual Form Controls").subheadline(),
                "Building forms manually with individual controls",
                // TextField with label and placeholder
                TextField::new("Username", custom_name).prompt("Enter your username"),
                // Multi-line text field
                TextField::new("Bio", custom_bio)
                    .prompt("Tell us about yourself")
                    .line_limit(NonZeroUsize::new(3)),
                // Toggle with label
                Toggle::new("Enable Feature", custom_enabled),
                // Stepper with custom range
                stepper("Item Count", custom_count).range(0..=100).step(5),
                // Slider with label
                slider("Progress", custom_slider),
                // Progress bar showing slider value
                progress(custom_slider.clone()),
                Divider,
                text("Manual Controls Preview:").bold(true),
                text!("Username: {custom_name}"),
                text!("Bio: {custom_bio}"),
                text!("Feature Enabled: {custom_enabled}"),
                text!("Count: {custom_count}"),
                text!("Progress: {custom_slider}"),
            )),
            spacer(),
            Divider,
            "Built with WaterUI Form Components",
        ))
        .padding(),
    )
}

/// Builds the form example app: a theme driven by the settings form, and the three forms.
#[must_use]
pub fn app(mut env: Environment) -> App<impl Windows> {
    let settings = AppSettings::binding();
    let registration = RegistrationForm::binding();
    let custom_name = binding(Str::from(""));
    let custom_bio = binding(Str::from(""));
    let custom_enabled = binding(false);
    let custom_count = binding(5);
    let custom_slider = binding(0.5);

    // Install theme before creating App
    let theme = Theme::new()
        .color_scheme(
            settings
                .project()
                .dark_mode
                .select(ColorScheme::Dark, ColorScheme::Light),
        )
        .fonts(
            FontSettings::new().body(settings.project().font_scale.map(|scale| {
                ResolvedFont::new(16.0 + f32::mul_add(scale, 10.0, 1.0), FontWeight::Normal)
            })),
        );

    env.install(theme);

    App::new(env).window(Window::new("", move || {
        scene(
            &settings,
            &registration,
            &custom_name,
            &custom_bio,
            &custom_enabled,
            &custom_count,
            &custom_slider,
        )
    }))
}

// Preview function for testing the preview system
#[preview]
fn sample_card() -> impl View {
    vstack((
        text("Sample Card").title(),
        "This is a preview test",
        Divider,
        hstack((text("Status:").bold(true), text("Active"))),
    ))
    .padding_with(16.0)
}

/// Self-contained entry: owns its own form bindings so it embeds anywhere
/// (gallery) and previews without app-level theme installation.
#[preview]
pub fn demo() -> impl View {
    scene(
        &AppSettings::binding(),
        &RegistrationForm::binding(),
        &binding(Str::from("")),
        &binding(Str::from("")),
        &binding(false),
        &binding(5),
        &binding(0.5),
    )
}
