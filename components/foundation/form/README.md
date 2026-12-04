# waterui-form

A comprehensive form building system for `WaterUI` applications with automatic component generation, validation, and secure data handling.

## Overview

`waterui-form` provides an ergonomic, type-safe approach to building interactive forms in `WaterUI` applications. The crate centers around the `FormBuilder` trait, which enables automatic mapping from Rust data structures to platform-native UI components. It includes specialized pickers (color, date, multi-date), secure input handling with automatic memory zeroing, and a flexible validation system.

Key features:
- **Automatic form generation** via `#[derive(FormBuilder)]` / `#[form]` macro
- **Type-to-component mapping** - primitives automatically map to appropriate controls
- **Field labels from field names** - `user_name` becomes "User Name", or override with `#[form(label = "...")]`
- **Explicit field attributes** - `#[form(label = "...", prompt = "...", secure, range = a..=b, step = s, skip)]`
- **Secure data handling** - password fields with bcrypt hashing and memory zeroing
- **Validation system** - composable validators with error messages on controls and derived forms
- **Specialized pickers** - color, date/time, and multi-date selection
- **Reactive bindings** - forms automatically update when data changes

This crate is part of the `WaterUI` workspace and integrates tightly with `waterui-core` for reactivity, `waterui-controls` for base components, and `waterui-layout` for composition.

## Installation

Add to your `Cargo.toml`:

```toml
[dependencies]
waterui-form = "0.3"

# Optional: enable serde support
waterui-form = { version = "0.2.1", features = ["serde"] }
```

## Quick Start

The most common use case is deriving `FormBuilder` on a struct:

```rust
use waterui::prelude::*;
use waterui_form::{FormBuilder, form};

#[derive(Default, Clone, Debug, FormBuilder, Project)]
struct UserProfile {
    #[form(prompt = "Enter your full name")]
    name: String,
    #[form(range = 0..=120, step = 1)]
    age: i32,
    active: bool,
}

fn profile_form() -> impl View {
    let form_binding = UserProfile::binding();
    vstack((
        form(&form_binding),
        button("Save")
            .action(move || tracing::debug!("Profile: {:?}", form_binding.snapshot())),
    ))
}
```

This generates a vertical stack with:
- A text field labeled "Name" with prompt "Enter your full name"
- A stepper labeled "Age" bounded to `0..=120` with step `1`
- A toggle labeled "Active"

## Core Concepts

### The `FormBuilder` trait

The `FormBuilder` trait is the foundation of the form system. It maps Rust types to UI components:

| Rust Type | UI Component | Description |
|-----------|--------------|-------------|
| `String`, `Str` | `TextField` | Single-line text input with optional placeholder |
| `bool` | `Toggle` | Boolean switch/checkbox |
| `i32` | `Stepper` | Integer stepper with +/- buttons |
| `f32`, `f64` | `Slider` | Numeric slider (0.0-1.0 range by default) |
| `Color` | `ColorPicker` | Platform-native color selection |
| `Date`, `Time`, `DateTime` | `DatePicker` | Typed date/time selection |
| `Date` | `Calendar` | Single-date month-grid selection |
| `BTreeSet<Date>` | `MultiDatePicker` | Multiple date selection |
| `Secure` | `SecureField` | Masked password input with memory zeroing |

### The #[derive(FormBuilder)] Macro

The derive macro automatically implements `FormBuilder` by:

1. **Converting field names to labels**: `user_name` → "User Name" (overridable with `#[form(label = "...")]`)
2. **Applying explicit `#[form(...)]` field attributes**: `label`, `prompt`, `secure`, `range`, `step`, and `skip` (Rust `///` doc comments are ignored and never injected into UI)
3. **Mapping field types to components**: Uses the table above
4. **Arranging non-skipped fields in a `VStack`**: Creates a vertical layout of all visible fields

The macro requires the struct to have named fields and generates an implementation compatible with the `Project` trait for field-level reactive bindings.

### Reactive Bindings and Project

Forms use `Binding<T>` from the `nami` crate for reactive state. The `Project` trait (auto-derived alongside `FormBuilder`) allows accessing individual field bindings:

```rust
# use waterui::prelude::*;
# use waterui_form::FormBuilder;
# #[derive(Default, Clone, Debug, FormBuilder, Project)]
# struct UserProfile { name: String, age: i32 }
# fn demo() {
let form_binding = UserProfile::binding();
let projected = form_binding.project();

// Access individual field bindings
projected.name.set("Alice".to_string());
projected.age.set(30);

// Read entire form state
let profile = form_binding.snapshot();
# }
```

## Examples

### Pre-filled Form Data

Initialize a form with existing data instead of defaults:

