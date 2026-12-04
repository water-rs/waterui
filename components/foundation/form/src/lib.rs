//! # `WaterUI` Form Components
//!
//! This crate provides a comprehensive form system for `WaterUI` applications with ergonomic
//! macros and type-safe form building capabilities.

#![doc = include_str!("../README.md")]
#![no_std]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

#[cfg(feature = "text-field")]
use alloc::string::String;
#[cfg(feature = "color-picker")]
use waterui_graphics::color::Color;

/// Picker form component module.
#[cfg(feature = "calendar")]
pub mod calendar;
#[cfg(feature = "calendar")]
pub use calendar::{Calendar, CalendarConfig, CalendarGrid};
/// Native picker controls for colors, dates, files, and multiple dates.
pub mod picker;
#[cfg(feature = "color-picker")]
pub use picker::ColorPicker;
#[cfg(feature = "multi-date-picker")]
pub use picker::MultiDatePicker;
#[cfg(feature = "file-picker")]
pub use picker::file::FilePicker;
#[cfg(feature = "date-picker")]
pub use picker::{
    DatePickable, DatePicker, DatePickerComponents, DateTimePickerComponents, TimePickable,
    TimePickerComponents,
};
#[cfg(feature = "picker")]
pub use picker::{Picker, PickerItem, PickerStyle, picker};
/// Validation helpers for form fields.
#[cfg(feature = "validation")]
pub mod valid;

#[cfg(feature = "slider")]
use waterui_controls::slider::slider;
#[cfg(feature = "stepper")]
use waterui_controls::stepper::stepper;
use waterui_controls::{IntoLabel, LabelKind, TitleLabel};
use waterui_core::backend::Backend;
use waterui_core::{Binding, Environment, Str, View};

/// Trait for types that can be automatically converted to form UI components.
///
/// This trait enables ergonomic form creation by mapping Rust data structures
/// to interactive UI components. It can be implemented manually for custom layouts
/// or automatically derived using `#[derive(FormBuilder)]` (or `#[form]`).
///
/// # Automatic Implementation via Derive Macro
///
/// The most convenient way to use this trait is through the `#[form]` attribute
/// or `#[derive(FormBuilder)]`:
///
/// ```text
/// use waterui::prelude::*;
///
/// #[form]
/// pub struct UserProfile {
///     #[form(prompt = "Enter your full name")]
///     pub name: String,
///     pub active: bool,
///     #[form(range = 1..=100, step = 1)]
///     pub level: i32,
/// }
/// ```
///
/// Field options such as `label`, `prompt`, `secure`, `range`, `step`, and `skip`
/// are configured explicitly with `#[form(...)]`; Rust doc comments are never
/// turned into UI placeholder text.
///
/// # Manual Implementation
///
/// For custom layouts or specialized form behavior, implement the trait manually:
///
/// ```text
/// use waterui_form::FormBuilder;
/// use waterui::prelude::*;
///
/// #[derive(Clone, Project)]
/// struct CustomForm {
///     title: String,
///     enabled: bool,
/// }
///
/// impl FormBuilder for CustomForm {
///     type View<L: waterui_controls::LabelKind> = waterui::component::stack::VStack<((
///         waterui_controls::TextField<waterui_controls::TitleLabel>,
///         waterui_controls::Toggle<waterui_controls::TitleLabel>,
///     ),)>;
///
///     fn view<M, L: waterui_controls::IntoLabel<M>>(
///         binding: &Binding<Self>,
///         _label: L,
///     ) -> Self::View<L::Kind> {
///         let projected = binding.project();
///         vstack((
///             <String as FormBuilder>::view(&projected.title, "Title"),
///             <bool as FormBuilder>::view(&projected.enabled, "Enabled"),
///         ))
///     }
/// }
/// ```
pub trait FormBuilder: Sized + 'static {
    /// The view type that represents this form field.
    ///
    /// This associated type determines what UI component will be rendered
    /// for this form, preserving the concrete label kind for static dispatch.
    type View<L: LabelKind>: View;

    /// Creates a view representation of this form field bound to `binding`.
    ///
    /// # Parameters
    ///
    /// * `binding` - A reference to a binding that holds the form's data state
    /// * `label` - The label for this form control
    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind>;

    /// Creates a new binding with the default value for this form.
    ///
    /// This convenience method creates a new binding initialized with the default
    /// values for all form fields. It requires the form type to implement
    /// [`Default`] and [`Clone`].
    ///
    /// # Examples
    ///
    /// ```text
    /// # use waterui_form::FormBuilder;
    /// # #[derive(Default, Clone, FormBuilder)]
    /// # struct LoginForm { username: String, password: String }
    /// let form_binding = LoginForm::binding();
    /// // form_binding now holds a LoginForm with default values
    /// ```
    #[must_use]
    fn binding() -> Binding<Self>
    where
        Self: Default + Clone,
    {
        Binding::default()
    }
}

