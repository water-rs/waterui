# waterui-macros

Procedural macros for the `WaterUI` framework, providing automatic derive implementations and code generation for forms, reactive projections, and preview functionality.

## Overview

This crate is the macro engine behind `WaterUI`'s ergonomic APIs. It provides three main categories of macros:

1. **Form Generation** - Automatically generate UI forms from Rust structs with `#[derive(FormBuilder)]` and `#[form]`
2. **Preview** - Enable instant view previews with `#[preview]`
3. **UI Testing** - Build accessibility-first unit tests with `#[waterui::test(view_fn)]`

`#[derive(Project)]` is provided directly by `nami` and re-exported uniformly through `waterui::Project`, `waterui::prelude::Project`, and `waterui::reactive::Project`.

This crate is typically accessed through the main `waterui` crate via `use waterui::prelude::*;` rather than being used directly.

## Installation

Add to your `Cargo.toml`:

```toml
[dependencies]
waterui = "0.3"
```

The derive macros are automatically available when you import the prelude:

```rust
use waterui::prelude::*;
```

## Core Macros

### Form Builder System

#### `#[derive(FormBuilder)]`

Automatically implements the `FormBuilder` trait for structs, generating form UI components based on field types.

**Type-to-Component Mapping:**

| Rust Type                  | UI Component  | Description                              |
| -------------------------- | ------------- | ---------------------------------------- |
| `String`, `Str`            | `TextField`   | Text input (optional `#[form(prompt)]`)  |
| `Secure`                   | `SecureField` | Masked password input                    |
| `bool`                     | `Toggle`      | Boolean switch/checkbox                  |
| `i32`                      | `Stepper`     | Numeric stepper with increment/decrement |
| `f32`, `f64`               | `Slider`      | Slider (0.0-1.0 range by default)        |
| `Color`                    | `ColorPicker` | Color selection widget                   |
| `Date`, `Time`, `DateTime` | `DatePicker`  | Civil date/time picker (`jiff::civil`)   |

**Example from `examples/form/src/lib.rs`:**

```rust
use waterui::prelude::*;
use waterui::reactive::binding;

#[form]
struct RegistrationForm {
    #[form(prompt = "Full name of the user")]
    full_name: String,
    #[form(prompt = "Email address for account")]
    email: String,
    age: i32,
    newsletter: bool,
    volume: f64,
}

fn registration_view() -> impl View {
    let registration = RegistrationForm::binding();

    let proj = registration.project();
    vstack((
        form(&registration),
        // Live preview using projected bindings
        text!("Name: {full_name}", full_name = proj.full_name),
        text!("Email: {email}", email = proj.email),
        text!("Age: {age}", age = proj.age),
    ))
}
```

**How it works:**

- Converts `snake_case` field names to "Title Case" labels (e.g., `full_name` → "Full Name")
- Ignores Rust `///` doc comments; customize fields explicitly with `#[form(label = "...", prompt = "...", secure, range = a..=b, step = s, skip)]`
- Automatically calls `Project::project()` on the binding to access individual fields
- Returns a `VStack` containing all non-skipped form controls

#### `#[form]`

Convenience attribute macro that combines multiple common derives for form structs.

**Equivalent to:**

```text
#[derive(Default, Clone, Debug, FormBuilder, Project)]
```

**Example from `examples/form/src/lib.rs`:**

```rust
use waterui::prelude::*;
use waterui::form::form;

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
```

### Reactive Projection

`#[derive(Project)]` is defined by `nami-derive` and re-exported identically at `waterui::Project`, `waterui::prelude::Project`, and `waterui::reactive::Project`. Each projected field keeps its source field's visibility.

### Preview

#### `#[preview]`

Attribute macro that enables instant view previews during development. Use `water preview` to render annotated functions to PNG without running the full app.

**Example:**

```rust
use waterui::prelude::*;

#[preview]
fn sidebar() -> impl View {
    vstack((
        text("Sidebar"),
        text("Content"),
    ))
}
```