```rust
use waterui::prelude::*;
use waterui_form::{FormBuilder, form};

#[derive(Default, Clone, Debug, FormBuilder, Project)]
struct LoginForm {
    username: String,
    password: String,
}

fn login_view() -> impl View {
    let initial = LoginForm {
        username: "me@lexo.cool".to_string(),
        password: String::new(),
    };
    let form_binding: Binding<LoginForm> = binding(initial);

    vstack((
        form(&form_binding),
        button("Login").action(move || {
            let credentials = form_binding.snapshot();
            tracing::debug!("Logging in as: {}", credentials.username);
        }),
    ))
}
```

### Displaying Form Values Reactively

Use projected bindings to display live form data:

```rust
use waterui::prelude::*;
use waterui_form::{FormBuilder, form};

#[derive(Default, Clone, Debug, FormBuilder, Project)]
struct ContactForm {
    /// Your full name
    name: String,
    /// Email address
    email: String,
    /// Receive newsletter
    subscribe: bool,
}

fn contact_form_view() -> impl View {
    let form_binding = ContactForm::binding();
    let projected = form_binding.project();

    let name = projected.name;
    let email = projected.email;

    vstack((
        form(&form_binding),
        text!("Hello, {name}!"),
        text!("Email: {email}"),
    ))
}
```

### Secure Password Input

Use `SecureField` for sensitive data with automatic memory zeroing:

```rust
use waterui::prelude::*;
use waterui_form::secure::{ContentType, Secure, SubmitLabel, secure};

fn password_form() -> impl View {
    let password = binding(Secure::default());
    let confirm = binding(Secure::default());

    vstack((
        secure("Password", &password)
            .prompt("At least 12 characters")
            .content_type(ContentType::NewPassword)
            .submit_label(SubmitLabel::Next),
        secure("Confirm Password", &confirm)
            .content_type(ContentType::NewPassword)
            .submit_label(SubmitLabel::Done),
        button("Create Account").action(move || {
            let hash = password.snapshot().hash();
            tracing::debug!("Password hash: {}", hash);
        }),
    ))
}
```

The `Secure` type:
- Implements `Zeroize` to clear memory on drop
- Has `Debug` impl that prints `Secure(****)` instead of the actual value
- Provides `hash()` method using bcrypt with default cost
- Use `expose()` to access the underlying string when needed

### Form Validation

Wrap a control in `ValidatableView` to enforce a rule on the value it holds:

```rust
use waterui::prelude::*;
use waterui_form::valid::ValidatableView;

fn validated_age() -> impl View {
    let age: Binding<i32> = binding(18);
    ValidatableView::new(stepper("Age", &age), 18..101)
}
```

A control can be validated when it says which binding carries its value —
the `Validatable` trait — which `TextField`, `SecureField`, `Stepper`, `Slider`,
`DatePicker`, and `Form` (`form(&binding)`) do.

Validators can be combined:
- `.and(other)` - both must succeed
- `.or(other)` - at least one must succeed

Built-in validators:
- `Range<T>` - validates the value is inside a half-open range (`18..101`)
- `Regex` - validates string matches pattern
- `Required` - validates `Option<T>` is `Some` or string is non-empty

### Date Picker

Use the constructor that matches your binding type:

```rust
use waterui::prelude::*;
use waterui_form::picker::date::{Date, DateTime, Time};

fn event_form() -> impl View {
    let event_date: Binding<Date> = binding(Date::new(2025, 6, 15).unwrap());
    let event_time: Binding<Time> = binding(Time::new(14, 30, 0, 0).unwrap());
    let event_datetime: Binding<DateTime> = binding(DateTime::new(2025, 6, 15, 14, 30, 45, 0).unwrap());

    vstack((
        DatePicker::new("Date Only", &event_date).range(
            Date::new(2025, 1, 1).unwrap()..=Date::new(2025, 12, 31).unwrap(),
        ),
        DatePicker::new("Time Only", &event_time).seconds(),
        DatePicker::new("Date & Time", &event_datetime).seconds(),
    ))
}
```

Available presentation configurations follow the bound type:
- `Date`: date only (`.range(RangeInclusive<Date>)`)
- `Time`: hour/minute by default, or `.seconds()` / `.components(TimePickerComponents::HourMinuteAndSecond)`
- `DateTime`: date + hour/minute by default, with `.seconds()`, `.date_only()`, `.time_only()`, or `.components(DateTimePickerComponents::*)`

### Calendar

Use `Calendar` for a month-grid calendar with single-date selection:

```rust
use waterui::prelude::*;
use jiff::civil::Date;

fn trip_calendar() -> impl View {
    let trip_date: Binding<Date> = binding(Date::new(2025, 6, 15).unwrap());
    let selected = trip_date.clone();

    vstack((
        Calendar::new("Trip Date", &trip_date)
            .range(Date::new(2025, 1, 1).unwrap()..=Date::new(2025, 12, 31).unwrap()),
        text!("Selected date: {selected}"),
    ))
}
```

