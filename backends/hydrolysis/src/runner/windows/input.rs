//! Win32 scan-code and virtual-key translation onto the W3C keyboard model.

use keyboard_types::{Code, Key, NamedKey};
use windows::Win32::Foundation::LPARAM;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    self as km, GetKeyState, GetKeyboardLayout, GetKeyboardState, MAPVK_VK_TO_VSC_EX,
    MapVirtualKeyExW, ToUnicodeEx, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RWIN, VK_SHIFT,
};

use crate::platform::{KeyCode, KeyState, Modifiers};

/// The scan code with Win32's extended bit folded in, matching winit's
/// `ExScancode` representation (`0xe000 | low-byte` for an extended key).
pub(super) fn scan_code(lparam: LPARAM, vk: u32) -> u16 {
    let value = lparam.0.cast_unsigned();
    let low = u8::try_from((value >> 16) & 0xff).unwrap_or(0);
    let extended = ((value >> 24) & 1) != 0;
    if low == 0 {
        // Some media keys report no scan code in the message. Recover the
        // layout-independent extended scan code from the virtual key instead.
        let mapped =
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe { MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC_EX, Some(GetKeyboardLayout(0))) };
        return u16::try_from(mapped).unwrap_or(u16::MAX);
    }
    u16::from(low) | if extended { 0xe000 } else { 0 }
}

/// Maps a Win32 scan code (with the extended bit folded in) to a W3C physical
/// [`Code`]. The table follows the W3C UI Events code specification and the
/// Windows set-1 scan-code assignments; unknown scan codes map to
/// [`Code::Unidentified`] rather than being guessed through the active layout.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "the scan-code table is a flat positional mapping; splitting it would obscure the table"
)]
pub(super) const fn physical_code(scan: u16) -> Code {
    match scan {
        0x0029 => Code::Backquote,
        0x002b => Code::Backslash,
        0x000e => Code::Backspace,
        0x001a => Code::BracketLeft,
        0x001b => Code::BracketRight,
        0x0033 => Code::Comma,
        0x000b => Code::Digit0,
        0x0002 => Code::Digit1,
        0x0003 => Code::Digit2,
        0x0004 => Code::Digit3,
        0x0005 => Code::Digit4,
        0x0006 => Code::Digit5,
        0x0007 => Code::Digit6,
        0x0008 => Code::Digit7,
        0x0009 => Code::Digit8,
        0x000a => Code::Digit9,
        0x000d => Code::Equal,
        0x0056 => Code::IntlBackslash,
        0x0073 => Code::IntlRo,
        0x007d => Code::IntlYen,
        0x001e => Code::KeyA,
        0x0030 => Code::KeyB,
        0x002e => Code::KeyC,
        0x0020 => Code::KeyD,
        0x0012 => Code::KeyE,
        0x0021 => Code::KeyF,
        0x0022 => Code::KeyG,
        0x0023 => Code::KeyH,
        0x0017 => Code::KeyI,
        0x0024 => Code::KeyJ,
        0x0025 => Code::KeyK,
        0x0026 => Code::KeyL,
        0x0032 => Code::KeyM,
        0x0031 => Code::KeyN,
        0x0018 => Code::KeyO,
        0x0019 => Code::KeyP,
        0x0010 => Code::KeyQ,
        0x0013 => Code::KeyR,
        0x001f => Code::KeyS,
        0x0014 => Code::KeyT,
        0x0016 => Code::KeyU,
        0x002f => Code::KeyV,
        0x0011 => Code::KeyW,
        0x002d => Code::KeyX,
        0x0015 => Code::KeyY,
        0x002c => Code::KeyZ,
        0x000c => Code::Minus,
        0x0034 => Code::Period,
        0x0028 => Code::Quote,
        0x0027 => Code::Semicolon,
        0x0035 => Code::Slash,
        0x0038 => Code::AltLeft,
        0xe038 => Code::AltRight,
        0x003a => Code::CapsLock,
        0xe05d => Code::ContextMenu,
        0x001d => Code::ControlLeft,
        0xe01d => Code::ControlRight,
        0x001c => Code::Enter,
        0xe05b => Code::MetaLeft,
        0xe05c => Code::MetaRight,
        0x002a => Code::ShiftLeft,
        0x0036 => Code::ShiftRight,
        0x0039 => Code::Space,
        0x000f => Code::Tab,
        0x0079 => Code::Convert,
        0x0072 | 0xe0f2 => Code::Lang1,
        0x0071 | 0xe0f1 => Code::Lang2,
        0x0070 => Code::KanaMode,
        0x007b => Code::NonConvert,
        0xe053 => Code::Delete,
        0xe04f => Code::End,
        0xe047 => Code::Home,
        0xe052 => Code::Insert,
        0xe051 => Code::PageDown,
        0xe049 => Code::PageUp,
        0xe050 => Code::ArrowDown,
        0xe04b => Code::ArrowLeft,
        0xe04d => Code::ArrowRight,
        0xe048 => Code::ArrowUp,
        0xe045 => Code::NumLock,
        0x0052 => Code::Numpad0,
        0x004f => Code::Numpad1,
        0x0050 => Code::Numpad2,
        0x0051 => Code::Numpad3,
        0x004b => Code::Numpad4,
        0x004c => Code::Numpad5,
        0x004d => Code::Numpad6,
        0x0047 => Code::Numpad7,
        0x0048 => Code::Numpad8,
        0x0049 => Code::Numpad9,
        0x004e => Code::NumpadAdd,
        0x007e => Code::NumpadComma,
        0x0053 => Code::NumpadDecimal,
        0xe035 => Code::NumpadDivide,
        0xe01c => Code::NumpadEnter,
        0x0059 => Code::NumpadEqual,
        0x0037 => Code::NumpadMultiply,
        0x004a => Code::NumpadSubtract,
        0x0001 => Code::Escape,
        0x003b => Code::F1,
        0x003c => Code::F2,
        0x003d => Code::F3,
        0x003e => Code::F4,
        0x003f => Code::F5,
        0x0040 => Code::F6,
        0x0041 => Code::F7,
        0x0042 => Code::F8,
        0x0043 => Code::F9,
        0x0044 => Code::F10,
        0x0057 => Code::F11,
        0x0058 => Code::F12,
        0x0064 => Code::F13,
        0x0065 => Code::F14,
        0x0066 => Code::F15,
        0x0067 => Code::F16,
        0x0068 => Code::F17,
        0x0069 => Code::F18,
        0x006a => Code::F19,
        0x006b => Code::F20,
        0x006c => Code::F21,
        0x006d => Code::F22,
        0x006e => Code::F23,
        0x0076 => Code::F24,
        0xe037 | 0x0054 => Code::PrintScreen,
        0x0046 => Code::ScrollLock,
        0x0045 | 0xe046 => Code::Pause,
        0xe06a => Code::BrowserBack,
        0xe066 => Code::BrowserFavorites,
        0xe069 => Code::BrowserForward,
        0xe032 => Code::BrowserHome,
        0xe067 => Code::BrowserRefresh,
        0xe065 => Code::BrowserSearch,
        0xe068 => Code::BrowserStop,
        0xe06b => Code::LaunchApp1,
        0xe021 => Code::LaunchApp2,
        0xe06c => Code::LaunchMail,
        0xe022 => Code::MediaPlayPause,
        0xe06d => Code::MediaSelect,
        0xe024 => Code::MediaStop,
        0xe019 => Code::MediaTrackNext,
        0xe010 => Code::MediaTrackPrevious,
        0xe05e => Code::Power,
        0xe02e => Code::AudioVolumeDown,
        0xe020 => Code::AudioVolumeMute,
        0xe030 => Code::AudioVolumeUp,
        _ => Code::Unidentified,
    }
}

