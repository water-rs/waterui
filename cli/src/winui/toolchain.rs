//! `WinUI` toolchain checking.

use crate::toolchain::{
    Host, Toolchain, ToolchainError,
    rust::{RustToolchain, host_windows_msvc_target},
};

/// `WinUI` toolchain checker.
///
/// The `WinUI` backend builds a plain MSVC-target Rust binary and stages the
/// Windows App Runtime self-contained, so its Rust requirement is a working
/// Rust toolchain carrying the host's Windows MSVC target. The host OS check is
/// a compile-time gate in the callers; this checker verifies the Rust side.
#[derive(Debug, Clone, Copy, Default)]
pub struct WinUiToolchain;

impl Toolchain for WinUiToolchain {
    type Installation = <RustToolchain as Toolchain>::Installation;

    async fn check(&self, host: &Host) -> Result<(), ToolchainError<Self::Installation>> {
        let mut toolchain = RustToolchain::default();
        if let Some(target) = host_windows_msvc_target() {
            toolchain = toolchain.with_required_target(target);
        }
        toolchain.check(host).await
    }
}
