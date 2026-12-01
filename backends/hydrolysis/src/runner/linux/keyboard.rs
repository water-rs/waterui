//! Dynamic-libxkbcommon keyboard state shared by the Wayland and X11 hosts.

use std::ffi::c_char;
use std::os::fd::OwnedFd;
use std::ptr::NonNull;

use xkbcommon_dl::{
    self as xkb, XkbCommon, xkb_context, xkb_key_direction, xkb_keymap, xkb_keymap_compile_flags,
    xkb_keymap_format, xkb_state, xkb_state_component, xkbcommon_handle,
};

use super::keymap::{keysym_to_key, raw_keycode_to_physicalkey};
use crate::platform::{InputEvent, KeyCode, KeyState, Modifiers};

fn xkb() -> &'static XkbCommon {
    xkbcommon_handle()
}

struct Ptr<T>(*mut T, unsafe fn(*mut T));

impl<T> Ptr<T> {
    const fn as_ptr(&self) -> *mut T {
        self.0
    }
}

impl<T> Drop for Ptr<T> {
    fn drop(&mut self) {
        // SAFETY: the xkbcommon/xkbcommon-x11 object, connection and output
        // pointers used in this call are live for its duration.
        unsafe { (self.1)(self.0) }
    }
}

/// One connection's xkb keymap and state.
pub struct LinuxKeyboard {
    context: Ptr<xkb_context>,
    keymap: Ptr<xkb_keymap>,
    state: Ptr<xkb_state>,
    modifiers: Modifiers,
    scratch: Vec<c_char>,
}

impl core::fmt::Debug for LinuxKeyboard {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LinuxKeyboard").finish_non_exhaustive()
    }
}

impl LinuxKeyboard {
    fn new_with_keymap(keymap: *mut xkb_keymap) -> Option<Self> {
        let context =
            // SAFETY: the xkbcommon/xkbcommon-x11 object, connection and output
            // pointers used in this call are live for its duration.
            unsafe { (xkb().xkb_context_new)(xkb::xkb_context_flags::XKB_CONTEXT_NO_FLAGS) };
        let context = NonNull::new(context)?;
        let keymap = NonNull::new(keymap)?;
        // SAFETY: the raw protocol object, connection and output pointers used
        // by this call remain live for its duration.
        let state = NonNull::new(unsafe { (xkb().xkb_state_new)(keymap.as_ptr()) })?;
        Some(Self {
            // SAFETY: the raw protocol object, connection and output pointers used
            // by this call remain live for its duration.
            context: Ptr(context.as_ptr(), |ptr| unsafe {
                (xkb().xkb_context_unref)(ptr);
            }),
            // SAFETY: the raw protocol object, connection and output pointers used
            // by this call remain live for its duration.
            keymap: Ptr(keymap.as_ptr(), |ptr| unsafe {
                (xkb().xkb_keymap_unref)(ptr);
            }),
            // SAFETY: the raw protocol object, connection and output pointers used
            // by this call remain live for its duration.
            state: Ptr(state.as_ptr(), |ptr| unsafe {
                (xkb().xkb_state_unref)(ptr);
            }),
            modifiers: Modifiers::default(),
            scratch: vec![0; 64],
        })
    }