/// The process's current modifier state as Hydrolysis's compact four-flag
/// snapshot. `GetKeyState` is thread-local and reflects the message currently
/// being dispatched, which is exactly the state the key event must carry.
pub(super) fn modifiers() -> Modifiers {
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let down =
        |key: VIRTUAL_KEY| unsafe { (GetKeyState(key.0.into()).cast_unsigned() & 0x8000) != 0 };
    Modifiers {
        shift: down(VK_SHIFT),
        control: down(VK_CONTROL),
        alt: down(VK_MENU),
        super_key: down(VK_LWIN) || down(VK_RWIN),
    }
}

/// The character the key press types through the active keyboard layout, or
/// `None` when it is a named/dead/control key. `ToUnicodeEx` receives the
/// current keyboard state, so layout, shift level, caps lock and `AltGr` all
/// participate exactly as they do in `WM_CHAR`.
pub(super) fn typed_text(vk: u32, scan: u16) -> Option<String> {
    let mut state = [0u8; 256];
    // SAFETY: the keyboard-state array is a live 256-byte state table;
    // `ToUnicodeEx` only reads it and receives a valid UTF-16 output buffer.
    unsafe {
        GetKeyboardState(&mut state).ok()?;
        let control = usize::from(VK_CONTROL.0);
        if state[control] & 0x80 != 0 && state[usize::from(VK_MENU.0)] & 0x80 == 0 {
            state[control] = 0;
            state[usize::from(VK_LCONTROL.0)] = 0;
            state[usize::from(VK_RCONTROL.0)] = 0;
        }
        let mut output = [0u16; 16];
        let count = ToUnicodeEx(
            vk,
            u32::from(scan & 0xff),
            &state,
            &mut output,
            0x4,
            Some(GetKeyboardLayout(0)),
        );
        if count <= 0 {
            return None;
        }
        let text = String::from_utf16_lossy(&output[..usize::try_from(count).unwrap_or(0)]);
        (!text.chars().any(char::is_control)).then_some(text)
    }
}

