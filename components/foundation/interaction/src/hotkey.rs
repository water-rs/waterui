//! System-wide global keyboard shortcut primitives.

use core::fmt;
use core::pin::pin;

use executor_core::spawn_local;
use futures::StreamExt as _;
pub use waterkit_hotkey::{
    Code, GlobalHotkey, Hotkey, HotkeyCapabilities, HotkeyError, HotkeyEvent, HotkeyKey,
    Modifiers as HotkeyModifiers, NamedKey, capabilities,
};

/// Active OS global keyboard shortcut bound to a local UI callback.
///
/// Registers the chord with the platform's system-wide shortcut facility
/// (Carbon `RegisterEventHotKey` on macOS, Win32 `RegisterHotKey` on Windows,
/// XDG `GlobalShortcuts` portal on Wayland, and root-window `GrabKey` on X11)
/// and invokes the callback on the local UI executor whenever the chord fires,
/// including while another application holds keyboard focus.
///
/// Dropping this handle unregisters the OS shortcut and closes its event
/// stream, ending the local listener task automatically.
pub struct GlobalShortcut {
    hotkey: GlobalHotkey,
}

impl fmt::Debug for GlobalShortcut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobalShortcut")
            .field("hotkey", self.hotkey.hotkey())
            .finish_non_exhaustive()
    }
}

impl GlobalShortcut {
    /// Registers `hotkey` with the operating system and invokes `on_press` on
    /// the local UI executor each time it fires.
    ///
    /// # Errors
    ///
    /// Fails loudly with [`HotkeyError::AlreadyRegistered`] when another
    /// application or active handle already owns the chord,
    /// [`HotkeyError::PermissionDenied`] when the OS or desktop portal denies
    /// registration, [`HotkeyError::UnmappableKey`] when the key has no
    /// platform mapping, and [`HotkeyError::Unsupported`] on platforms without
    /// system-wide shortcuts (iOS, Android, WebAssembly).
    pub async fn register(
        hotkey: impl Into<Hotkey>,
        mut on_press: impl FnMut(HotkeyEvent) + 'static,
    ) -> Result<Self, HotkeyError> {
        let handle = GlobalHotkey::new(hotkey.into()).await?;
        let events = handle.events();
        spawn_local(async move {
            let mut stream = pin!(events);
            while let Some(event) = stream.next().await {
                on_press(event);
            }
        })
        .detach();
        Ok(Self { hotkey: handle })
    }

    /// Returns the chord registered with the operating system.
    #[must_use]
    pub const fn hotkey(&self) -> &Hotkey {
        self.hotkey.hotkey()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_types_and_capabilities_are_exposed() {
        let chord = Hotkey::new(NamedKey::F12, HotkeyModifiers::empty());
        assert_eq!(chord.modifiers(), HotkeyModifiers::empty());
        let _ = capabilities();
    }
}