#[cfg(feature = "text-field")]
fn map_string_binding(binding: &Binding<String>) -> Binding<Str> {
    Binding::mapping(binding, Str::from, |binding, str_val: Str| {
        binding.set(str_val.into());
    })
}

#[cfg(feature = "text-field")]
impl FormBuilder for Str {
    type View<L: LabelKind> = waterui_controls::TextField<L>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        waterui_controls::TextField::new(label, binding)
    }
}

#[cfg(feature = "text-field")]
impl FormBuilder for String {
    type View<L: LabelKind> = waterui_controls::TextField<L>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        let str_binding = map_string_binding(binding);
        waterui_controls::TextField::new(label, &str_binding)
    }
}

#[cfg(feature = "secure-field")]
impl FormBuilder for secure::Secure {
    type View<L: LabelKind> = secure::SecureField<L>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        secure::SecureField::new(label, binding)
    }
}

#[cfg(feature = "stepper")]
impl FormBuilder for i32 {
    type View<L: LabelKind> = waterui_controls::Stepper<L, Self>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        stepper(label, binding).range(Self::MIN..=Self::MAX)
    }
}

#[cfg(feature = "toggle")]
impl FormBuilder for bool {
    type View<L: LabelKind> = waterui_controls::Toggle<L>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        waterui_controls::Toggle::new(label, binding)
    }
}

#[cfg(feature = "color-picker")]
impl FormBuilder for Color {
    type View<L: LabelKind> = picker::ColorPicker<L>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        picker::ColorPicker::new(label, binding)
    }
}

#[cfg(feature = "slider")]
impl FormBuilder for f64 {
    type View<L: LabelKind> = waterui_controls::Slider<L, (), ()>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        slider(label, binding)
    }
}

#[cfg(feature = "slider")]
impl FormBuilder for f32 {
    type View<L: LabelKind> = waterui_controls::Slider<L, (), (), Self>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        slider(label, binding)
    }
}

#[cfg(feature = "date-picker")]
impl FormBuilder for picker::date::Date {
    type View<L: LabelKind> = picker::DatePicker<L, Self>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        picker::DatePicker::new(label, binding)
    }
}

#[cfg(feature = "date-picker")]
impl FormBuilder for picker::date::Time {
    type View<L: LabelKind> = picker::DatePicker<L, Self>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        picker::DatePicker::new(label, binding)
    }
}

#[cfg(feature = "date-picker")]
impl FormBuilder for picker::date::DateTime {
    type View<L: LabelKind> = picker::DatePicker<L, Self>;

    fn view<M, L: IntoLabel<M>>(binding: &Binding<Self>, label: L) -> Self::View<L::Kind> {
        picker::DatePicker::new(label, binding)
    }
}

/// Secure form components for handling sensitive data like passwords.
#[cfg(feature = "secure-field")]
pub mod secure;
#[cfg(feature = "secure-field")]
pub use secure::{SecureField, secure};

/// A form view built for a [`FormBuilder`] type.
///
/// Holds the generated view alongside its [`Binding`] so the entire form can
/// be wrapped in [`valid::ValidatableView`] while preserving static view
/// dispatch.
#[must_use = "this builds the form's view; dropping it renders no controls"]
pub struct Form<T: FormBuilder> {
    binding: Binding<T>,
    view: T::View<TitleLabel>,
}

