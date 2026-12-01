//! Hydrolysis's Linux desktop host.
//!
//! Wayland and X11 are sibling protocol implementations behind one desktop
//! controller. Runtime selection follows the display environment exactly:
//! `WAYLAND_DISPLAY` chooses Wayland when non-empty, otherwise `DISPLAY`
//! chooses X11, and starting without either is a startup error.

#[cfg(feature = "accessibility")]
mod accessibility;
mod controller;
mod csd_frame;
pub mod keyboard;
pub mod keymap;
pub mod wayland;
pub mod window;
pub mod x11;
mod x11_ime;
pub mod x11_scale;

pub use controller::run;
