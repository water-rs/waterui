//! Reactive layout direction resolution from the environment.

use nami::{Binding, Computed};
use waterui_core::{Environment, layout::LayoutDirection};

/// Locale-derived application direction, lower priority than scoped overrides.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct AutomaticLayoutDirection(pub Computed<LayoutDirection>);

/// Resolves the reactive layout direction installed in an environment.
///
/// Applications normally receive a locale-derived value automatically. A
/// static value, binding, or computed value can be inserted to override it.
#[must_use]
pub fn layout_direction(environment: &Environment) -> Computed<LayoutDirection> {
    if let Some(direction) = environment.get::<LayoutDirection>() {
        return Computed::constant(*direction);
    }
    if let Some(direction) = environment.get::<Binding<LayoutDirection>>() {
        return direction.clone().into();
    }
    if let Some(direction) = environment.get::<Computed<LayoutDirection>>() {
        return direction.clone();
    }
    environment.get::<AutomaticLayoutDirection>().map_or_else(
        || Computed::constant(LayoutDirection::default()),
        |direction| direction.0.clone(),
    )
}

#[cfg(test)]
mod tests {
    use nami::{Binding, Computed, Signal as _};
    use waterui_core::{Environment, layout::LayoutDirection};

    use super::{AutomaticLayoutDirection, layout_direction};

    #[test]
    fn defaults_to_left_to_right_when_uninstalled() {
        let env = Environment::new();
        assert_eq!(
            layout_direction(&env).snapshot(),
            LayoutDirection::LeftToRight
        );
    }

    #[test]
    fn resolves_automatic_direction_and_respects_override_precedence() {
        let auto = Binding::container(LayoutDirection::RightToLeft);
        let mut env = Environment::new();
        env.insert(AutomaticLayoutDirection(auto.clone().into()));
        assert_eq!(
            layout_direction(&env).snapshot(),
            LayoutDirection::RightToLeft
        );

        auto.set(LayoutDirection::LeftToRight);
        assert_eq!(
            layout_direction(&env).snapshot(),
            LayoutDirection::LeftToRight
        );

        env.insert(Computed::constant(LayoutDirection::RightToLeft));
        assert_eq!(
            layout_direction(&env).snapshot(),
            LayoutDirection::RightToLeft
        );

        let override_binding = Binding::container(LayoutDirection::LeftToRight);
        env.insert(override_binding.clone());
        assert_eq!(
            layout_direction(&env).snapshot(),
            LayoutDirection::LeftToRight
        );

        override_binding.set(LayoutDirection::RightToLeft);
        assert_eq!(
            layout_direction(&env).snapshot(),
            LayoutDirection::RightToLeft
        );

        env.insert(LayoutDirection::LeftToRight);
        assert_eq!(
            layout_direction(&env).snapshot(),
            LayoutDirection::LeftToRight
        );
    }
}