impl<T: FormBuilder> Form<T> {
    /// Creates a new form view for `binding`.
    pub fn new(binding: &Binding<T>) -> Self {
        Self {
            binding: binding.clone(),
            view: T::view(binding, Str::default()),
        }
    }

    /// Returns a mutable reference to the form's binding.
    pub const fn value_binding(&mut self) -> &mut Binding<T> {
        &mut self.binding
    }
}

impl<T: FormBuilder> core::fmt::Debug for Form<T>
where
    T::View<TitleLabel>: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Form")
            .field("binding", &self.binding)
            .field("view", &self.view)
            .finish()
    }
}

impl<T: FormBuilder> Clone for Form<T>
where
    T::View<TitleLabel>: Clone,
{
    fn clone(&self) -> Self {
        Self {
            binding: self.binding.clone(),
            view: self.view.clone(),
        }
    }
}

impl<T: FormBuilder> View for Form<T> {
    fn body(self, _env: &Environment) -> impl View {
        self.view
    }

    fn dispatch<B: Backend>(self, backend: &mut B, env: &Environment, cx: B::Ctx) -> B::Output {
        self.view.dispatch(backend, env, cx)
    }
}

/// Creates a form view from a binding to a type that implements [`FormBuilder`].
///
/// This is the primary entry point for creating forms using the `FormBuilder` system.
/// It takes a binding to your form data structure and returns a view that renders
/// all the appropriate form controls.
///
/// # Examples
///
/// ## Basic Usage
///
/// ```text
/// use waterui_form::{FormBuilder, form};
/// use waterui_core::{Binding, View};
///
/// #[derive(Default, Clone, Debug, FormBuilder)]
/// struct ContactForm {
///     name: String,
///     email: String,
///     age: i32,
///     newsletter: bool,
/// }
///
/// fn contact_form_view() -> impl View {
///     let form_binding = ContactForm::binding();
///     form(&form_binding)
/// }
/// ```
///
/// ## With Custom Initialization
///
/// ```text
/// # use waterui_form::{FormBuilder, form};
/// # use waterui_core::{Binding, View};
/// # #[derive(Default, Clone, Debug, FormBuilder)]
/// # struct ContactForm { name: String, email: String }
/// fn pre_filled_form() -> impl View {
///     let initial_data = ContactForm {
///         name: "Lexo Liu".to_string(),
///         email: "me@lexo.cool".to_string(),
///     };
///     let form_binding = Binding::container(initial_data);
///     form(&form_binding)
/// }
/// ```
///
/// ## Accessing Form Data
///
/// ```text
/// # use waterui_form::{FormBuilder, form};
/// # use waterui_core::{Binding, View};
/// # use waterui_layout::vstack;
/// # use waterui_text::text;
/// # #[derive(Default, Clone, Debug, FormBuilder)]
/// # struct ContactForm { name: String, email: String }
/// fn form_with_output() -> impl View {
///     let form_binding = ContactForm::binding();
///
///     vstack((
///         form(&form_binding),
///         // Display current form values
///         text!(format!("Name: {}", form_binding.name.snapshot())),
///         text!(format!("Email: {}", form_binding.email.snapshot())),
///     ))
/// }
/// ```
///
/// # Parameters
///
/// * `binding` - A reference to a binding containing the form's data
///
/// # Returns
///
/// A view that renders interactive form controls for all fields in the bound data structure
#[must_use = "this builds the form's view; dropping it renders no controls"]
pub fn form<T: FormBuilder>(binding: &Binding<T>) -> Form<T> {
    Form::new(binding)
}

#[cfg(all(test, feature = "text-field"))]
mod tests {
    use alloc::string::String;

    use nami::{Binding, Signal};
    use waterui_core::Str;

    use super::map_string_binding;

    #[test]
    fn map_string_binding_round_trip() {
        let source = Binding::container(String::from("hello"));
        let mapped = map_string_binding(&source);
        assert_eq!(mapped.snapshot().as_str(), "hello");

        mapped.set(Str::from(String::from("updated")));
        assert_eq!(source.snapshot(), "updated");
    }
}