/// A key's logical W3C value: typed text when the key types, otherwise the
/// layout-independent navigation/editing/system key named by the virtual key.
pub(super) fn logical_key(vk: u32, scan: u16, physical: Code) -> Key {
    let named = match VIRTUAL_KEY(u16::try_from(vk).unwrap_or(0)) {
        km::VK_BACK => NamedKey::Backspace,
        km::VK_TAB => NamedKey::Tab,
        km::VK_RETURN => NamedKey::Enter,
        km::VK_PAUSE => NamedKey::Pause,
        km::VK_CAPITAL => NamedKey::CapsLock,
        km::VK_ESCAPE => NamedKey::Escape,
        km::VK_SPACE => return Key::Character(" ".to_owned()),
        km::VK_PRIOR => NamedKey::PageUp,
        km::VK_NEXT => NamedKey::PageDown,
        km::VK_END => NamedKey::End,
        km::VK_HOME => NamedKey::Home,
        km::VK_LEFT => NamedKey::ArrowLeft,
        km::VK_UP => NamedKey::ArrowUp,
        km::VK_RIGHT => NamedKey::ArrowRight,
        km::VK_DOWN => NamedKey::ArrowDown,
        km::VK_SNAPSHOT => NamedKey::PrintScreen,
        km::VK_INSERT => NamedKey::Insert,
        km::VK_DELETE => NamedKey::Delete,
        km::VK_LWIN | km::VK_RWIN => NamedKey::Meta,
        km::VK_APPS => NamedKey::ContextMenu,
        km::VK_NUMLOCK => NamedKey::NumLock,
        km::VK_SCROLL => NamedKey::ScrollLock,
        km::VK_SHIFT | km::VK_LSHIFT | km::VK_RSHIFT => NamedKey::Shift,
        km::VK_CONTROL | km::VK_LCONTROL | km::VK_RCONTROL => NamedKey::Control,
        km::VK_MENU | km::VK_LMENU | km::VK_RMENU => NamedKey::Alt,
        km::VK_BROWSER_BACK => NamedKey::BrowserBack,
        km::VK_BROWSER_FORWARD => NamedKey::BrowserForward,
        km::VK_BROWSER_REFRESH => NamedKey::BrowserRefresh,
        km::VK_BROWSER_STOP => NamedKey::BrowserStop,
        km::VK_BROWSER_SEARCH => NamedKey::BrowserSearch,
        km::VK_BROWSER_HOME => NamedKey::BrowserHome,
        km::VK_VOLUME_MUTE => NamedKey::AudioVolumeMute,
        km::VK_VOLUME_DOWN => NamedKey::AudioVolumeDown,
        km::VK_VOLUME_UP => NamedKey::AudioVolumeUp,
        km::VK_MEDIA_NEXT_TRACK => NamedKey::MediaTrackNext,
        km::VK_MEDIA_PREV_TRACK => NamedKey::MediaTrackPrevious,
        km::VK_MEDIA_STOP => NamedKey::MediaStop,
        km::VK_MEDIA_PLAY_PAUSE => NamedKey::MediaPlayPause,
        km::VK_LAUNCH_MAIL => NamedKey::LaunchMail,
        km::VK_LAUNCH_MEDIA_SELECT => NamedKey::LaunchMediaPlayer,
        km::VK_LAUNCH_APP1 => NamedKey::LaunchApplication1,
        km::VK_LAUNCH_APP2 => NamedKey::LaunchApplication2,
        km::VK_F1 => NamedKey::F1,
        km::VK_F2 => NamedKey::F2,
        km::VK_F3 => NamedKey::F3,
        km::VK_F4 => NamedKey::F4,
        km::VK_F5 => NamedKey::F5,
        km::VK_F6 => NamedKey::F6,
        km::VK_F7 => NamedKey::F7,
        km::VK_F8 => NamedKey::F8,
        km::VK_F9 => NamedKey::F9,
        km::VK_F10 => NamedKey::F10,
        km::VK_F11 => NamedKey::F11,
        km::VK_F12 => NamedKey::F12,
        km::VK_F13 => NamedKey::F13,
        km::VK_F14 => NamedKey::F14,
        km::VK_F15 => NamedKey::F15,
        km::VK_F16 => NamedKey::F16,
        km::VK_F17 => NamedKey::F17,
        km::VK_F18 => NamedKey::F18,
        km::VK_F19 => NamedKey::F19,
        km::VK_F20 => NamedKey::F20,
        km::VK_F21 => NamedKey::F21,
        km::VK_F22 => NamedKey::F22,
        km::VK_F23 => NamedKey::F23,
        km::VK_F24 => NamedKey::F24,
        _ => {
            if let Some(text) = typed_text(vk, scan) {
                return Key::Character(text);
            }
            return match physical {
                Code::Numpad0 => Key::Character("0".to_owned()),
                Code::Numpad1 => Key::Character("1".to_owned()),
                Code::Numpad2 => Key::Character("2".to_owned()),
                Code::Numpad3 => Key::Character("3".to_owned()),
                Code::Numpad4 => Key::Character("4".to_owned()),
                Code::Numpad5 => Key::Character("5".to_owned()),
                Code::Numpad6 => Key::Character("6".to_owned()),
                Code::Numpad7 => Key::Character("7".to_owned()),
                Code::Numpad8 => Key::Character("8".to_owned()),
                Code::Numpad9 => Key::Character("9".to_owned()),
                Code::NumpadAdd => Key::Character("+".to_owned()),
                Code::NumpadSubtract => Key::Character("-".to_owned()),
                Code::NumpadMultiply => Key::Character("*".to_owned()),
                Code::NumpadDivide => Key::Character("/".to_owned()),
                Code::NumpadDecimal => Key::Character(".".to_owned()),
                Code::NumpadEnter => Key::Named(NamedKey::Enter),
                Code::NumpadEqual => Key::Character("=".to_owned()),
                _ => Key::Named(NamedKey::Unidentified),
            };
        }
    };
    Key::Named(named)
}