    /// Creates state from the compositor-supplied Wayland keymap fd.
    pub(crate) fn from_wayland_fd(fd: OwnedFd, size: usize) -> Option<Self> {
        // SAFETY: the raw protocol object, connection and output pointers used
        // by this call remain live for its duration.
        let map = unsafe {
            memmap2::MmapOptions::new()
                .len(size)
                .map_copy_read_only(&fd)
                .ok()?
        };
        drop(fd);
        // SAFETY: the raw protocol object, connection and output pointers used
        // by this call remain live for its duration.
        let keymap = unsafe {
            (xkb().xkb_keymap_new_from_buffer)(
                // A temporary context is enough: xkb copies the keymap it compiles.
                (xkb().xkb_context_new)(xkb::xkb_context_flags::XKB_CONTEXT_NO_FLAGS),
                map.as_ptr().cast(),
                map.len(),
                xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        Self::new_with_keymap(keymap)
    }

    /// Creates state from the X11 server's core keyboard through XKB.
    pub(crate) fn from_x11(connection: *mut core::ffi::c_void) -> Option<Self> {
        let x11 = xkbcommon_dl::x11::xkbcommon_x11_handle();
        let mut major = 0;
        let mut minor = 0;
        let mut event = 0;
        let mut error = 0;
        // SAFETY: the raw protocol object, connection and output pointers used
        // by this call remain live for its duration.
        let ok = unsafe {
            (x11.xkb_x11_setup_xkb_extension)(
                connection.cast(),
                xkbcommon_dl::x11::XKB_X11_MIN_MAJOR_XKB_VERSION,
                xkbcommon_dl::x11::XKB_X11_MIN_MINOR_XKB_VERSION,
                xkbcommon_dl::x11::xkb_x11_setup_xkb_extension_flags::XKB_X11_SETUP_XKB_EXTENSION_NO_FLAGS,
                &raw mut major,
                &raw mut minor,
                &raw mut event,
                &raw mut error,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: the raw protocol object, connection and output pointers used
        // by this call remain live for its duration.
        let device = unsafe { (x11.xkb_x11_get_core_keyboard_device_id)(connection.cast()) };
        let context =
            // SAFETY: the xkbcommon/xkbcommon-x11 object, connection and output
            // pointers used in this call are live for its duration.
            unsafe { (xkb().xkb_context_new)(xkb::xkb_context_flags::XKB_CONTEXT_NO_FLAGS) };
        // SAFETY: the raw protocol object, connection and output pointers used
        // by this call remain live for its duration.
        let keymap = unsafe {
            (x11.xkb_x11_keymap_new_from_device)(
                context,
                connection.cast(),
                device,
                xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        // SAFETY: the xkbcommon/xkbcommon-x11 object, connection and output
        // pointers used in this call are live for its duration.
        unsafe { (xkb().xkb_context_unref)(context) };
        Self::new_with_keymap(keymap)
    }

    /// Replaces the keymap after a compositor keymap event.
    pub(crate) fn replace_wayland_keymap(&mut self, fd: OwnedFd, size: usize) {
        if let Some(new) = Self::from_wayland_fd(fd, size) {
            self.keymap = new.keymap;
            self.state = new.state;
            self.context = new.context;
        }
    }

    /// Applies the compositor's modifier mask.
    pub(crate) fn update_modifiers(
        &mut self,
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    ) {
        // SAFETY: the xkbcommon/xkbcommon-x11 object, connection and output
        // pointers used in this call are live for its duration.
        unsafe {
            (xkb().xkb_state_update_mask)(
                self.state.as_ptr(),
                depressed,
                latched,
                locked,
                0,
                0,
                group,
            );
        }
        self.refresh_modifiers();
    }

    fn refresh_modifiers(&mut self) {
        fn active(state: *mut xkb_state, name: &'static [u8]) -> bool {
            // SAFETY: the xkbcommon/xkbcommon-x11 object, connection and output
            // pointers used in this call are live for its duration.
            unsafe {
                (xkb().xkb_state_mod_name_is_active)(
                    state,
                    name.as_ptr().cast(),
                    xkb_state_component::XKB_STATE_MODS_EFFECTIVE,
                ) != 0
            }
        }
        self.modifiers = Modifiers {
            shift: active(self.state.as_ptr(), xkb::XKB_MOD_NAME_SHIFT),
            control: active(self.state.as_ptr(), xkb::XKB_MOD_NAME_CTRL),
            alt: active(self.state.as_ptr(), xkb::XKB_MOD_NAME_ALT),
            super_key: active(self.state.as_ptr(), xkb::XKB_MOD_NAME_LOGO),
        };
    }

    pub(crate) const fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// Translates one key press/release. `xkb_keycode` is the XKB keycode
    /// (Linux input code + 8, the form both X11 and xkbcommon use).
    #[expect(
        clippy::cast_sign_loss,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn key_event(
        &mut self,
        xkb_keycode: u32,
        state: KeyState,
        repeat: bool,
    ) -> (InputEvent, Option<InputEvent>) {
        let direction = match state {
            KeyState::Pressed => xkb_key_direction::XKB_KEY_DOWN,
            KeyState::Released => xkb_key_direction::XKB_KEY_UP,
        };
        // SAFETY: the xkbcommon/xkbcommon-x11 object, connection and output
        // pointers used in this call are live for its duration.
        // SAFETY: the raw protocol object, connection and output pointers used
        // by this call remain live for its duration.
        unsafe {
            (xkb().xkb_state_update_key)(self.state.as_ptr(), xkb_keycode, direction);
            // SAFETY: the raw protocol object, connection and output pointers used
            // by this call remain live for its duration.
        }
        self.refresh_modifiers();
        // SAFETY: the keymap state is live and the keycode is the event value.
        let keysym = unsafe { (xkb().xkb_state_key_get_one_sym)(self.state.as_ptr(), xkb_keycode) };
        let logical_key = keysym_to_key(keysym);
        // SAFETY: the state is live and scratch points at `scratch.len()` writable bytes.
        let utf8_len = unsafe {
            (xkb().xkb_state_key_get_utf8)(
                self.state.as_ptr(),
                xkb_keycode,
                self.scratch.as_mut_ptr(),
                // SAFETY: the raw protocol object, connection and output pointers used
                // by this call remain live for its duration.
                self.scratch.len(),
            )
        };
        let text = if state == KeyState::Pressed && utf8_len > 0 {
            // SAFETY: xkb wrote `utf8_len` bytes into the live scratch buffer.
            let bytes = unsafe {
                core::slice::from_raw_parts(self.scratch.as_ptr().cast::<u8>(), utf8_len as usize)
            };
            String::from_utf8_lossy(bytes).into_owned()
        } else {
            String::new()
        };
        let logical_key = if matches!(
            logical_key,
            keyboard_types::Key::Named(keyboard_types::NamedKey::Unidentified)
        ) && !text.is_empty()
        {
            keyboard_types::Key::Character(text.clone())
        } else {
            logical_key
        };
        let key = match &logical_key {
            keyboard_types::Key::Character(text) => KeyCode::Character(text.clone()),
            keyboard_types::Key::Named(named) => KeyCode::Named(named.to_string()),
        };
        let event = InputEvent::Key {
            key,
            logical_key,
            physical_code: raw_keycode_to_physicalkey(xkb_keycode),
            repeat,
            state,
            modifiers: self.modifiers,
        };
        let text_event = (!text.is_empty() && text.chars().all(|c| !c.is_control()))
            .then_some(InputEvent::KeyText { text });
        (event, text_event)
    }
}
