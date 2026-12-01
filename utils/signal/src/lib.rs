//! Signal composition, `f32` coercion, and main-thread confinement helpers for `WaterUI`.

#![no_std]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

mod computed_f32;
pub mod main_thread;
pub mod signal;

pub use computed_f32::{IntoF32, IntoSignalF32};
pub use main_thread::MainThreadBound;
pub use signal::flatten_signal;