/// The legacy compact key identifier carried alongside the W3C pair in
/// [`crate::platform::InputEvent::Key`].
pub(super) fn compact_key(logical: &Key) -> KeyCode {
    match logical {
        Key::Character(text) => KeyCode::Character(text.clone()),
        Key::Named(named) => KeyCode::Named(named.to_string()),
    }
}

/// Builds one Hydrolysis key input event from a `WM_KEY*` message.
pub(super) fn key_event(vk: u32, lparam: LPARAM, state: KeyState) -> crate::platform::InputEvent {
    let scan = scan_code(lparam, vk);
    let physical = physical_code(scan);
    let logical = logical_key(vk, scan, physical);
    let modifiers = modifiers();
    crate::platform::InputEvent::Key {
        key: compact_key(&logical),
        logical_key: logical,
        physical_code: physical,
        repeat: state == KeyState::Pressed && (lparam.0 & (1 << 30)) != 0,
        state,
        modifiers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_code_includes_extended_bit() {
        let mut lparam = (0x4busize << 16) | (1usize << 24);
        assert_eq!(scan_code(LPARAM(lparam.cast_signed()), 0x25), 0xe04b);
        lparam = 0x1cusize << 16;
        assert_eq!(scan_code(LPARAM(lparam.cast_signed()), 0x0d), 0x001c);
    }

    #[test]
    fn named_editing_keys_precede_layout_text() {
        assert_eq!(
            logical_key(u32::from(km::VK_BACK.0), 0x000e, Code::Backspace),
            Key::Named(NamedKey::Backspace)
        );
        assert_eq!(
            logical_key(u32::from(km::VK_RETURN.0), 0x001c, Code::Enter),
            Key::Named(NamedKey::Enter)
        );
        assert_eq!(
            logical_key(u32::from(km::VK_TAB.0), 0x000f, Code::Tab),
            Key::Named(NamedKey::Tab)
        );
        assert_eq!(
            logical_key(u32::from(km::VK_ESCAPE.0), 0x0001, Code::Escape),
            Key::Named(NamedKey::Escape)
        );
    }

    #[test]
    fn scan_code_table_is_positional() {
        assert_eq!(physical_code(0x001e), Code::KeyA);
        assert_eq!(physical_code(0x0010), Code::KeyQ);
        assert_eq!(physical_code(0xe04b), Code::ArrowLeft);
        assert_eq!(physical_code(0xe01c), Code::NumpadEnter);
        assert_eq!(physical_code(0x001c), Code::Enter);
        assert_eq!(physical_code(0xffff), Code::Unidentified);
    }
}