### Color Picker

Use `ColorPicker` for platform-native color selection:

```rust
use waterui::prelude::*;
use waterui::color::Color;

fn theme_editor() -> impl View {
    let primary_color = binding(Color::srgb(0, 128, 255));
    let background = binding(Color::srgb(255, 255, 255));

    vstack((
        ColorPicker::new("Primary Color", &primary_color),
        ColorPicker::new("Background", &background),
    ))
}
```

### Multi-Date Selection

Use `MultiDatePicker` for selecting multiple dates:

```rust
use waterui::prelude::*;
use std::collections::BTreeSet;
use jiff::civil::Date;

fn availability_calendar() -> impl View {
    let available_dates: Binding<BTreeSet<Date>> = binding(BTreeSet::new());
    let visible_month: Binding<Date> = binding(Date::new(2025, 1, 1).unwrap());
    let count = available_dates.clone().map(|dates| dates.len());

    vstack((
        MultiDatePicker::new("Select Available Dates", &available_dates)
            .visible_month(&visible_month)
            .range(Date::new(2025, 1, 1).unwrap()..=Date::new(2025, 12, 31).unwrap()),
        text!("Selected {count} dates"),
    ))
}
```

### Implementing `FormBuilder` by hand

For custom layouts or specialized behavior, implement `FormBuilder` manually:

```rust
use waterui::prelude::*;
use waterui_controls::IntoLabel;
use waterui_form::FormBuilder;

#[derive(Clone, Project)]
struct TwoColumnForm {
    left_field: Str,
    right_field: Str,
}

impl FormBuilder for TwoColumnForm {
    type View<L: waterui_controls::LabelKind> = waterui::component::stack::HStack<((
        waterui_controls::TextField<waterui_controls::TitleLabel>,
        waterui_controls::TextField<waterui_controls::TitleLabel>,
    ),)>;

    fn view<M, L: IntoLabel<M>>(
        binding: &Binding<Self>,
        _label: L,
    ) -> Self::View<L::Kind> {
        let projected = binding.project();
        hstack((
            field("Left", &projected.left_field),
            field("Right", &projected.right_field),
        ))
    }
}
```

## API Overview

### Core Types

- **`FormBuilder`** - Trait for types that can render as form UI
- **`form()`** - Function to create a form view from a `Binding<T: FormBuilder>`

### Secure Module

- **`Secure`** - Wrapper type for sensitive strings with automatic memory zeroing
- **`SecureField`** - Password input component
- **`secure()`** - Helper function to create a `SecureField`

### Picker Module

- **`Calendar`** - Single-date month-grid calendar view
- **`Picker`** - Generic picker for selecting from a list
- **`ColorPicker`** - Platform-native color selection
- **`DatePicker`** - Date and time selection with multiple styles
- **`MultiDatePicker`** - Multiple date selection
- **`PickerItem<T>`** - Type alias for picker items (`TaggedView<T, Text>`)

### Validation Module

- **`Validatable`** - Trait for views that can be validated
- **`Validator<T>`** - Trait for value validation logic
- **`ValidatableView<V, T>`** - Wraps a view with a validator
- **`And<A, B>`** - Combines validators with logical AND
- **`Or<A, B>`** - Combines validators with logical OR
- **`Required`** - Validator for required fields
- **`OutOfRange<T>`** - Error type for range validation
- **`NotMatch`** - Error type for regex validation

## Features

### Default Features

None. The crate works out-of-the-box with no feature flags.

### Optional Features

- **`serde`** - Enables `Serialize` and `Deserialize` derives on form types
  ```toml
  waterui-form = { version = "0.2.1", features = ["serde"] }
  ```


### Workspace Dependencies

- **`waterui-core`** - Provides `View` trait, `Binding`, `Environment`, and `AnyView`
- **`waterui-controls`** - Base components (`TextField`, `Toggle`, `Stepper`, `Slider`, `Button`)
- **`waterui-layout`** - Layout primitives (`VStack`, `HStack`, `ZStack`)
- **`waterui-text`** - Text rendering components
- **`waterui-graphics`** - Color type used by `ColorPicker`

### External Dependencies

- **`nami`** - Fine-grained reactivity system (provides `Binding`, `Computed`)
- **`jiff`** - Civil date/time types for `DatePicker` and `Calendar`
- **`zeroize`** - Secure memory zeroing for `Secure` type
- **`bcrypt`** - Password hashing for `Secure::hash()`
- **`regex`** - Pattern matching for validation

### Derive Macros

The `FormBuilder` derive macro is provided by `waterui-macros`, which is automatically included when using `waterui::prelude::*`.

## Notes

- This crate is `#![no_std]` compatible (uses `extern crate alloc`)
- All code examples in this README are extracted from actual source code or documentation
- The crate follows `WaterUI`'s layout contract system - see component source for detailed layout behavior
