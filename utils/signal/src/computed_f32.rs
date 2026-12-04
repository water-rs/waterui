//! Ergonomic conversion traits for `f32` signals.
//!
//! This module provides [`IntoSignalF32`] and [`IntoF32`], allowing functions to
//! accept both raw numeric literals (`0.5`, `1`, `2.0`) and reactive signals
//! that produce numeric values, converting them uniformly to an `f32` signal.

use nami::{Signal, SignalExt};
use num_traits::ToPrimitive;

/// Converts constants or reactive signals into an `f32` signal.
pub trait IntoSignalF32: Sized + 'static {
    /// Concrete signal type after conversion.
    type Signal: Signal<Output = f32>;
    /// Converts the input into an `f32` signal.
    fn into_signal_f32(self) -> Self::Signal;
}

impl<S> IntoSignalF32 for S
where
    S: Signal + 'static,
    S::Output: IntoF32,
{
    type Signal = nami::map::Map<S, fn(S::Output) -> f32, f32>;
    fn into_signal_f32(self) -> Self::Signal {
        self.map(IntoF32::into_f32)
    }
}

/// A trait for types that can be converted to f32.
///
/// This is implemented for common numeric types to allow
/// seamless conversion in signal pipelines.
pub trait IntoF32: 'static {
    /// Converts this value into an f32.
    fn into_f32(self) -> f32;
}

macro_rules! impl_into_f32 {
    ($($t:ty),*) => {
        $(
            impl IntoF32 for $t {
                #[inline]
                fn into_f32(self) -> f32 {
                    self.to_f32().unwrap_or_else(|| {
                        unreachable!(
                            "`ToPrimitive::to_f32` is total for the primitive numeric type `{}`: it rounds or saturates to infinity rather than failing",
                            stringify!($t)
                        )
                    })
                }
            }
        )*
    };
}

impl_into_f32!(f32, f64, i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

#[cfg(test)]
mod tests {
    use nami::{Computed, Signal, binding};

    use super::IntoSignalF32;

    #[test]
    fn into_signal_f32_satisfies_static_without_extra_bound() {
        fn build_static_closure(
            input: impl IntoSignalF32,
        ) -> impl FnOnce() -> Computed<f32> + 'static {
            move || Computed::new(input.into_signal_f32())
        }

        let from_int = build_static_closure(2_i32)();
        assert!((from_int.snapshot() - 2.0).abs() < f32::EPSILON);

        let source = binding(3_u16);
        let from_signal = build_static_closure(source.clone())();
        assert!((from_signal.snapshot() - 3.0).abs() < f32::EPSILON);
        source.set(4);
        assert!((from_signal.snapshot() - 4.0).abs() < f32::EPSILON);
    }
}
