//! Shared `waterui-apple` dynamic library anchor for Apple previews whose
//! application crate depends directly on `waterui-apple`.

#[cfg(feature = "dev")]
use waterui_dylib as _;

#[cfg(target_vendor = "apple")]
pub extern crate waterui_apple;
