//! Dismiss environment handle for dismissible presentations.

use alloc::rc::Rc;
use core::fmt;

/// Environment handle installed by dismissible presentations (`Sheet`,
/// `AnchoredOverlay`, and pushed `NavigationStack` pages) so handlers inside
/// can close the innermost presentation containing them.
///
/// ```rust
/// use waterui_core::{Environment, extract::State};
/// use waterui_interaction::Dismiss;
///
/// let closed = std::rc::Rc::new(std::cell::Cell::new(false));
/// let flag = std::rc::Rc::clone(&closed);
/// let env = Environment::new().extending(State(Dismiss::new(move || flag.set(true))));
/// let dismiss = env.extract::<Dismiss>().expect("dismiss handle installed");
/// dismiss.dismiss();
/// assert!(closed.get());
/// ```
#[waterui_macros::state]
#[derive(Clone)]
pub struct Dismiss {
    action: Rc<dyn Fn()>,
}

impl fmt::Debug for Dismiss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dismiss").finish_non_exhaustive()
    }
}

impl Dismiss {
    /// Creates a dismiss handle that invokes `action` when [`Self::dismiss`]
    /// is called.
    #[must_use]
    pub fn new(action: impl Fn() + 'static) -> Self {
        Self {
            action: Rc::new(action),
        }
    }

    /// Dismisses the innermost presentation that published this handle.
    pub fn dismiss(&self) {
        (self.action)();
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use waterui_core::{
        Environment,
        extract::{ExtractionState, Extractor, State},
    };

    use super::*;

    #[test]
    fn dismiss_extracts_innermost_presentation_and_is_optional() {
        let empty = Environment::new();
        assert!(empty.extract::<Dismiss>().is_err());
        assert!(
            empty
                .extract::<Option<Dismiss>>()
                .expect("Option<Dismiss> extraction succeeds when absent")
                .is_none()
        );

        let outer_calls = Rc::new(Cell::new(0_u32));
        let inner_calls = Rc::new(Cell::new(0_u32));
        let outer = Dismiss::new({
            let outer_calls = Rc::clone(&outer_calls);
            move || outer_calls.set(outer_calls.get() + 1)
        });
        let inner = Dismiss::new({
            let inner_calls = Rc::clone(&inner_calls);
            move || inner_calls.set(inner_calls.get() + 1)
        });

        let outer_env = empty.extending(State(outer));
        let inner_env = outer_env.extending(State(inner));

        let mut state = ExtractionState::default();
        let extracted = Dismiss::extract_from_action(&inner_env, &mut state)
            .expect("innermost Dismiss extracts");
        extracted.dismiss();
        assert_eq!(inner_calls.get(), 1);
        assert_eq!(outer_calls.get(), 0);

        let outer_extracted = outer_env
            .extract::<Dismiss>()
            .expect("outer Dismiss extracts outside inner presentation");
        outer_extracted.dismiss();
        assert_eq!(outer_calls.get(), 1);
    }
}
