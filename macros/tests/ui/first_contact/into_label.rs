//! `button(maybe_title)`: `Option<&'static str>` is not `IntoLabel`; a
//! control label takes `Label<K>` or any `IntoText` value (`&'static str`,
//! `String`, `Str`, `StyledStr`, `Text`, or any reactive `Signal` whose output
//! converts into `Text`).

use waterui::prelude::*;

fn broken(maybe_title: Option<&'static str>) -> impl View {
    button(maybe_title).action(|| {})
}

fn main() {}