**How it works:**

1. Generates a module-unique C-exported entry symbol (`waterui_preview_<module_path>::<fn_name>`) and a `.wmeta` metadata record (`waterui_meta_preview_<module_path>::<fn_name>`) under `cfg(debug_assertions)`:
   ```text
   #[unsafe(export_name = "waterui_preview_my_crate::sidebar")]
   pub unsafe extern "C" fn __waterui_preview_entry() -> *mut ()
   ```
2. Optional frame dimensions (`#[preview(width = 320, height = 240)]`) are stored in the `.wmeta` record alongside `(symbol, name, module_path, file, line)`
3. The CLI enumerates `.wmeta` records from compiled artifacts and links the preview binary against the selected entry symbol

**Usage:**

```bash
# Preview a view function and save as PNG
water preview sidebar --platform macos --output sidebar.png
```

### UI Testing

#### `#[waterui::test(view_fn)]`

Attribute macro that wraps a `WaterUI` semantic test into a standard Rust `#[test]`.

`view_fn` must be a no-arg function returning `impl View`, which lets one function be shared by
preview and tests.

```rust
use waterui::prelude::*;

fn login_preview() -> impl View {
    text("Login")
}

#[waterui::test(login_preview)]
fn login_smoke(app: &mut waterui_testing::MountedApp) {
    app.assert_exists(
        waterui_testing::Selector::new()
            .role(waterui_testing::Role::LABEL)
            .label("Login"),
    );
}
```

For async tests:

```rust
#[waterui::test(login_preview)]
async fn login_async(app: &mut waterui_testing::MountedApp) {
    let exists = app.wait_for_existence(
        waterui_testing::Selector::new()
            .role(waterui_testing::Role::LABEL)
            .label("Login"),
        std::time::Duration::from_millis(200),
    );
    assert!(exists);
}
```

Requirements:

- Add `waterui-testing` in `[dev-dependencies]`.
- Test function signature must be exactly one mutable reference argument and no return value.
- Do not combine `#[test]` with `#[waterui::test(...)]`.

## API Overview

### Derive Macros

- **`FormBuilder`** - Generate form UI from struct definition

### Attribute Macros

- **`#[form]`** - Convenience macro for form structs (combines multiple derives)
- **`#[preview]`** - Enable instant view previews
- **`#[waterui::test(view_fn)]`** - Build semantic UI tests on top of regular unit test harness

### Function-like Macros

- **`text!(...)`** - Build a localized, reactive `Text` view from a format string
- **`catalog!()`** - Load the crate's `i18n/` folder into a compile-time catalog
- **`view!(...)`** - Unify the view types of `if`/`match` branches in a block
- **`exec!` / `eval!` / `js_file!` / `exec_file!`** - Typed JavaScript for a web view

## Features

This is a proc-macro crate with no optional features. All macros are always available.

## Implementation Notes

- **Rust Edition**: 2024
- **Dependencies**: `syn ^2.0`, `quote ^1.0`, `proc-macro2 ^1.0`
- **Workspace Integration**: Part of the `WaterUI` workspace, follows workspace lints (clippy pedantic + nursery)

### Compile-Time Validation

The macros perform extensive compile-time validation:

- `FormBuilder`: Requires named struct fields
- `form`: Requires structs with named fields

### Code Generation Strategy

**Form Builder:**

- Generates type-safe view types using the builder pattern
- Uses `Quote::quote!` for generating trait implementations
- Automatically handles `Project` trait bounds for field access

**String Formatting:**

- Analyzes format strings with custom parser
- Generates optimized code paths for 0-4 variables
- Uses nested `zip` calls for multiple signal combination

## Development

To test changes to the macros:

```bash
# Run tests (uses waterui as dev-dependency)
cargo test -p waterui-macros

# Check macro expansion
cargo expand --package waterui-macros

# Test in a real project
cargo install --path cli --locked
water create macro-test
# Add #[form] to a struct and run
water run --platform ios
```
